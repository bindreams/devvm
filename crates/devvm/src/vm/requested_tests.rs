//! The mark a `stop` leaves on a machine whose guest it asked to shut down, and what the next `start` and `reboot` do with
//! it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::ops_tests::{running_instance, shut_down_by, shut_down_by_telling, without_waiting};
use super::stop_tests::{assert_bounded, held_channel, record_unfinished};
use super::{StopBounds, request_shutdown};
use crate::access::RequestError;
use crate::access::session::session_tests::deadline_on_demand;
use crate::backend::{AwaitEndOutcome, Backend};
use crate::engine::DEFAULT_BOOT_BOUND;
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_fixture, instance_in, memory, record_machine, stub_fixture,
};
use crate::exit::{ExitStatus, ExitWidth, conclude};
use crate::instance::dir::InstanceDir;
use crate::test_support::fixtures::{MemoryProgress, TO_THE_END, unicode_home};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::{Error, ErrorKind, Guest, Instance};

fn is_marked(dir: &InstanceDir) -> bool {
    dir.record()
        .unwrap()
        .machine
        .expect("the machine is recorded")
        .shutdown_requested
}

pub(super) fn mark(dir: &InstanceDir, requested: bool) {
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |record| {
        record.machine.as_mut().unwrap().shutdown_requested = requested;
    })
    .unwrap();
}

/// The instance `foo` over a stub that finds its machine running, marked by an earlier stop if `marked`.
fn found_running(home: &Path, marked: bool) -> (EngineFixture, Arc<StubBackend>, Arc<MemoryProgress>, Instance) {
    let (fx, stub, progress) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let mut machine = dead_machine(Vec::new());
    machine.serial_log = home.join("serial.log");
    record_machine(&dir, &machine);
    mark(&dir, marked);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    (fx, stub, progress, instance)
}

// Stop ================================================================================================================

/// A stop that is killed while it connects to the machine has asked nothing and leaves the mark it found; one killed at
/// any moment from the press on leaves the mark set.
#[skuld::test]
fn a_stop_marks_the_machine_once_it_is_connected_and_before_the_power_button_is_pressed(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_fx, stub, _, instance) = found_running(home, false);
    stub.never_end();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let look = |at: &'static str| {
        let (seen, record) = (seen.clone(), instance.dir().path().join("record.json"));
        move || {
            let marked = std::fs::read_to_string(&record)
                .unwrap()
                .contains("\"shutdown_requested\": true");
            seen.lock().unwrap().push((at, marked));
        }
    };
    stub.on_connect(look("connecting"));
    stub.on_stop(look("sent"));

    instance.stop(&without_waiting(false)).unwrap();

    assert_eq!(stub.calls(), ["attach", "request_shutdown", "await_end"]);
    assert_eq!(
        *seen.lock().unwrap(),
        [("connecting", false), ("sent", true), ("sent", true)],
        "whether the record is marked"
    );
}

/// Nothing has been sent while the server holds back the command's channel, so a stop that is killed then leaves the
/// mark it found.
#[skuld::test]
fn a_stop_whose_channel_is_not_open_has_the_mark_it_found(#[fixture(unicode_home)] home: &Path) {
    let held = held_channel(home);
    let op = held.dir.op_exclusive().unwrap();
    let mut machine = held.stub.attach(&held.record).unwrap();
    let guest = held.fx.engine.guests().os(held.dir.record().unwrap().guest).unwrap();
    let (deadline, lets_pass) = deadline_on_demand();
    let bounds = StopBounds::within(deadline);

    let (marked, asked) = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            held.sshd.wait_for_held_request();
            let marked = is_marked(&held.dir);
            lets_pass.now();
            marked
        });
        let asked = request_shutdown(&held.fx.engine, &held.dir, &op, &*guest, &mut *machine, &bounds, false);
        (waiting.join().unwrap(), asked)
    });

    assert!(!marked, "marked while the server held the channel");
    assert!(matches!(asked, Err(RequestError::NotSent(_))), "{asked:?}");
    assert!(!is_marked(&held.dir));
}

