//! `Instance::stop` by phase and flags: where it stalls, what it then reports and does, and until when each wait goes
//! on. The backend's answers are stated ([`StubBackend`]), so nothing here waits.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;

use super::ops_tests::shut_down_by;
use super::requested_tests::mark;
use super::{BUILD_SHUTDOWN_BOUND, StopBounds, StopOutcome, reach, request_shutdown, shut_down};
use super::{shut_down_by_command, shut_down_over};
use crate::access::session::session_tests::{deadline_on_demand, wait_until_passed};
use crate::access::{Deadline, Keepalive, RequestError, SshSession, VmExit, WaitError};
use crate::backend::table::table_tests::as_qemu;
use crate::backend::{AwaitEndOutcome, AwaitGoneOutcome, Backend, KillOutcome, Machine, MachineRecord, NOT_ASKED};
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_with_bound, instance_in, record_machine, running_machine, stub_fixture,
    watch_with,
};
use crate::engine::keys::ensure_keys;
use crate::engine::{DEFAULT_BOOT_BOUND, NoHooks};
use crate::exit::{ExitStatus, ExitWidth, conclude};
use crate::instance::dir::InstanceDir;
use crate::instance::record::record_tests::unfinished;
use crate::progress::{Task, Total};
use crate::test_support::fixtures::{ChannelProgress, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::sshd::{SshdOptions, TestSshd, refused_addr};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::vm::vm_tests::queued;
use crate::{Command, Error, ErrorKind, Instance, StopOptions, StopWait};

/// What an error that names the serial log says of macOS's process for a VM that has ended.
const PROCESS_HOLDS: &str = "the VM has ended, but macOS's process for it still holds its serial log";

/// No wait in these tests lasts: the stub says at once that its deadline has passed.
const HOUR: Duration = Duration::from_secs(3600);

/// How long a stop waits, by the timeout flag that says so.
const TIMEOUT: StopWait = StopWait::Within(HOUR);
const ZERO: StopWait = StopWait::NoWait;
const NO_TIMEOUT: StopWait = StopWait::Unbounded;

/// What a killed machine leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kill {
    /// No `--kill`.
    No,
    Clean,
    /// macOS's process for the VM outlasts the kill's bound.
    ProcessRemains,
}

/// What the error says besides why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Says {
    Nothing,
    /// That `--kill` would end the VM.
    SuggestKill,
    /// That the VM was killed.
    Killed,
    /// That the VM has ended and macOS's process for it has not.
    ProcessRemains,
    KilledAndProcessRemains,
}

impl Says {
    fn of(text: &str) -> Says {
        let remains = text.contains(PROCESS_HOLDS) && text.contains("the next `start` waits for it");
        match (text.contains("--kill"), text.contains("the VM was killed"), remains) {
            (false, false, false) => Says::Nothing,
            (true, false, false) => Says::SuggestKill,
            (false, true, false) => Says::Killed,
            (false, false, true) => Says::ProcessRemains,
            (false, true, true) => Says::KilledAndProcessRemains,
            other => panic!("{other:?}: {text}"),
        }
    }
}

pub(super) fn record_unfinished(dir: &InstanceDir, machine: crate::backend::MachineRecord) {
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |record| record.machine = Some(unfinished(machine.clone())))
        .unwrap();
}

/// How the request phase of a stop ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Answered,
    /// It was sent, and an error of the connection took the answer.
    Unanswered,
    /// The guest, or QEMU, answers with a failure.
    Refused,
    /// An error kept it from being sent.
    NotSent,
    /// The time for sending it ran out.
    OutOfTime,
}

/// What becomes of the VM once the request has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    PowersOff,
    /// It runs at every look with a deadline. A wait without one sees the end.
    StaysUp,
    /// The VM ends, and macOS's process for it does not until a wait without a deadline.
    ProcessRemains,
    /// QEMU stops the VM, so the wait for the power-off fails.
    VmStops,
    /// The VM's process ends with a failure status.
    VmFails,
}

/// How a stop without `--kill` ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// 0: the VM has ended.
    Stopped,
    /// 0: the guest was asked and may still run.
    Requested,
    /// This exit code, and the VM is left running.
    Fails(i32),
    /// 124: the VM has ended, and macOS's process for it has not.
    ProcessLeft,
    /// 125: the VM had failed, and is cleaned up after.
    VmFailed,
}

/// A wait for the machine's end, by the deadline it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Given {
    /// One look: the deadline had passed when the stop returned.
    Look,
    Time,
    NoLimit,
}

