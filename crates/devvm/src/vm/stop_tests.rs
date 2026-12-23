//! `Instance::stop` by phase and flags: where it stalls, what it then reports and does, and until when each wait goes
//! on. The backend's answers are stated ([`StubBackend`]), so nothing here waits.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;

use super::ops_tests::{shut_down_by, shut_down_by_telling, stop_within};
use super::{StopBounds, StopOutcome, request_shutdown, send_request, shut_down};
use crate::access::session::session_tests::{deadline_on_demand, wait_until_passed};
use crate::access::{Keepalive, RequestError, VmExit, WaitError};
use crate::backend::table::table_tests::as_qemu;
use crate::backend::{AwaitEndOutcome, AwaitGoneOutcome, Backend, KillOutcome, MachineRecord, NOT_ASKED};
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_with_bound, instance_in, memory, record_machine, running_machine, stub_fixture,
    watch_with,
};
use crate::engine::keys::ensure_keys;
use crate::engine::{DEFAULT_BOOT_BOUND, NoHooks};
use crate::exit::{ExitStatus, ExitWidth, conclude};
use crate::instance::dir::InstanceDir;
use crate::instance::record::record_tests::unfinished;
use crate::test_support::fixtures::{ChannelProgress, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::sshd::{SshdOptions, TestSshd};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::vm::vm_tests::queued;
use crate::{Error, ErrorKind, Instance, StopOptions, StopWait};

/// What an error that names the serial log says of macOS's process for a VM that has ended.
const PROCESS_HOLDS: &str = "the VM has ended, but macOS's process for it still holds its serial log;";

/// No wait in these tests lasts: the stub says at once that its deadline has passed.
const HOUR: Duration = Duration::from_secs(3600);

/// How long a stop waits, by the timeout flag that says so.
const TIMEOUT: StopWait = StopWait::Within(HOUR);
const ZERO: StopWait = StopWait::NoWait;
const NO_TIMEOUT: StopWait = StopWait::Unbounded;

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
    stub.gone_as(AwaitGoneOutcome::ProcessRemains);
    match stall {
        Stall::Find | Stall::FindUnfinished => {}
        Stall::Send => stub.fail_request(RequestError::NotSent(WaitError::OutOfTime(Error::new(
            ErrorKind::Unavailable,
            "no answer in time",
        )))),
        Stall::PowerOff => stub.end_as(AwaitEndOutcome::StillRunning),
        Stall::Process => stub.end_as(AwaitEndOutcome::ProcessRemains),
    }
    if kill == Kill::ProcessRemains {
        stub.kill_as(KillOutcome::ProcessRemains);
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
    for (n, (stall, wait, kill, exit, says)) in table.into_iter().enumerate() {
        let home = &home.join(n.to_string());
        std::fs::create_dir_all(home).unwrap();
        let (_fx, stub, instance) = stalling(home, stall, kill);

        let stopped = instance.stop(&StopOptions {
            wait,
            kill: kill != Kill::No,
        });

        let text = stopped.as_ref().err().map_or(String::new(), |e| e.message().to_owned());
        let log = home.join("serial.log").display().to_string();
        let seen = (
            conclude(None, &stopped.map(|()| ExitStatus::Code(0)), ExitWidth::LowByte).exit,
            match (
                text.contains("--kill"),
                text.contains("the VM was killed"),
                text.contains(PROCESS_HOLDS)
                    && text.matches(&log).count() == 1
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
                "{stall:?} {wait:?} {kill:?}:\n  expected {expected:?}\n  seen     {seen:?}\n  {text}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "(exit, says, not asked, killed, still recorded)\n{}",
        wrong.join("\n")
    );
}

/// How the answer to a request that was sent is lost.
#[derive(Clone, Copy, Debug)]
enum Lost {
    /// The SSH server closes the shutdown command's channel without a status.
    NoStatus,
    /// The control socket fails after `system_powerdown` was written.
    ControlSocket,
}

/// What the guest does once its answer was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    PowersOff,
    StaysUp,
    /// QEMU stops the VM, so the wait for the power-off fails.
    VmStops,
}

/// How a stop ended, by the kind of its error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stopped {
    Ended,
    Fails(ErrorKind),
    Killed(ErrorKind),
}

/// A guest whose answer was lost may be shutting down: it gets the time of any guest that was asked, and stays marked.
/// A wait without a bound may not end, so a warning names the lost answer before it.
#[skuld::test]
fn a_guest_whose_answer_was_lost_is_given_its_time_to_power_off(#[fixture(unicode_home)] home: &Path) {
    let mut wrong = Vec::new();
    let vm_stopped = "the VM stopped (io-error) while it was shutting down";
    for n in 0..12 {
        let then = [Then::PowersOff, Then::StaysUp, Then::VmStops][n / 4];
        let kill = n & 1 != 0;
        let (lost, cause, why) = if n & 2 == 0 {
            (Lost::NoStatus, ErrorKind::NoExitStatus, "closed without an exit status")
        } else {
            (Lost::ControlSocket, ErrorKind::Io, "the control socket failed")
        };
        for wait in [TIMEOUT, NO_TIMEOUT, ZERO] {
            let row = format!("{lost:?} {wait:?}, {then:?}, kill {kill}");
            let home = &home.join(format!(
                "{n}-{}",
                ["t", "none", "zero"][match wait {
                    StopWait::Within(_) => 0,
                    StopWait::Unbounded => 1,
                    StopWait::NoWait => 2,
                }]
            ));
            std::fs::create_dir_all(home).unwrap();
            let progress = memory();
            let (fx, stub, instance) = shut_down_by_telling(home, "close-no-status", progress.clone());
            // The warnings given by the time of each call that the machine records.
            let warned_by: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
            stub.on_stop({
                let (progress, warned_by) = (progress.clone(), warned_by.clone());
                move || warned_by.lock().unwrap().push(progress.warnings())
            });
            if let Lost::ControlSocket = lost {
                fx.guests.shuts_down_by_power_button();
                stub.fail_request(RequestError::unanswered(Error::new(cause, why)));
            }
            match then {
                Then::PowersOff => {}
                Then::StaysUp => stub.never_end(),
                Then::VmStops => stub.fail_with("await_end", Error::new(ErrorKind::Unavailable, vm_stopped)),
            }
            let (deadline, _still) = deadline_on_demand();
            let at = deadline.at();
            let bounds = match wait {
                StopWait::Within(_) => StopBounds::Within(deadline),
                StopWait::NoWait => StopBounds::NoWait(deadline),
                StopWait::Unbounded => StopBounds::Unbounded {
                    connect: deadline,
                    send: None,
                },
            };

            let before = Instant::now();
            let result = stop_within(&fx, &stub, &instance, &bounds, kill);
            let after = Instant::now();

            let (stopped, text) = match result {
                Ok(StopOutcome::Ended) => (Stopped::Ended, String::new()),
                Ok(StopOutcome::Killed(e)) => (Stopped::Killed(e.kind()), e.to_string()),
                Ok(StopOutcome::Requested) => panic!("{row}: the lost answer is not reported"),
                Err(e) => (Stopped::Fails(e.kind()), e.to_string()),
            };
            let expected = match (then, wait, kill) {
                (Then::VmStops, _, false) => Stopped::Fails(ErrorKind::Unavailable),
                (Then::VmStops, StopWait::NoWait, true) => Stopped::Killed(ErrorKind::TimedOut),
                (Then::VmStops, _, true) => Stopped::Killed(ErrorKind::Unavailable),
                // A wait without a bound ends when the guest powers off, and the stub's guest then does.
                (Then::PowersOff, _, _) | (Then::StaysUp, StopWait::Unbounded, _) => Stopped::Ended,
                (Then::StaysUp, _, true) => Stopped::Killed(ErrorKind::TimedOut),
                (Then::StaysUp, StopWait::Within(_), false) => Stopped::Fails(ErrorKind::TimedOut),
                (Then::StaysUp, StopWait::NoWait, false) => Stopped::Fails(cause),
            };
            let mut ends = stub.deadlines();
            ends.retain(|(wait, _)| *wait == WaitKind::End);
            let given_its_time = match (wait, &ends[..]) {
                (StopWait::Within(_), [(_, Some(end))]) => *end == at,
                (StopWait::Unbounded, [(_, None)]) => true,
                (StopWait::NoWait, [(_, Some(look))]) => (before..=after).contains(look),
                _ => false,
            };
            let explained = expected == Stopped::Ended
                || (text.contains(why)
                    && !text.contains(NOT_ASKED)
                    && text.contains(vm_stopped) == (then == Then::VmStops)
                    && text.contains("did not power off within 1h") == (then == Then::StaysUp && wait == TIMEOUT));
            let killed = stub.calls().contains(&"kill".to_owned());
            let marked = instance.dir().record().unwrap().machine.unwrap().shutdown_requested;
            let losses = |warnings: &[String]| {
                let lost = "the answer to the request to shut down was lost";
                warnings.iter().filter(|w| w.contains(lost) && w.contains(why)).count()
            };
            let calls = stub.calls();
            let wait_call = calls
                .iter()
                .filter(|call| *call != "attach")
                .position(|call| call == "await_end");
            let warned_before = wait_call.map(|n| losses(&warned_by.lock().unwrap()[n]));
            let warned = (warned_before, losses(&progress.warnings()));
            let warnings = usize::from(wait == NO_TIMEOUT);
            println!("{row}: {stopped:?} {text}");
            if stopped != expected
                || warned != (Some(warnings), warnings)
                || !given_its_time
                || !explained
                || !marked
                || killed != matches!(expected, Stopped::Killed(_))
            {
                wrong.push(format!(
                    "{row}: expected {expected:?}, seen {stopped:?}, given its time {given_its_time}, marked {marked}, \
                     killed {killed}, warned (before the wait, in all) {warned:?}\n  {text}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{} rows are wrong\n{}", wrong.len(), wrong.join("\n"));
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
    let dir = instance.dir();
    let op = dir.op_exclusive().unwrap();
    let record = dir.record().unwrap();
    let guest = fx.engine.guests().os(record.guest).unwrap();
    let mut machine = stub.attach(&record.machine.unwrap().machine).unwrap();

    shut_down(&fx.engine, dir, &op, &*guest, &mut *machine).unwrap();

    assert_eq!(fx.server.connections(), 2);
    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(stub.deadlines(), [(WaitKind::End, None)]);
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

/// The deadline of connecting ends no part of a build's request. The server never confirms the channel, so what the wait
/// ends with is the VM's exit, which comes only once the channel is asked for.
#[skuld::test]
fn the_deadline_of_connecting_does_not_end_the_request_of_a_build(#[fixture(unicode_home)] home: &Path) {
    let held = held_channel(home);
    let sshd = held.sshd.clone();
    watch_with(
        &held.fx.engine,
        held.record.process.clone(),
        VmExit::when(move || {
            sshd.wait_for_held_request();
            Ok(())
        })
        .unwrap(),
    );
    let op = held.dir.op_exclusive().unwrap();
    let mut machine = held.stub.attach(&held.record).unwrap();
    let guest = held.fx.engine.guests().os(held.dir.record().unwrap().guest).unwrap();
    let (connect, lets_pass) = deadline_on_demand();
    // The session is up by the time the command is wrapped, and its channel is not asked for yet.
    let passing = connect.clone();
    held.fx.guests.on_wrap(move || {
        lets_pass.now();
        wait_until_passed(passing.clone());
    });
    let bounds = StopBounds::Unbounded { connect, send: None };

    let asked = send_request(&held.fx.engine, &held.dir, &op, &*guest, &mut *machine, &bounds, None);

    asked.expect("a VM that has exited needs no asking");
    assert!(held.sshd.commands().is_empty(), "{:?}", held.sshd.commands());
}