/// A stop that is interrupted while it reconnects has sent nothing, and leaves the mark it found.
#[skuld::test]
fn a_stop_that_reconnects_after_sending_nothing_has_the_mark_it_found(#[fixture(unicode_home)] home: &Path) {
    let (fx, _stub, instance) = shut_down_by(home, "exit 0");
    fx.server.drop_on_channel_opens(1);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (logins, record) = (seen.clone(), instance.dir().path().join("record.json"));
    fx.server.on_login(move || {
        let text = std::fs::read_to_string(&record).unwrap();
        logins
            .lock()
            .unwrap()
            .push(text.contains("\"shutdown_requested\": true"));
    });

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(*seen.lock().unwrap(), [false, false], "the record at each login");
    assert_eq!(fx.server.commands(), ["exit 0"]);
}

#[skuld::test]
fn a_stop_marks_the_machine_before_the_shutdown_command_runs(#[fixture(unicode_home)] home: &Path) {
    let (fx, _stub, instance) = shut_down_by(home, "exit 0");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (arrivals, record) = (seen.clone(), instance.dir().path().join("record.json"));
    fx.server.on_exec(move || {
        let text = std::fs::read_to_string(&record).unwrap();
        arrivals
            .lock()
            .unwrap()
            .push(text.contains("\"shutdown_requested\": true"));
    });

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(*seen.lock().unwrap(), [true], "the record when the command arrives");
}

/// How the request phase of a stop ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    NotSent,
    /// The guest's command, or QEMU, answers with a failure.
    Refused,
    /// The SSH server refuses to run the command.
    ExecRefused,
    Answered,
    /// An error of the connection that is neither its loss nor an answer.
    SentThenIo,
    SentThenNoStatus,
    /// The time for the answer runs out.
    SentThenBound,
}

/// How the guest is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    PowerButton,
    /// The shutdown command, on the first session.
    Command,
    /// The shutdown command, after a session that ended before the command was sent.
    CommandAfterRetry,
}

/// What a warning about the mark says will follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Warns {
    /// A stop that is interrupted leaves no mark.
    Interrupted,
    /// `start` will not wait for a guest that was asked.
    Unmarked,
    /// `start` will wait for a guest that is not going down.
    Marked,
}

impl Warns {
    fn of(warning: &str) -> Warns {
        let says = [
            (
                Warns::Interrupted,
                "after an interrupted `stop` will not wait for the power-off",
            ),
            (Warns::Unmarked, "; `start` will not wait for the power-off"),
            (Warns::Marked, "; `start` may wait for a power-off that does not come"),
        ];
        let mut found = says.iter().filter(|(_, text)| warning.contains(text));
        match (found.next(), found.next()) {
            (Some((warns, _)), None) if warning.starts_with("instance foo: ") => *warns,
            _ => panic!("{warning}"),
        }
    }
}

/// The record of an instance, which cannot be read or written while it is broken.
struct Record {
    path: PathBuf,
    aside: PathBuf,
}

impl Record {
    fn of(dir: &InstanceDir) -> Record {
        Record {
            path: dir.path().join("record.json"),
            aside: dir.path().join("record.aside"),
        }
    }

    fn set_broken(&self, broken: bool) {
        match (broken, self.aside.exists()) {
            (true, false) => std::fs::rename(&self.path, &self.aside).unwrap(),
            (false, true) => std::fs::rename(&self.aside, &self.path).unwrap(),
            _ => {}
        }
    }
}

/// What a request left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Left {
    marked: bool,
    asked: bool,
    /// How the stop takes the error, and its kind.
    error: Option<(&'static str, ErrorKind)>,
    warnings: Vec<Warns>,
}