/// What a stop does after its request ended, over every combination. The table states how it ends without `--kill`.
///
/// With `--kill`, a stop that would fail kills the VM and keeps its exit code, or exits 124 when it does not wait. One
/// that would leave the guest to its shutdown kills it and exits 124; when the VM has ended, nothing is killed, and it
/// exits 124 for the process that remains. The other endings are the same. A VM that failed is reported alike with and
/// without `--kill`, whatever became of the request, and is no longer recorded unless macOS's process for it remains.
///
/// A guest that an earlier stop asked, or that this request may have reached without a refusal, gets the time of the
/// wait. Any other gets one look, and then the stop reports what became of its request. macOS's process of a VM that had
/// ended without being asked by this stop gets the time that is left.
#[skuld::test]
fn what_a_stop_does_after_its_request_ended(#[fixture(unicode_home)] home: &Path) {
    use Ending::{Fails, ProcessLeft, Requested, Stopped, VmFailed};
    use Request::{Answered, NotSent, OutOfTime, Refused, Unanswered};
    let either: &[bool] = &[false, true];
    let (first, second): (&[bool], &[bool]) = (&[false], &[true]);
    let table = [
        // request, whether an earlier stop had asked, wait, [powers off, stays up, process remains, VM stops]
        (
            Answered,
            either,
            TIMEOUT,
            [Stopped, Fails(124), ProcessLeft, Fails(125)],
        ),
        (Answered, either, ZERO, [Stopped, Requested, Requested, Fails(125)]),
        (Answered, either, NO_TIMEOUT, [Stopped, Stopped, Stopped, Fails(125)]),
        (
            Unanswered,
            either,
            TIMEOUT,
            [Stopped, Fails(124), ProcessLeft, Fails(125)],
        ),
        (Unanswered, either, ZERO, [Stopped, Fails(125), Requested, Fails(125)]),
        (Unanswered, either, NO_TIMEOUT, [Stopped, Stopped, Stopped, Fails(125)]),
        (Refused, second, TIMEOUT, [Stopped, Fails(124), ProcessLeft, Fails(125)]),
        (Refused, second, ZERO, [Stopped, Fails(125), Requested, Fails(125)]),
        (Refused, second, NO_TIMEOUT, [Stopped, Stopped, Stopped, Fails(125)]),
        (Refused, first, TIMEOUT, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (Refused, first, ZERO, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (Refused, first, NO_TIMEOUT, [Stopped, Fails(125), Stopped, Fails(125)]),
        (NotSent, second, TIMEOUT, [Stopped, Fails(124), ProcessLeft, Fails(125)]),
        (NotSent, second, ZERO, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (NotSent, second, NO_TIMEOUT, [Stopped, Stopped, Stopped, Fails(125)]),
        (NotSent, first, TIMEOUT, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (NotSent, first, ZERO, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (NotSent, first, NO_TIMEOUT, [Stopped, Fails(125), Stopped, Fails(125)]),
        (
            OutOfTime,
            second,
            TIMEOUT,
            [Stopped, Fails(124), ProcessLeft, Fails(125)],
        ),
        (OutOfTime, second, ZERO, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (OutOfTime, second, NO_TIMEOUT, [Stopped, Stopped, Stopped, Fails(125)]),
        (
            OutOfTime,
            first,
            TIMEOUT,
            [Stopped, Fails(124), ProcessLeft, Fails(124)],
        ),
        (OutOfTime, first, ZERO, [Stopped, Fails(125), ProcessLeft, Fails(125)]),
        (OutOfTime, first, NO_TIMEOUT, [Stopped, Fails(125), Stopped, Fails(125)]),
    ];
    let kills = [Kill::No, Kill::Clean, Kill::ProcessRemains];
    let mut rows = Vec::new();
    for (request, founds, wait, endings) in table {
        for &found in founds {
            let [off, up, remains, stops] = endings;
            for (then, ending) in [
                (Then::PowersOff, off),
                (Then::StaysUp, up),
                (Then::ProcessRemains, remains),
                (Then::VmStops, stops),
                (Then::VmFails, VmFailed),
            ] {
                rows.extend(kills.map(|kill| (request, found, wait, then, kill, ending)));
            }
        }
    }
    assert_eq!(rows.len(), 5 * 2 * 3 * 5 * 3, "every combination once");
    let mut wrong = Vec::new();
    for (n, (request, found, wait, then, kill, ending)) in rows.into_iter().enumerate() {
        let row = format!("{request:?}, asked before {found}, {wait:?}, {then:?}, kill {kill:?}");
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();

        let (seen, text) = stop_after(home, request, found, wait, then, kill);

        let (exit, killed) = match (ending, kill) {
            (Stopped, _) | (Requested, Kill::No) => (0, false),
            (ProcessLeft, _) => (124, false),
            (VmFailed, _) => (125, false),
            (Requested, _) => (124, then != Then::ProcessRemains),
            (Fails(exit), Kill::No) => (exit, false),
            (Fails(exit), _) => (if wait == ZERO { 124 } else { exit }, true),
        };
        let only_process = ending == ProcessLeft || (ending == Requested && exit != 0 && !killed);
        let failed = exit != 0 && !only_process;
        let gets_time = found || matches!(request, Answered | Unanswered);
        let cleaned_up = killed || ending == VmFailed;
        let still_recorded = ending != Stopped && !(cleaned_up && kill != Kill::ProcessRemains);
        let of_wait = match wait {
            StopWait::Within(_) => Given::Time,
            StopWait::NoWait => Given::Look,
            StopWait::Unbounded => Given::NoLimit,
        };
        let expected = Seen {
            exit,
            says: match (killed, kill) {
                (true, Kill::ProcessRemains) => Says::KilledAndProcessRemains,
                (true, _) => Says::Killed,
                (false, Kill::ProcessRemains) if ending == VmFailed => Says::ProcessRemains,
                (false, _) if only_process => Says::ProcessRemains,
                (false, _) if exit == 124 => Says::SuggestKill,
                (false, _) => Says::Nothing,
            },
            killed: cleaned_up,
            marked: still_recorded.then_some(found || matches!(request, Answered | Unanswered)),
            not_asked: failed && matches!(request, NotSent | OutOfTime),
            names_request: failed && request != Answered,
            names_vm_failure: failed && matches!(then, Then::VmStops | Then::VmFails),
            names_timeout: failed && then == Then::StaysUp && gets_time && wait == TIMEOUT,
            warned: if gets_time && request != Answered && wait == NO_TIMEOUT {
                (1, 1)
            } else {
                (0, 0)
            },
            given: if gets_time && wait == NO_TIMEOUT && matches!(then, Then::VmStops | Then::VmFails) {
                // The look that tells a VM that failed from a wait that did.
                vec![Given::NoLimit, Given::Look]
            } else if gets_time && wait != ZERO {
                vec![of_wait]
            } else if ending == ProcessLeft || (then == Then::ProcessRemains && ending == Stopped) {
                let left = if wait == NO_TIMEOUT {
                    Given::NoLimit
                } else {
                    Given::Time
                };
                vec![Given::Look, left]
            } else {
                vec![Given::Look]
            },
        };
        println!("{row}: {seen:?} {text}");
        if seen != expected {
            wrong.push(format!(
                "{row}:\n  expected {expected:?}\n  seen     {seen:?}\n  {text}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{} rows are wrong\n{}", wrong.len(), wrong.join("\n"));
}

/// What a row of [`what_a_stop_does_after_its_request_ended`] shows.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    exit: i32,
    says: Says,
    /// Whether `Machine::kill` was called, to kill or to clean up.
    killed: bool,
    /// The mark of the machine, if it is still recorded.
    marked: Option<bool>,
    /// Whether the error says that this stop asked nothing.
    not_asked: bool,
    /// Whether the error names what the request ended with.
    names_request: bool,
    /// Whether the error names why QEMU stopped the VM, or how its process failed.
    names_vm_failure: bool,
    /// Whether the error says that the guest had its time.
    names_timeout: bool,
    /// The warnings that name what the request ended with: before the wait for the end, and in all.
    warned: (usize, usize),
    given: Vec<Given>,
}

/// What a request that goes wrong ends with.
const REQUEST_ERROR: &str = "the request went wrong";

/// What the wait for the end of a VM that QEMU stops fails with.
const VM_STOPPED: &str = "the VM stopped (io-error) while it was shutting down";

/// The error of a VM whose process ends with a failure status.
const VM_FAILED: &str = "the VM failed as it ended: QEMU ended with exit code: 1";

/// From now on `stub` finds a machine whose request ends as `request`, and which then does as `then` and `kill` say.
fn state(stub: &StubBackend, request: Request, then: Then, kill: Kill) {
    let error = Error::new(ErrorKind::Io, REQUEST_ERROR);
    match request {
        Request::Answered => {}
        Request::Unanswered => stub.fail_request(RequestError::unanswered(error)),
        Request::Refused => stub.fail_request(RequestError::Refused(error)),
        Request::NotSent => stub.fail_request(RequestError::not_sent(error)),
        Request::OutOfTime => stub.fail_request(RequestError::NotSent(WaitError::OutOfTime(error))),
    }
    match then {
        Then::PowersOff => {}
        Then::StaysUp => stub.never_end(),
        Then::ProcessRemains => stub.end_as(AwaitEndOutcome::ProcessRemains),
        Then::VmStops => stub.fail_with("await_end", Error::new(ErrorKind::Unavailable, VM_STOPPED)),
        Then::VmFails => stub.end_as(AwaitEndOutcome::Failed(Error::new(ErrorKind::Io, VM_FAILED))),
    }
    if kill == Kill::ProcessRemains {
        stub.kill_as(KillOutcome::ProcessRemains);
    }
}

/// Stops a machine whose request ends as `request`; what that shows, and the text of the error.
fn stop_after(home: &Path, request: Request, found: bool, wait: StopWait, then: Then, kill: Kill) -> (Seen, String) {
    let (fx, stub, progress) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &running_machine(home, refused_addr()));
    mark(&dir, found);
    state(&stub, request, then, kill);
    let losses = move || {
        let warnings = progress.warnings();
        warnings.iter().filter(|w| w.contains(REQUEST_ERROR)).count()
    };
    // The warnings given by the time the machine's end is first waited for.
    let warned_before: Arc<Mutex<Option<usize>>> = Arc::default();
    stub.on_stop({
        let (stub, losses, warned_before) = (Arc::downgrade(&stub), losses.clone(), warned_before.clone());
        move || {
            if stub.upgrade().unwrap().calls().last().unwrap() == "await_end" {
                warned_before.lock().unwrap().get_or_insert_with(&losses);
            }
        }
    });
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let stopped = instance.stop(&StopOptions {
        wait,
        kill: kill != Kill::No,
    });

    let after = Instant::now();
    let text = stopped.as_ref().err().map_or(String::new(), |e| e.message().to_owned());
    let log = home.join("serial.log").display().to_string();
    assert!(text.is_empty() || text.matches(&log).count() == 1, "{text}");
    let warned_before = warned_before.lock().unwrap().unwrap_or(0);
    let seen = Seen {
        exit: conclude(None, &stopped.map(|()| ExitStatus::Code(0)), ExitWidth::LowByte).exit,
        says: Says::of(&text),
        killed: stub.calls().contains(&"kill".to_owned()),
        marked: dir.record().unwrap().machine.map(|machine| machine.shutdown_requested),
        not_asked: text.contains(NOT_ASKED),
        names_request: text.contains(REQUEST_ERROR),
        names_vm_failure: text.contains(VM_STOPPED) || text.contains(VM_FAILED),
        names_timeout: text.contains("did not power off within 1h"),
        warned: (warned_before, losses()),
        given: stub
            .deadlines()
            .into_iter()
            .filter(|(wait, _)| *wait == WaitKind::End)
            .map(|(_, deadline)| match deadline {
                None => Given::NoLimit,
                Some(deadline) if deadline <= after => Given::Look,
                Some(_) => Given::Time,
            })
            .collect(),
    };
    (seen, text)
}

/// When only macOS's process for the VM is left as the stop begins, there is no guest to ask and nothing to kill.
#[skuld::test]
fn a_stop_of_a_vm_that_had_ended_reports_the_process_that_remains(#[fixture(unicode_home)] home: &Path) {
    for n in 0..8 {
        let [unfinished, waits, kill] = [n & 1 != 0, n & 2 != 0, n & 4 != 0];
        let row = format!("unfinished {unfinished}, waits {waits}, kill {kill}");
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, _) = stub_fixture(home, Attach::Gone);
        stub.gone_as(AwaitGoneOutcome::ProcessRemains);
        let dir = instance_in(&fx, "foo", home);
        let mut machine = dead_machine(Vec::new());
        machine.serial_log = home.join("serial.log");
        if unfinished {
            record_unfinished(&dir, machine);
        } else {
            record_machine(&dir, &machine);
        }

        let error = Instance::open_in(&fx.engine, "foo")
            .unwrap()
            .stop(&StopOptions {
                wait: if waits { TIMEOUT } else { ZERO },
                kill,
            })
            .expect_err("the process remains");

        assert_eq!(error.kind(), ErrorKind::TimedOut, "{row}: {error}");
        assert_eq!(Says::of(error.message()), Says::ProcessRemains, "{row}: {error}");
        let log = home.join("serial.log").display().to_string();
        assert_eq!(error.message().matches(&log).count(), 1, "{row}: {error}");
        assert!(!stub.calls().contains(&"kill".to_owned()), "{row}: {:?}", stub.calls());
        assert!(dir.record().unwrap().machine.is_some(), "{row}: still recorded");
    }
}

/// Whether the VM failed is then not known, and a stop without `--kill` leaves it.
#[skuld::test]
fn a_wait_without_a_limit_that_fails_names_the_look_that_failed_too(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &running_machine(home, refused_addr()));
    stub.fail(&["await_end"]);

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&StopOptions {
            wait: NO_TIMEOUT,
            kill: false,
        })
        .expect_err("the wait fails");

    let refuses = "the stub machine refuses to await_end";
    let log = home.join("serial.log");
    assert_eq!(
        error.message(),
        format!(
            "{refuses}; looking whether the VM has ended failed (io: {refuses}) (serial log: {})",
            log.display()
        )
    );
    assert_eq!(stub.calls(), ["attach", "request_shutdown", "await_end", "await_end"]);
}

/// The failure is reported once, by the first stop that learns of it: from the wait for the end or from the machine that is
/// gone.
#[skuld::test]
fn a_stop_of_a_vm_that_failed_by_itself_fails_once(#[fixture(unicode_home)] home: &Path) {
    for n in 0..12 {
        let [gone, kill] = [n & 1 != 0, n & 2 != 0];
        let wait = [TIMEOUT, ZERO, NO_TIMEOUT][n >> 2];
        let row = format!("gone {gone}, {wait:?}, kill {kill}");
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, progress) = stub_fixture(home, if gone { Attach::Gone } else { Attach::Running });
        let error = Error::new(ErrorKind::Io, VM_FAILED);
        stub.gone_with(error.clone());
        stub.end_as(AwaitEndOutcome::Failed(error));
        let dir = instance_in(&fx, "foo", home);
        let mut machine = dead_machine(Vec::new());
        machine.serial_log = home.join("serial.log");
        record_machine(&dir, &machine);
        let instance = Instance::open_in(&fx.engine, "foo").unwrap();
        let options = StopOptions { wait, kill };

        let error = instance.stop(&options).expect_err(&row);

        assert_eq!(error.kind(), ErrorKind::Io, "{row}: {error}");
        assert_eq!(
            error.message(),
            format!("{VM_FAILED} (serial log: {})", home.join("serial.log").display()),
            "{row}"
        );
        assert_eq!(stub.calls().contains(&"kill".to_owned()), !gone, "{row}");
        assert!(dir.record().unwrap().machine.is_none(), "{row}: still recorded");
        instance.stop(&options).expect(&row);
        assert_eq!(progress.warnings(), Vec::<String>::new(), "{row}");
    }
}

/// The record stays while the clean-up is not done, for the process that macOS has not ended or the kill that failed.
#[skuld::test]
fn a_stop_that_leaves_the_record_of_a_vm_that_failed_reports_the_failure_once_too(
    #[fixture(unicode_home)] home: &Path,
) {
    /// How the first stop finds the VM, which has failed, and what is left when it returns.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum First {
        FindsItGone,
        CleansUp,
        FailsToCleanUp,
    }
    let log = home.join("serial.log");
    let remains = format!("{VM_FAILED}; {PROCESS_HOLDS}; the next `start` waits for it");
    let uncleaned = format!("{VM_FAILED}; cleaning up failed as well (io: the stub machine refuses to kill)");
    for (first, says, waits) in [
        (First::FindsItGone, &remains, &[TIMEOUT, ZERO][..]),
        (First::CleansUp, &remains, &[TIMEOUT, ZERO, NO_TIMEOUT]),
        (First::FailsToCleanUp, &uncleaned, &[TIMEOUT, ZERO, NO_TIMEOUT]),
    ] {
        for (&wait, kill) in waits.iter().flat_map(|wait| [(wait, false), (wait, true)]) {
            let row = format!("{first:?}, {wait:?}, kill {kill}");
            let case = &home.join(row.replace([':', ' ', ','], "-"));
            std::fs::create_dir_all(case).unwrap();
            let (fx, stub, progress) = stub_fixture(case, Attach::Running);
            stub.gone_with(Error::new(ErrorKind::Io, VM_FAILED));
            stub.end_as(AwaitEndOutcome::Failed(Error::new(ErrorKind::Io, VM_FAILED)));
            stub.gone_as(AwaitGoneOutcome::ProcessRemains);
            match first {
                First::FindsItGone => stub.answer(Attach::Gone),
                First::CleansUp => stub.kill_as(KillOutcome::ProcessRemains),
                First::FailsToCleanUp => stub.fail(&["kill"]),
            }
            let dir = instance_in(&fx, "foo", case);
            record_machine(&dir, &running_machine(home, refused_addr()));
            let instance = Instance::open_in(&fx.engine, "foo").unwrap();
            let options = StopOptions { wait, kill };

            let error = instance.stop(&options).expect_err(&row);

            assert_eq!(error.kind(), ErrorKind::Io, "{row}: {error}");
            assert_eq!(
                error.message(),
                format!("{says} (serial log: {})", log.display()),
                "{row}"
            );
            assert!(dir.record().unwrap().machine.is_some(), "{row}: no longer recorded");

            stub.answer(Attach::Gone);
            if wait != NO_TIMEOUT {
                let error = instance.stop(&options).expect_err(&row);
                assert_eq!(error.kind(), ErrorKind::TimedOut, "{row}: {error}");
                assert!(!error.message().contains(VM_FAILED), "{row}: {error}");
            }
            stub.gone_as(AwaitGoneOutcome::Gone);
            instance.stop(&options).expect(&row);
            assert!(dir.record().unwrap().machine.is_none(), "{row}: still recorded");
            assert_eq!(progress.warnings(), Vec::<String>::new(), "{row}");
        }
    }
}

/// A VM whose end cannot be observed may still run, and nothing was sent to its guest.
#[skuld::test]
fn a_stop_whose_watch_of_the_vm_fails_before_the_command_is_sent_asks_again(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    let (fails, failure) = std::sync::mpsc::channel::<()>();
    let watch = VmExit::when(move || {
        let _ = failure.recv();
        Err(Error::new(ErrorKind::Io, "the VM process cannot be waited on"))
    })
    .unwrap();
    let process = instance.dir().record().unwrap().machine.unwrap().machine.process;
    watch_with(&fx.engine, process, watch.clone());
    // The session is up by the time the command is wrapped, and its channel is not asked for yet.
    fx.guests.on_wrap(move || {
        let _ = fails.send(());
        crate::access::runtime::wait(watch.gone());
    });

    instance
        .stop(&StopOptions {
            wait: TIMEOUT,
            kill: false,
        })
        .unwrap();

    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(fx.server.connections(), 2);
    assert_eq!(stub.calls(), ["attach", "await_end"]);
}

/// The machine of a launch that did not finish is killed, and macOS's process for it outlasts the time.
#[skuld::test]
fn stop_of_an_unfinished_launch_whose_kill_leaves_the_process_says_so(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let mut machine = dead_machine(Vec::new());
    machine.serial_log = home.join("serial.log");
    record_unfinished(&dir, machine);
    stub.kill_as(KillOutcome::ProcessRemains);

    let before = Instant::now();
    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&StopOptions {
            wait: TIMEOUT,
            kill: false,
        })
        .expect_err("the process remains");
    let during = [before, Instant::now()];

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains(PROCESS_HOLDS), "{error}");
    let log = home.join("serial.log").display().to_string();
    assert_eq!(error.message().matches(&log).count(), 1, "{error}");
    assert_eq!(stub.calls(), ["attach", "kill"]);
    let [(WaitKind::Kill, deadline)] = stub.deadlines()[..] else {
        panic!("{:?}", stub.deadlines());
    };
    assert_bounded("the end of the killed machine", deadline, HOUR, during);
    assert!(dir.record().unwrap().machine.is_some(), "the machine is still recorded");
}

