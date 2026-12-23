//! `Instance::stop` by phase and flags: where it stalls, what it then reports and does, and until when each wait goes
//! on. The backend's answers are stated ([`StubBackend`]), so nothing here waits.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{RequestError, StopBounds, StopBoundsKind, request_shutdown, shut_down};
use crate::access::{BootBound, Keepalive, VmExit, bound_passed, not_started};
use crate::backend::{AwaitEndOutcome, Backend, NOT_ASKED, process_remains, process_remains_text};
use crate::engine::DEFAULT_BOOT_BOUND;
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, instance_in, record_machine, running_machine, stub_fixture, watch_with,
};
use crate::engine::keys::ensure_keys;
use crate::exit::{ExitStatus, ExitWidth, conclude};
use crate::instance::dir::InstanceDir;
use crate::instance::record::record_tests::{launched, unfinished};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::TestHost;
use crate::test_support::sshd::{SshdOptions, TestSshd};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::{Error, ErrorKind, Instance, StopOptions};

/// No wait in these tests lasts: the stub says at once that its deadline has passed.
const HOUR: Duration = Duration::from_secs(3600);

/// The forms of the timeout flags.
const TIMEOUT: Option<Duration> = Some(HOUR);
const ZERO: Option<Duration> = Some(Duration::ZERO);
const NO_TIMEOUT: Option<Duration> = None;

/// The one phase whose bound passes.
#[derive(Clone, Copy, Debug)]
enum Stall {
    /// The machine no longer runs, and macOS's process for it does.
    Find,
    /// As `Find`, for a machine whose launch did not finish.
    FindUnfinished,
    /// The request cannot be sent.
    Send,
    /// The request was sent, and the guest still runs. An answer that does not come is the same to a stop
    /// ([`crate::backend::Machine::request_shutdown`]).
    PowerOff,
    /// The VM ends, and macOS's process for it does not.
    Process,
}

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

/// The instance `foo` over a stub that stalls as `stall` and `kill` say.
fn stalling(home: &Path, stall: Stall, kill: Kill) -> (EngineFixture, Arc<StubBackend>, Instance) {
    let attach = match stall {
        Stall::Find | Stall::FindUnfinished => Attach::Gone,
        Stall::Send | Stall::PowerOff | Stall::Process => Attach::Running,
    };
    let (fx, stub, _) = stub_fixture(home, attach);
    let dir = instance_in(&fx, "foo", home);
    let mut machine = dead_machine(Vec::new());
    machine.serial_log = home.join("serial.log");
    if let Stall::FindUnfinished = stall {
        record_unfinished(&dir, machine);
    } else {
        record_machine(&dir, &machine);
    }
    stub.gone_as(AwaitEndOutcome::ProcessRemains);
    match stall {
        Stall::Find | Stall::FindUnfinished => {}
        Stall::Send => stub.fail_with(
            "request_shutdown",
            not_started(bound_passed(Error::new(ErrorKind::Unavailable, "no answer in time"))),
        ),
        Stall::PowerOff => stub.end_as(AwaitEndOutcome::StillRunning),
        Stall::Process => stub.end_as(AwaitEndOutcome::ProcessRemains),
    }
    if kill == Kill::ProcessRemains {
        stub.fail_with("kill", process_remains(&home.join("serial.log")));
    }
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    (fx, stub, instance)
}

pub(super) fn record_unfinished(dir: &InstanceDir, machine: crate::backend::MachineRecord) {
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |record| record.machine = Some(unfinished(machine.clone())))
        .unwrap();
}