/// Asks a guest whose mark is `found`. The record can be written before the request is sent if `first_write`, and after
/// that if `last_write`.
fn left_by(home: &Path, way: Way, end: End, found: bool, first_write: bool, last_write: bool) -> Left {
    let script = match end {
        End::NotSent | End::Answered => "exit 0",
        End::Refused => "exit 3",
        End::ExecRefused => "refuse-exec",
        End::SentThenIo => "extended-data-and-hold 5",
        End::SentThenNoStatus => "close-no-status",
        End::SentThenBound => "hold",
    };
    let progress = memory();
    let (fx, stub, instance) = shut_down_by_telling(home, script, progress.clone());
    let dir = instance.dir();
    let record = Record::of(dir);
    mark(dir, found);
    let (deadline, lets_pass) = deadline_on_demand();
    let mut bounds = StopBounds::within(deadline.clone());
    match (way, end) {
        (Way::PowerButton, _) => fx.guests.shuts_down_by_power_button(),
        (Way::Command, End::NotSent) => {
            // One attempt.
            bounds = StopBounds::NoWait(deadline);
            fx.server.drop_on_channel_opens(1);
        }
        (Way::Command, _) => {}
        (Way::CommandAfterRetry, End::NotSent) => {
            // Only the bound ends the attempts: it passes during the second.
            fx.server.drop_on_channel_opens(usize::MAX);
            let (mut logins, at_login) = (0, lets_pass.clone());
            fx.server.on_login(move || {
                logins += 1;
                if logins == 2 {
                    at_login.now();
                }
            });
        }
        (Way::CommandAfterRetry, _) => fx.server.drop_on_channel_opens(1),
    }
    let error = Error::new(ErrorKind::Io, "the control socket failed");
    match (way, end) {
        (Way::PowerButton, End::NotSent) => stub.fail_request(RequestError::not_sent(error)),
        (Way::PowerButton, End::Refused) => stub.fail_request(RequestError::Refused(error)),
        (Way::PowerButton, End::SentThenIo) => stub.fail_request(RequestError::unanswered(error)),
        _ => {}
    }
    let op = dir.op_exclusive().unwrap();
    let recorded = dir.record().unwrap();
    let mut machine = stub.attach(&recorded.machine.unwrap().machine).unwrap();
    let guest = fx.engine.guests().os(recorded.guest).unwrap();
    let (at_command, at_button) = (Record::of(dir), Record::of(dir));
    fx.server.on_exec(move || at_command.set_broken(!last_write));
    stub.on_stop(move || at_button.set_broken(!last_write));
    record.set_broken(!first_write);

    let asked = std::thread::scope(|scope| {
        if end == End::SentThenBound {
            scope.spawn(|| {
                fx.server.wait_for_commands(1);
                lets_pass.now();
            });
        }
        request_shutdown(&fx.engine, dir, &op, &*guest, &mut *machine, &bounds, found)
    });

    record.set_broken(false);
    Left {
        marked: is_marked(dir),
        asked: match way {
            // What the stub's answer means.
            Way::PowerButton => end != End::NotSent && stub.calls().contains(&"request_shutdown".to_owned()),
            Way::Command | Way::CommandAfterRetry => !fx.server.commands().is_empty(),
        },
        error: asked.err().map(|e| match e {
            RequestError::NotSent(e) => ("not sent", Error::from(e).kind()),
            RequestError::Refused(e) => ("refused", e.kind()),
            RequestError::Unanswered(e) => ("unanswered", Error::from(e).kind()),
        }),
        warnings: progress.warnings().iter().map(|w| Warns::of(w)).collect(),
    }
}