/// The deadlines a stop that waits as `wait` says hands to its waits, over a backend that finds `attach`, and the time before and
/// after the stop.
fn deadlines(home: &Path, attach: Attach, wait: StopWait) -> (Vec<(WaitKind, Option<Instant>)>, [Instant; 2]) {
    let (fx, stub, _) = stub_fixture(home, attach);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    let before = Instant::now();
    instance.stop(&StopOptions { wait, kill: false }).unwrap();
    (stub.deadlines(), [before, Instant::now()])
}

/// Asserts that `deadline` is `bound` after a moment between `during`.
pub(crate) fn assert_bounded(what: &str, deadline: Option<Instant>, bound: Duration, during: [Instant; 2]) {
    let deadline = deadline.unwrap_or_else(|| panic!("{what} has no bound"));
    assert!(
        (during[0] + bound..=during[1] + bound).contains(&deadline),
        "{what} is not bounded by {bound:?}"
    );
}

#[skuld::test]
fn each_wait_of_a_stop_is_given_the_bound_of_its_phase(#[fixture(unicode_home)] home: &Path) {
    use WaitKind::{Answered, End, Gone, Sent};
    let handshake = Keepalive::STANDARD.handshake_bound().unwrap();
    let home = |name: &str| {
        let home = home.join(name);
        std::fs::create_dir_all(&home).unwrap();
        home
    };

    for (name, wait, bound) in [("t", TIMEOUT, HOUR), ("zero", ZERO, handshake)] {
        let (found, during) = deadlines(&home(name), Attach::Running, wait);
        let [(Sent, sent), (Answered, answered), (End, end)] = found[..] else {
            panic!("{name}: {found:?}");
        };
        assert_bounded(name, sent, bound, during);
        assert_eq!(answered, sent, "{name}: one deadline");
        if wait == ZERO {
            assert_bounded("the look at the end", end, Duration::ZERO, during);
        } else {
            assert_eq!(end, sent, "{name}: one deadline");
        }
        let (gone, during) = deadlines(&home(&format!("{name}-gone")), Attach::Gone, wait);
        let [(Gone, gone)] = gone[..] else {
            panic!("{name}: {gone:?}");
        };
        assert_bounded(name, gone, bound, during);
    }

    let (found, during) = deadlines(&home("none"), Attach::Running, NO_TIMEOUT);
    let [(Sent, sent), (Answered, None), (End, None)] = found[..] else {
        panic!("{found:?}");
    };
    assert_bounded("sending without a timeout", sent, DEFAULT_BOOT_BOUND, during);
    let (gone, _) = deadlines(&home("none-gone"), Attach::Gone, NO_TIMEOUT);
    assert_eq!(gone, [(Gone, None)]);
}