#[skuld::test]
fn a_stop_that_stalls_reports_and_kills_by_the_phase_and_the_flags(#[fixture(unicode_home)] home: &Path) {
    use Stall::{Find, FindUnfinished, PowerOff, Process, Send};
    let no = Kill::No;
    let clean = Kill::Clean;
    let table = [
        // stall, timeout, kill, exit code, says
        (Find, TIMEOUT, no, 124, Says::ProcessRemains),
        (Find, TIMEOUT, clean, 124, Says::ProcessRemains),
        (Find, ZERO, no, 124, Says::ProcessRemains),
        (Find, ZERO, clean, 124, Says::ProcessRemains),
        (FindUnfinished, TIMEOUT, no, 124, Says::ProcessRemains),
        (FindUnfinished, TIMEOUT, clean, 124, Says::ProcessRemains),
        (FindUnfinished, ZERO, no, 124, Says::ProcessRemains),
        (FindUnfinished, ZERO, clean, 124, Says::ProcessRemains),
        (Send, TIMEOUT, no, 124, Says::SuggestKill),
        (Send, TIMEOUT, clean, 124, Says::Killed),
        (Send, TIMEOUT, Kill::ProcessRemains, 124, Says::KilledAndProcessRemains),
        (Send, ZERO, no, 125, Says::Nothing),
        (Send, ZERO, clean, 124, Says::Killed),
        (Send, ZERO, Kill::ProcessRemains, 124, Says::KilledAndProcessRemains),
        (Send, NO_TIMEOUT, no, 125, Says::Nothing),
        (Send, NO_TIMEOUT, clean, 125, Says::Killed),
        (
            Send,
            NO_TIMEOUT,
            Kill::ProcessRemains,
            125,
            Says::KilledAndProcessRemains,
        ),
        (PowerOff, TIMEOUT, no, 124, Says::SuggestKill),
        (PowerOff, TIMEOUT, clean, 124, Says::Killed),
        (
            PowerOff,
            TIMEOUT,
            Kill::ProcessRemains,
            124,
            Says::KilledAndProcessRemains,
        ),
        (PowerOff, ZERO, no, 0, Says::Nothing),
        (PowerOff, ZERO, clean, 124, Says::Killed),
        (PowerOff, ZERO, Kill::ProcessRemains, 124, Says::KilledAndProcessRemains),
        (Process, TIMEOUT, no, 124, Says::ProcessRemains),
        (Process, TIMEOUT, clean, 124, Says::ProcessRemains),
        (Process, ZERO, no, 0, Says::Nothing),
        (Process, ZERO, clean, 124, Says::ProcessRemains),
    ];
    let mut wrong = Vec::new();
    for (n, (stall, timeout, kill, exit, says)) in table.into_iter().enumerate() {
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();
        let (_fx, stub, instance) = stalling(home, stall, kill);

        let stopped = instance.stop(&StopOptions {
            timeout,
            kill: kill != Kill::No,
        });

        let text = stopped.as_ref().err().map_or(String::new(), |e| e.message().to_owned());
        let seen = (
            conclude(None, &stopped.map(|()| ExitStatus::Code(0)), ExitWidth::LowByte).exit,
            match (
                text.contains("--kill"),
                text.contains("the VM was killed"),
                text.contains(&process_remains_text(&home.join("serial.log")))
                    && text.contains("the next `start` waits for it"),
            ) {
                (false, false, false) => Says::Nothing,
                (true, false, false) => Says::SuggestKill,
                (false, true, false) => Says::Killed,
                (false, false, true) => Says::ProcessRemains,
                (false, true, true) => Says::KilledAndProcessRemains,
                other => panic!("{other:?}: {text}"),
            },
            text.contains(NOT_ASKED),
            stub.calls().contains(&"kill".to_owned()),
            instance.dir().record().unwrap().machine.is_some(),
        );
        let killed = matches!(says, Says::Killed | Says::KilledAndProcessRemains);
        let expected = (exit, says, matches!(stall, Send), killed, says != Says::Killed);
        if seen != expected {
            wrong.push(format!(
                "{stall:?} {timeout:?} {kill:?}:\n  expected {expected:?}\n  seen     {seen:?}\n  {text}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "(exit, says, not asked, killed, still recorded)\n{}",
        wrong.join("\n")
    );
}

/// The machine of a launch that did not finish is killed, and macOS's process for it outlasts the time.
#[skuld::test]
fn stop_of_an_unfinished_launch_whose_kill_leaves_the_process_says_so(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let mut machine = dead_machine(Vec::new());
    machine.serial_log = home.join("serial.log");
    record_unfinished(&dir, machine);
    stub.fail_with("kill", process_remains(&home.join("serial.log")));

    let before = Instant::now();
    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&StopOptions {
            timeout: TIMEOUT,
            kill: false,
        })
        .expect_err("the process remains");
    let during = [before, Instant::now()];

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(
        error
            .message()
            .contains(&process_remains_text(&home.join("serial.log"))),
        "{error}"
    );
    assert_eq!(stub.calls(), ["attach", "kill"]);
    let [(WaitKind::Kill, deadline)] = stub.deadlines()[..] else {
        panic!("{:?}", stub.deadlines());
    };
    assert_bounded("the end of the killed machine", deadline, HOUR, during);
    assert!(dir.record().unwrap().machine.is_some(), "the machine is still recorded");
}

/// The deadlines a stop with `timeout` hands to its waits, over a backend that finds `attach`, and the time before and
/// after the stop.
fn deadlines(
    home: &Path,
    attach: Attach,
    timeout: Option<Duration>,
) -> (Vec<(WaitKind, Option<Instant>)>, [Instant; 2]) {
    let (fx, stub, _) = stub_fixture(home, attach);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    let before = Instant::now();
    instance.stop(&StopOptions { timeout, kill: false }).unwrap();
    (stub.deadlines(), [before, Instant::now()])
}

/// Asserts that `deadline` is `bound` after a moment between `during`.
pub(super) fn assert_bounded(what: &str, deadline: Option<Instant>, bound: Duration, during: [Instant; 2]) {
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

    for (name, timeout, bound) in [("t", TIMEOUT, HOUR), ("zero", ZERO, handshake)] {
        let (found, during) = deadlines(&home(name), Attach::Running, timeout);
        let [(Sent, sent), (Answered, answered), (End, end)] = found[..] else {
            panic!("{name}: {found:?}");
        };
        assert_bounded(name, sent, bound, during);
        assert_eq!(answered, sent, "{name}: one deadline");
        if timeout == ZERO {
            assert_bounded("the look at the end", end, Duration::ZERO, during);
        } else {
            assert_eq!(end, sent, "{name}: one deadline");
        }
        let (gone, during) = deadlines(&home(&format!("{name}-gone")), Attach::Gone, timeout);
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

/// Only connecting over SSH has a bound in a build.
#[skuld::test]
fn a_build_presses_the_power_button_and_waits_without_a_bound(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let mut machine = stub.attach(&dead_machine(Vec::new())).unwrap();
    let guest = fx.engine.guests().os(dir.record().unwrap().guest).unwrap();
    let op = dir.op_exclusive().unwrap();

    shut_down(&fx.engine, &dir, &op, &*guest, &mut *machine).unwrap();

    assert_eq!(
        stub.deadlines(),
        [
            (WaitKind::Sent, None),
            (WaitKind::Answered, None),
            (WaitKind::End, None)
        ]
    );
}

/// The server never confirms the channel. The bound of the answer has passed, so it would end the wait at once: what the
/// wait ends with is the VM's exit, which comes only once the channel is asked for.
#[skuld::test]
fn opening_the_channel_of_the_shutdown_command_is_under_the_bound_of_sending(#[fixture(unicode_home)] home: &Path) {
    use secrecy::ExposeSecret;

    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    fx.guests.shuts_down_by("exit 0");
    let dir = instance_in(&fx, "foo", home);
    let op = dir.op_exclusive().unwrap();
    let keys = ensure_keys(&dir, &op, &TestHost, &mut |_| {}).unwrap();
    let sshd = Arc::new(TestSshd::start(SshdOptions {
        client_public: keys.client_public.clone(),
        hold_channel_opens: true,
        ..SshdOptions::default()
    }));
    sshd.install(&keys.client_public, keys.host_private.expose_secret());
    let record = running_machine(home, sshd.addr());
    let held = sshd.clone();
    watch_with(
        &fx.engine,
        record.process.clone(),
        VmExit::when(move || {
            held.wait_for_held_request();
            Ok(())
        })
        .unwrap(),
    );
    dir.update(&op, &mut |r| r.machine = Some(launched(record.clone())))
        .unwrap();
    let mut machine = stub.attach(&record).unwrap();
    let guest = fx.engine.guests().os(dir.record().unwrap().guest).unwrap();
    let hour = BootBound::start(HOUR).unwrap();
    let bounds = StopBounds {
        find: hour,
        send: hour,
        answer: BootBound::start(Duration::ZERO).unwrap(),
        end: hour,
        kind: StopBoundsKind::NoTimeout,
    };

    let asked = request_shutdown(&fx.engine, &dir, &op, &*guest, &mut *machine, &bounds, false);

    if let Err(RequestError::NotAsked(e) | RequestError::Refused(e) | RequestError::Unanswered(e)) = asked {
        panic!("another bound than the one of sending ended the wait: {e}");
    }
    assert!(sshd.commands().is_empty(), "{:?}", sshd.commands());
}