/// The rule: a guest that was not asked, or refused, has the mark it had; any other is marked. A write that fails
/// changes neither the request nor its error, and says what follows. A command whose channel never opened was not
/// about to be sent, so nothing is written; the power button can still fail when it is about to be.
#[skuld::test]
fn a_request_leaves_the_mark_that_its_end_asks_for(#[fixture(unicode_home)] home: &Path) {
    use End::{Answered, ExecRefused, NotSent, Refused, SentThenBound, SentThenIo, SentThenNoStatus};
    let by_command = [
        (NotSent, Some(("not sent", ErrorKind::ConnectionLost))),
        (Refused, Some(("refused", ErrorKind::Unavailable))),
        (ExecRefused, Some(("refused", ErrorKind::Io))),
        (Answered, None),
        (SentThenIo, Some(("unanswered", ErrorKind::Io))),
        (SentThenNoStatus, Some(("unanswered", ErrorKind::NoExitStatus))),
        (SentThenBound, None),
    ];
    // A lost or late answer to the power button is `Ok` of the machine itself.
    let by_button = [
        (NotSent, Some(("not sent", ErrorKind::Io))),
        (Refused, Some(("refused", ErrorKind::Io))),
        (Answered, None),
        (SentThenIo, Some(("unanswered", ErrorKind::Io))),
    ];
    let mut ends = Vec::new();
    ends.extend(by_button.map(|(end, error)| (Way::PowerButton, end, error)));
    ends.extend(by_command.map(|(end, error)| (Way::Command, end, error)));
    ends.extend(by_command.map(|(end, error)| (Way::CommandAfterRetry, end, error)));
    let mut wrong = Vec::new();
    for (n, (way, end, error)) in ends.into_iter().enumerate() {
        for bits in 0..8 {
            let [found, first_write, last_write] = [bits & 4 != 0, bits & 2 == 0, bits & 1 == 0];
            let home = &home.join(format!("{n}-{bits}"));
            std::fs::create_dir_all(home).unwrap();

            let left = left_by(home, way, end, found, first_write, last_write);

            let rule = found || !matches!(end, NotSent | Refused | ExecRefused);
            let about_to_send = end != NotSent || way == Way::PowerButton;
            let before = found || (about_to_send && first_write);
            let settled = before == rule || last_write;
            let mut warnings = Vec::new();
            if about_to_send && !before {
                warnings.push(Warns::Interrupted);
            }
            if !settled && !rule {
                warnings.push(Warns::Marked);
            }
            if !settled && rule {
                warnings.push(Warns::Unmarked);
            }
            let expected = Left {
                marked: if settled { rule } else { before },
                asked: end != NotSent,
                error,
                warnings,
            };
            let ok = |write| if write { "ok" } else { "fails" };
            let row = format!(
                "{way:?} {end:?}, found {found}, first write {}, last write {}: {left:?}",
                ok(first_write),
                ok(last_write)
            );
            println!("{row}");
            if left != expected {
                wrong.push(format!("{row}\n  expected {expected:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{} rows are wrong\n{}", wrong.len(), wrong.join("\n"));
}

// Start ===============================================================================================================

#[skuld::test]
fn start_waits_for_a_guest_that_was_asked_to_shut_down_then_launches(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, progress, instance) = found_running(home, true);

    let before = Instant::now();
    let started = instance.start();
    let during = [before, Instant::now()];

    assert_eq!(stub.calls(), ["attach", "await_end"]);
    let error = started.expect_err("the stub launches nothing");
    assert!(error.message().contains("the stub backend launches nothing"), "{error}");
    let [(WaitKind::End, deadline)] = stub.deadlines()[..] else {
        panic!("{:?}", stub.deadlines());
    };
    assert_bounded("the wait for the power-off", deadline, DEFAULT_BOOT_BOUND, during);
    assert_eq!(progress.tasks_begun("starting foo"), 1);
    assert_eq!(progress.statuses(), ["waiting for the guest to power off"]);
    assert!(
        instance.dir().record().unwrap().machine.is_none(),
        "the ended machine is no longer recorded"
    );
}

#[skuld::test]
fn start_of_a_guest_that_was_asked_to_shut_down_and_stays_up_names_the_kill(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, _, instance) = found_running(home, true);
    stub.never_end();

    let error = instance.start().expect_err("the guest stays up");

    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed or launched");
    assert!(
        error
            .message()
            .contains("the guest was asked to shut down and still runs after 10m; `devvm stop --kill foo` ends it"),
        "{error}"
    );
    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()));
    assert_eq!(
        conclude(None, &Err::<ExitStatus, _>(error), ExitWidth::LowByte).exit,
        125
    );
    assert!(is_marked(instance.dir()), "the next start waits again");
}

/// A VM that QEMU stopped never powers off.
#[skuld::test]
fn start_of_a_guest_whose_vm_stopped_on_its_way_down_fails_naming_the_state_and_the_kill(
    #[fixture(unicode_home)] home: &Path,
) {
    let why = "the VM stopped (io-error) while it was shutting down";
    let (_fx, stub, _, instance) = found_running(home, true);
    stub.fail_with("await_end", Error::new(ErrorKind::Unavailable, why));

    let error = instance.start().expect_err("the VM is stopped");

    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed or launched");
    assert!(
        error
            .message()
            .contains(&format!("{why}; `devvm stop --kill foo` ends it")),
        "{error}"
    );
    assert_eq!(
        conclude(None, &Err::<ExitStatus, _>(error), ExitWidth::LowByte).exit,
        125
    );
    assert!(is_marked(instance.dir()));
}