/// Shuts the machine recorded in `dir` down as a build does.
fn shut_down_step(fx: &EngineFixture, stub: &StubBackend, dir: &InstanceDir) -> crate::Result<StopOutcome> {
    let op = dir.op_exclusive().unwrap();
    let record = dir.record().unwrap();
    let guest = fx.engine.guests().os(record.guest).unwrap();
    let mut machine = stub.attach(&record.machine.unwrap().machine).unwrap();
    let task = fx.engine.progress().task("the step", Total::Unknown);
    shut_down(&fx.engine, dir, &op, &*guest, &mut *machine, &task)
}

#[skuld::test]
fn a_build_bounds_asking_by_the_boot_bound_and_the_power_off_by_its_own(#[fixture(unicode_home)] home: &Path) {
    /// Not the default, which a shutdown that ignores the engine's would give.
    const BOOT_BOUND: Duration = Duration::from_secs(7 * 60);
    let (mut fx, stub, progress) = stub_fixture(home, Attach::Running);
    fx.engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(stub.clone()),
        fx.guests.clone(),
        progress,
        BOOT_BOUND,
        Arc::new(NoHooks),
    );
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));
    stub.never_end();

    let before = Instant::now();
    let ended = shut_down_step(&fx, &stub, &dir);
    let during = [before, Instant::now()];

    let Ok(StopOutcome::Failed(error)) = ended else {
        panic!("the guest stays up, and its VM is killed");
    };
    assert!(error.message().contains("did not power off within 2h"), "{error}");
    let deadlines = stub.deadlines();
    let [
        (WaitKind::Sent, sent),
        (WaitKind::Answered, answered),
        (WaitKind::End, end),
        (WaitKind::Kill, _),
    ] = deadlines[..]
    else {
        panic!("{deadlines:?}");
    };
    assert_bounded("asking the guest", sent, BOOT_BOUND, during);
    assert_bounded("the power-off", end, BUILD_SHUTDOWN_BOUND, during);
    assert_eq!(answered, end, "one deadline");
}

