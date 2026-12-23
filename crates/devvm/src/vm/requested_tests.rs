//! The mark a `stop` leaves on a machine whose guest it asked to shut down, and what the next `start` and `reboot` do with
//! it.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cosca::identity::ProcessId;

use super::ops_tests::{running_instance, shut_down_by, unreachable_by, within};
use super::stop_tests::{assert_bounded, record_unfinished};
use crate::access::not_started;
use crate::backend::{AwaitEndOutcome, process_remains};
use crate::engine::DEFAULT_BOOT_BOUND;
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_fixture, instance_in, memory, record_machine, stub_fixture,
};
use crate::exit::{ExitStatus, ExitWidth, conclude};
use crate::instance::dir::InstanceDir;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::{Error, ErrorKind, Guest, Instance};

fn is_marked(dir: &InstanceDir) -> bool {
    dir.record()
        .unwrap()
        .machine
        .expect("the machine is recorded")
        .shutdown_requested
}

fn mark(dir: &InstanceDir, requested: bool) {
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

/// A stop that is killed at any moment from here on leaves the mark.
#[skuld::test]
fn a_stop_marks_the_machine_before_the_power_button_is_pressed(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, _, instance) = found_running(home, false);
    stub.never_end();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (calls, record) = (seen.clone(), instance.dir().path().join("record.json"));
    stub.on_stop(move || {
        let text = std::fs::read_to_string(&record).unwrap();
        calls
            .lock()
            .unwrap()
            .push(text.contains("\"shutdown_requested\": true"));
    });

    instance.stop(&within(0, false)).unwrap();

    assert_eq!(stub.calls(), ["attach", "request_shutdown", "await_end"]);
    assert_eq!(*seen.lock().unwrap(), [true, true]);
}

#[skuld::test]
fn a_stop_marks_the_machine_before_the_shutdown_command_runs(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "hold");
    stub.never_end();

    std::thread::scope(|scope| {
        let stop = scope.spawn(|| instance.stop(&within(5000, false)));
        fx.server.wait_for_commands(1);
        let marked = is_marked(instance.dir());
        stop.join().unwrap().expect_err("the command hangs");
        assert!(marked, "the command ran and the machine was not marked");
    });
}

/// How the request of a stop goes.
#[derive(Clone, Copy, Debug)]
enum Request {
    /// Taken, and the guest stays up.
    Taken,
    /// The power button cannot be pressed.
    NotSent,
    Refused,
    /// The shutdown command is this script.
    Command(&'static str),
    Unreachable,
}

#[skuld::test]
fn a_stop_leaves_the_mark_when_the_guest_was_asked_and_the_one_it_found_when_not(#[fixture(unicode_home)] home: &Path) {
    use Request::{Command, NotSent, Refused, Taken, Unreachable};
    // How the request goes, and whether it marks the machine.
    let table = [
        (Taken, true),
        (NotSent, false),
        (Refused, false),
        (Command("exit 0"), true),
        (Command("drop-connection"), true),
        // Whether the guest goes down is unknown.
        (Command("close-no-status"), true),
        (Command("exit 3"), false),
        (Unreachable, false),
    ];
    for (n, (request, marks)) in table.into_iter().enumerate() {
        for found in [false, true] {
            let home = &home.join(format!("{n}-{found}"));
            std::fs::create_dir_all(home).unwrap();
            let (_fx, stub, instance) = match request {
                Taken | NotSent | Refused => {
                    let (fx, stub, _, instance) = found_running(home, false);
                    (fx, stub, instance)
                }
                Command(script) => shut_down_by(home, script),
                Unreachable => unreachable_by(home, ProcessId::current().to_record().unwrap()),
            };
            stub.never_end();
            let error = Error::new(ErrorKind::Unavailable, "the VM is paused");
            match request {
                NotSent => stub.fail_with("request_shutdown", not_started(error)),
                Refused => stub.fail_with("request_shutdown", error),
                Taken | Command(_) | Unreachable => {}
            }
            mark(instance.dir(), found);

            let _ = instance.stop(&within(0, false));

            assert_eq!(is_marked(instance.dir()), found || marks, "{request:?}, found {found}");
        }
    }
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
    stub.fail_with("kill", process_remains(&home.join("serial.log")));

    let error = instance.start().expect_err("the stub launches nothing");

    assert!(error.message().contains("the stub backend launches nothing"), "{error}");
    assert_eq!(stub.calls(), ["attach", "kill", "await_gone"]);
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