/// The VM is over, so nothing keeps the next one from booting; its launch writes a new serial log.
#[skuld::test]
fn start_after_a_vm_that_failed_warns_of_it_once_and_launches(#[fixture(unicode_home)] home: &Path) {
    let why = "the VM ended with an error: the VZ helper failed: x";
    for (name, attach, calls) in [
        ("awaited", Attach::Running, &["attach", "await_end", "kill"][..]),
        ("gone", Attach::Gone, &["attach", "await_gone"]),
    ] {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let (_fx, stub, progress, instance) = found_running(home, true);
        stub.answer(attach);
        let error = Error::new(ErrorKind::Io, why).with_serial_log(home.join("serial.log"));
        stub.gone_with(error.clone());
        stub.end_as(AwaitEndOutcome::Failed(error));

        let error = instance.start().expect_err("the stub launches nothing");

        assert!(
            error.message().contains("the stub backend launches nothing"),
            "{name}: {error}"
        );
        assert_eq!(stub.calls(), calls, "{name}");
        assert_eq!(progress.warnings(), [format!("instance foo: {why}")], "{name}");
        assert!(instance.dir().record().unwrap().machine.is_none(), "{name}");
        instance.start().expect_err("the stub launches nothing");
        assert_eq!(progress.warnings().len(), 1, "{name}: warned of again");
    }
}

/// The start has said it, so the next command does not say it again.
#[skuld::test]
fn a_start_that_cannot_clean_up_after_a_vm_that_failed_has_reported_the_failure(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, progress, instance) = found_running(home, true);
    let failure = Error::new(ErrorKind::Io, "the VM failed");
    stub.gone_with(failure.clone());
    stub.end_as(AwaitEndOutcome::Failed(failure));
    stub.fail(&["kill"]);

    let error = instance.start().expect_err("the clean-up fails");

    assert!(error.message().contains("refuses to kill"), "{error}");
    assert_eq!(progress.warnings(), ["instance foo: the VM failed"]);
    stub.answer(Attach::Gone);
    instance.stop(&TO_THE_END).unwrap();
    assert_eq!(progress.warnings().len(), 1, "{:?}", progress.warnings());
}

/// As over a machine that is found gone, that wait has no bound.
#[skuld::test]
fn start_waits_on_for_the_process_of_a_vm_that_powered_off(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, _, instance) = found_running(home, true);
    stub.end_as(AwaitEndOutcome::ProcessRemains);

    let error = instance.start().expect_err("the stub launches nothing");

    assert!(error.message().contains("the stub backend launches nothing"), "{error}");
    let [(WaitKind::End, Some(_)), (WaitKind::Gone, None)] = stub.deadlines()[..] else {
        panic!("{:?}", stub.deadlines());
    };
}

#[skuld::test]
fn start_of_a_running_machine_that_nobody_asked_to_shut_down_does_nothing(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, _, instance) = found_running(home, false);

    instance.start().unwrap();

    assert_eq!(stub.calls(), ["attach"]);
}

/// The killed machine of an unfinished launch may leave macOS's process too.
#[skuld::test]
fn start_over_an_unfinished_launch_waits_for_the_process_its_kill_leaves(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, _, instance) = found_running(home, false);
    record_unfinished(instance.dir(), dead_machine(Vec::new()));

    let error = instance.start().expect_err("the stub launches nothing");

    assert!(error.message().contains("the stub backend launches nothing"), "{error}");
    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert_eq!(stub.deadlines(), [(WaitKind::Kill, None)]);
}

// Reboot ==============================================================================================================

/// The guest may not have read the request yet, and the new boot would.
#[skuld::test]
fn reboot_of_a_guest_that_was_asked_to_shut_down_is_refused(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    mark(instance.dir(), true);

    let error = instance.reboot().expect_err("the guest is shutting down");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("the guest was asked to shut down"), "{error}");
    assert!(error.message().contains("`devvm start foo`"), "{error}");
    assert_eq!(fx.fake.resets(), 0);
    assert_eq!(fx.server.connections(), 0, "its SSH may be gone already");
    assert!(is_marked(instance.dir()));
}