/// How the shutdown of a build's VM ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepEnding {
    /// The guest shut down.
    Ended,
    /// The VM was killed; the error's kind.
    Killed(ErrorKind),
    /// The VM had ended without a kill, after a refused or unsent request; the error's kind.
    EndedByItself(ErrorKind),
    /// The VM's process ended with a failure status, which is the error.
    VmFailed,
    /// The VM ended, and macOS's process for it did not: before a kill, or after one.
    ProcessRemains { killed: bool },
}

/// What the error of a build says of a VM that ended without a kill.
const BY_ITSELF: &str = "the VM ended by itself";

#[skuld::test]
fn a_build_whose_shutdown_fails_kills_a_vm_that_still_runs_and_says_why(#[fixture(unicode_home)] home: &Path) {
    use ErrorKind::{Io, TimedOut, Unavailable};
    use Request::{Answered, NotSent, OutOfTime, Refused, Unanswered};
    use StepEnding::{Ended, EndedByItself, Killed, ProcessRemains, VmFailed};
    let no_power_off = "the guest did not power off within 2h";
    let lost = "the answer to the request to shut down was lost";
    let not_sent = "the request to shut down could not be sent";
    let rows: [(Request, Then, Kill, StepEnding, &[&str]); 24] = [
        (Answered, Then::PowersOff, Kill::Clean, Ended, &[]),
        (Answered, Then::VmFails, Kill::Clean, VmFailed, &[]),
        // The guest may have taken the request: how the VM ends tells.
        (Unanswered, Then::PowersOff, Kill::Clean, Ended, &[]),
        (Unanswered, Then::VmFails, Kill::Clean, VmFailed, &[REQUEST_ERROR, lost]),
        (
            Unanswered,
            Then::VmStops,
            Kill::Clean,
            Killed(Unavailable),
            &[VM_STOPPED, REQUEST_ERROR, lost],
        ),
        (
            Unanswered,
            Then::ProcessRemains,
            Kill::Clean,
            ProcessRemains { killed: false },
            &[REQUEST_ERROR, lost],
        ),
        // A request that the guest did not get is final, however the VM ends.
        (
            Refused,
            Then::PowersOff,
            Kill::Clean,
            EndedByItself(Io),
            &[REQUEST_ERROR],
        ),
        (
            NotSent,
            Then::PowersOff,
            Kill::Clean,
            EndedByItself(Io),
            &[REQUEST_ERROR, NOT_ASKED],
        ),
        (
            OutOfTime,
            Then::PowersOff,
            Kill::Clean,
            EndedByItself(TimedOut),
            &["the guest did not shut down within 10m", REQUEST_ERROR, NOT_ASKED],
        ),
        (
            Refused,
            Then::VmFails,
            Kill::Clean,
            VmFailed,
            &[REQUEST_ERROR, "the request to shut down was refused"],
        ),
        (
            NotSent,
            Then::VmFails,
            Kill::Clean,
            VmFailed,
            &[REQUEST_ERROR, not_sent, NOT_ASKED],
        ),
        (
            OutOfTime,
            Then::VmFails,
            Kill::Clean,
            VmFailed,
            &[REQUEST_ERROR, not_sent, NOT_ASKED],
        ),
        // The kill that cleans up after it leaves macOS's process.
        (
            Answered,
            Then::VmFails,
            Kill::ProcessRemains,
            ProcessRemains { killed: false },
            &[VM_FAILED],
        ),
        (
            Refused,
            Then::ProcessRemains,
            Kill::Clean,
            ProcessRemains { killed: false },
            &[REQUEST_ERROR, BY_ITSELF],
        ),
        (
            Refused,
            Then::VmStops,
            Kill::Clean,
            Killed(Io),
            &[REQUEST_ERROR, VM_STOPPED],
        ),
        (
            Refused,
            Then::StaysUp,
            Kill::ProcessRemains,
            ProcessRemains { killed: true },
            &[REQUEST_ERROR],
        ),
        (Answered, Then::StaysUp, Kill::Clean, Killed(TimedOut), &[no_power_off]),
        (
            Unanswered,
            Then::StaysUp,
            Kill::Clean,
            Killed(TimedOut),
            &[no_power_off, REQUEST_ERROR, lost],
        ),
        (Refused, Then::StaysUp, Kill::Clean, Killed(Io), &[REQUEST_ERROR]),
        (
            NotSent,
            Then::StaysUp,
            Kill::Clean,
            Killed(Io),
            &[REQUEST_ERROR, NOT_ASKED],
        ),
        (
            OutOfTime,
            Then::StaysUp,
            Kill::Clean,
            Killed(TimedOut),
            &["the guest did not shut down within 10m", REQUEST_ERROR, NOT_ASKED],
        ),
        (Answered, Then::VmStops, Kill::Clean, Killed(Unavailable), &[VM_STOPPED]),
        (
            Answered,
            Then::ProcessRemains,
            Kill::Clean,
            ProcessRemains { killed: false },
            &[],
        ),
        (
            Answered,
            Then::StaysUp,
            Kill::ProcessRemains,
            ProcessRemains { killed: true },
            &[no_power_off],
        ),
    ];
    let mut wrong = Vec::new();
    for (n, (request, then, kill, expected, names)) in rows.into_iter().enumerate() {
        let row = format!("{request:?}, {then:?}, kill {kill:?}");
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, progress) = stub_fixture(home, Attach::Running);
        let dir = instance_in(&fx, "foo", home);
        record_machine(&dir, &running_machine(home, refused_addr()));
        state(&stub, request, then, kill);

        let ended = shut_down_step(&fx, &stub, &dir);

        let killed = stub.calls().contains(&"kill".to_owned());
        let (ending, text) = match ended {
            Ok(StopOutcome::Ended) => (Ended, String::new()),
            Ok(StopOutcome::Failed(error)) => {
                let (kind, text) = (error.kind(), error.message());
                let ending = if text.starts_with(VM_FAILED) && kind == Io {
                    VmFailed
                } else if text.contains(BY_ITSELF) {
                    EndedByItself(kind)
                } else {
                    Killed(kind)
                };
                (ending, text.to_owned())
            }
            Err(error) if error.message().contains(PROCESS_HOLDS) => {
                let killed = killed && then != Then::VmFails;
                (ProcessRemains { killed }, error.message().to_owned())
            }
            Err(error) => {
                wrong.push(format!("{row}: {error}"));
                continue;
            }
        };
        println!("{row}: {ending:?} {text}");
        let log = home.join("serial.log").display().to_string();
        let of_stop = ["--kill", "--timeout", "devvm stop", "`stop`", "`start`"];
        let says_killed = matches!(expected, Killed(_) | ProcessRemains { killed: true });
        let by_itself = matches!(expected, EndedByItself(_)) || names.contains(&BY_ITSELF);
        let right = ending == expected
            // A machine that failed is left to `kill`, which clears up after it.
            && killed == (says_killed || then == Then::VmFails)
            && text.contains("the VM was killed") == says_killed
            && text.contains(BY_ITSELF) == by_itself
            && !(then == Then::VmFails && text.contains("looking whether the VM has ended failed"))
            && names.iter().all(|name| text.contains(name))
            && !of_stop.iter().any(|word| text.contains(word))
            && text.matches(&log).count() == usize::from(expected != Ended)
            && progress.warnings().is_empty();
        if !right {
            wrong.push(format!(
                "{row}: expected {expected:?}, seen {ending:?}, killed {killed}\n  {text}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{} rows are wrong\n{}", wrong.len(), wrong.join("\n"));
}

/// The failure of the VM stays the error, and the failed clean-up after it does not read as a kill of a VM that ran.
#[skuld::test]
fn a_build_whose_vm_failed_and_cannot_be_cleaned_up_names_both(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &running_machine(home, refused_addr()));
    state(&stub, Request::Answered, Then::VmFails, Kill::Clean);
    stub.fail(&["kill"]);

    let Err(error) = shut_down_step(&fx, &stub, &dir) else {
        panic!("the machine is not cleaned up");
    };

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    let message = error.message();
    assert!(message.starts_with(VM_FAILED), "{error}");
    assert!(message.contains("refuses to kill"), "{error}");
    for of_a_kill in ["to be killed", "was killed", BY_ITSELF] {
        assert!(!message.contains(of_a_kill), "{of_a_kill}: {error}");
    }
}

/// The time of a stop is the guest's: the wait for other commands on the instance is not taken from it.
#[skuld::test]
fn the_time_of_a_stop_starts_once_it_holds_the_instance(#[fixture(unicode_home)] home: &Path) {
    let handshake = Keepalive::STANDARD.handshake_bound().unwrap();
    for (name, wait, bound) in [
        ("t", TIMEOUT, HOUR),
        ("zero", ZERO, handshake),
        ("none", NO_TIMEOUT, DEFAULT_BOOT_BOUND),
    ] {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let (mut fx, stub, _) = stub_fixture(home, Attach::Running);
        let dir = instance_in(&fx, "foo", home);
        record_machine(&dir, &dead_machine(Vec::new()));
        let (progress, messages) = ChannelProgress::new();
        fx.engine = engine_with_bound(
            fx.env.dirs.clone(),
            &TestHost,
            as_qemu(stub.clone()),
            fx.guests.clone(),
            progress,
            DEFAULT_BOOT_BOUND,
            Arc::new(NoHooks),
        );
        let instance = Instance::open_in(&fx.engine, "foo").unwrap();
        let other = dir.op_exclusive().unwrap();

        let released = std::thread::scope(|scope| {
            let stop = scope.spawn(|| instance.stop(&StopOptions { wait, kill: false }));
            queued(&messages, 1);
            let released = Instant::now();
            drop(other);
            stop.join().unwrap().unwrap();
            released
        });

        let deadlines = stub.deadlines();
        let Some((WaitKind::Sent, Some(sent))) = deadlines.first() else {
            panic!("{name}: {deadlines:?}");
        };
        assert!(*sent >= released + bound, "{name}: the wait for the instance counted");
    }
}

/// A build's guest that drops the session before the command is sent is asked again, as a stop's is.
#[skuld::test]
fn a_build_asks_again_after_a_session_that_ended_before_the_command_was_sent(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    fx.server.drop_on_channel_opens(1);

    let ended = shut_down_step(&fx, &stub, instance.dir());

    assert!(matches!(ended, Ok(StopOutcome::Ended)));
    assert_eq!(fx.server.connections(), 2);
    assert_eq!(fx.server.commands(), ["exit 0"]);
}

/// The session and the machine of a guest whose shutdown command is `command`, and a task, handed to `end`.
fn with_session<R>(
    home: &Path,
    command: &str,
    then: Then,
    end: impl FnOnce(&EngineFixture, &SshSession, &Command, &mut dyn Machine, &Task) -> R,
) -> (R, Arc<StubBackend>) {
    let (fx, stub, instance) = shut_down_by(home, command);
    state(&stub, Request::Answered, then, Kill::No);
    let op = instance.dir().op_exclusive().unwrap();
    let record = instance.dir().record().unwrap();
    let (mut running, session) = reach(&fx.engine, instance.dir(), &record, &op).unwrap();
    let task = fx.engine.progress().task("the step", Total::Unknown);
    let ended = end(&fx, &session, &Command::new([command]), &mut *running.machine, &task);
    drop(task);
    (ended, stub)
}

/// A guest shut down over its session gets [`BUILD_SHUTDOWN_BOUND`] to power off.
#[skuld::test]
fn a_build_that_shuts_a_guest_down_over_its_session_bounds_the_power_off(#[fixture(unicode_home)] home: &Path) {
    let before = Instant::now();
    let (ended, stub) = with_session(home, "exit 0", Then::StaysUp, |fx, session, command, machine, task| {
        let guest = fx.engine.guests().os(crate::GuestKind::Linux).unwrap();
        shut_down_by_command(&*guest, session, command, machine, HOUR, task)
    });
    let during = [before, Instant::now()];

    let [(WaitKind::End, end)] = stub.deadlines()[..] else {
        panic!("{:?}", stub.deadlines());
    };
    assert_bounded("the power-off", end, BUILD_SHUTDOWN_BOUND, during);
    let error = ended.expect_err("the guest stays up");
    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    let log = home.join("serial.log");
    let text = format!("the guest did not power off within 2h (serial log: {})", log.display());
    assert_eq!(error.message(), text);
    assert_eq!(stub.calls(), ["attach", "await_end"], "the kill is the caller's");
}

/// How a build's guest that is asked over its session ends, by the shutdown command and what the VM then does.
#[skuld::test]
fn a_build_that_shuts_a_guest_down_over_its_session_says_why_it_failed(#[fixture(unicode_home)] home: &Path) {
    /// Its kind, and what it names.
    type Failure = (ErrorKind, &'static [&'static str]);
    const REFUSED: &str = "the request to shut down was refused";
    let rows: [(&str, Then, Option<Failure>); 9] = [
        ("exit 0", Then::PowersOff, None),
        ("drop-connection", Then::PowersOff, None),
        // macOS's process for the VM changes nothing: the kill of the caller waits for it.
        ("exit 0", Then::ProcessRemains, None),
        ("drop-connection", Then::ProcessRemains, None),
        ("exit 0", Then::VmFails, Some((ErrorKind::Io, &[VM_FAILED]))),
        ("exit 0", Then::VmStops, Some((ErrorKind::Unavailable, &[VM_STOPPED]))),
        (
            "exit 3",
            Then::PowersOff,
            Some((ErrorKind::Unavailable, &["exit code 3", REFUSED, BY_ITSELF])),
        ),
        (
            "exit 3",
            Then::ProcessRemains,
            Some((ErrorKind::Unavailable, &["exit code 3", REFUSED, BY_ITSELF])),
        ),
        (
            "exit 3",
            Then::VmFails,
            Some((ErrorKind::Io, &[VM_FAILED, "exit code 3", REFUSED])),
        ),
    ];
    for (n, (command, then, expected)) in rows.into_iter().enumerate() {
        let row = format!("{command}, {then:?}");
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();

        let (ended, stub) = with_session(home, command, then, |fx, session, command, machine, task| {
            let guest = fx.engine.guests().os(crate::GuestKind::Linux).unwrap();
            shut_down_by_command(&*guest, session, command, machine, HOUR, task)
        });

        match (ended, expected) {
            (Ok(()), None) => {}
            (Err(error), Some((kind, names))) => {
                assert_eq!(error.kind(), kind, "{row}: {error}");
                for name in names {
                    assert!(error.message().contains(name), "{row}: {error}");
                }
                assert!(!error.message().contains(PROCESS_HOLDS), "{row}: {error}");
                assert_eq!(
                    error.serial_log(),
                    Some(home.join("serial.log").as_path()),
                    "{row}: {error}"
                );
            }
            (ended, _) => panic!("{row}: {ended:?}"),
        }
        assert!(!stub.calls().contains(&"kill".to_owned()), "{row}");
    }
}

/// A deadline that has passed, for a wait that starts now.
fn passed() -> Deadline {
    let (deadline, lets_pass) = deadline_on_demand();
    lets_pass.now();
    wait_until_passed(deadline.clone());
    deadline
}

/// The time for the power-off ends the wait for the command's answer too. This answer would be a refusal.
#[skuld::test]
fn a_build_waits_for_the_answer_of_the_shutdown_command_until_the_guest_is_to_be_off(
    #[fixture(unicode_home)] home: &Path,
) {
    let (ended, stub) = with_session(home, "exit 3", Then::StaysUp, |fx, session, command, machine, task| {
        let guest = fx.engine.guests().os(crate::GuestKind::Linux).unwrap();
        let sent = Deadline::start(HOUR).unwrap();
        shut_down_over(&*guest, session, command, machine, sent, passed(), task)
    });

    let error = ended.expect_err("the guest stays up");
    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(
        error.message().contains("the guest did not power off within"),
        "{error}"
    );
    assert_eq!(stub.calls(), ["attach", "await_end"]);
}

/// The time to send the command is the boot bound that the caller names, not the time for the power-off.
#[skuld::test]
fn a_build_that_shuts_a_guest_down_over_its_session_bounds_the_sending_by_the_boot_bound(
    #[fixture(unicode_home)] home: &Path,
) {
    let ((ended, commands), _stub) =
        with_session(home, "exit 0", Then::StaysUp, |fx, session, command, machine, task| {
            let guest = fx.engine.guests().os(crate::GuestKind::Linux).unwrap();
            // The command is wrapped once its time runs, so that has passed by the time the channel is asked for.
            fx.guests.on_wrap(|| drop(passed()));
            let ended = shut_down_by_command(&*guest, session, command, machine, Duration::ZERO, task);
            (ended, fx.server.commands())
        });

    let error = ended.expect_err("the command is not sent");
    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(commands, Vec::<String>::new());
}

/// Nothing is run once the time to send the command is over. If the VM has failed, the error is its failure.
#[skuld::test]
fn a_build_does_not_send_a_shutdown_command_past_its_time(#[fixture(unicode_home)] home: &Path) {
    for (then, kind, why) in [
        (Then::StaysUp, ErrorKind::TimedOut, NOT_ASKED),
        (Then::VmFails, ErrorKind::Io, VM_FAILED),
    ] {
        let home = &home.join(format!("{then:?}"));
        std::fs::create_dir_all(home).unwrap();
        let ((ended, commands), _stub) = with_session(home, "exit 0", then, |fx, session, command, machine, task| {
            let guest = fx.engine.guests().os(crate::GuestKind::Linux).unwrap();
            let ended = Deadline::start(HOUR).unwrap();
            let ended = shut_down_over(&*guest, session, command, machine, passed(), ended, task);
            (ended, fx.server.commands())
        });

        let error = ended.expect_err("the command is not sent");
        assert_eq!(error.kind(), kind, "{then:?}: {error}");
        assert!(error.message().contains(why), "{then:?}: {error}");
        assert_eq!(commands, Vec::<String>::new(), "{then:?}");
    }
}

/// The instance `foo` whose guest is shut down by a command, over an SSH server that never confirms a channel.
pub(super) struct HeldChannel {
    pub(super) fx: EngineFixture,
    pub(super) stub: Arc<StubBackend>,
    pub(super) dir: InstanceDir,
    pub(super) sshd: Arc<TestSshd>,
    pub(super) record: MachineRecord,
}

pub(super) fn held_channel(home: &Path) -> HeldChannel {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    fx.guests.shuts_down_by("exit 0");
    let dir = instance_in(&fx, "foo", home);
    let keys = {
        let op = dir.op_exclusive().unwrap();
        ensure_keys(&dir, &op, &TestHost, &mut |_| {}).unwrap()
    };
    let sshd = Arc::new(TestSshd::start(SshdOptions {
        client_public: keys.client_public.clone(),
        hold_channel_opens: true,
        ..SshdOptions::default()
    }));
    sshd.install(&keys.client_public, keys.host_private.expose_secret());
    let record = running_machine(home, sshd.addr());
    record_machine(&dir, &record);
    HeldChannel {
        fx,
        stub,
        dir,
        sshd,
        record,
    }
}

#[skuld::test]
fn a_stop_that_does_not_wait_gives_up_on_a_server_that_opens_no_channel(#[fixture(unicode_home)] home: &Path) {
    let held = held_channel(home);
    let op = held.dir.op_exclusive().unwrap();
    let mut machine = held.stub.attach(&held.record).unwrap();
    let guest = held.fx.engine.guests().os(held.dir.record().unwrap().guest).unwrap();
    let (deadline, lets_pass) = deadline_on_demand();
    let bounds = StopBounds::NoWait(deadline);

    let asked = std::thread::scope(|scope| {
        scope.spawn(|| {
            held.sshd.wait_for_held_request();
            lets_pass.now();
        });
        request_shutdown(&held.fx.engine, &held.dir, &op, &*guest, &mut *machine, &bounds, false)
    });

    assert!(
        matches!(asked, Err(RequestError::NotSent(WaitError::OutOfTime(_)))),
        "{asked:?}"
    );
    assert!(held.sshd.commands().is_empty(), "{:?}", held.sshd.commands());
}
