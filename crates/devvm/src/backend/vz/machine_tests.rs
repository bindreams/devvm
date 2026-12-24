//! The wait for a VM's end, on any host that locks files, and what a machine makes of a helper it cannot reach.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use devvm_vz_helper::protocol as helper;

use super::{VzMachine, helper_log, wait_for_vm_end};
use crate::ErrorKind;
use crate::access::{RequestError, WaitError};
use crate::backend::vz::ending::ending_file;
use crate::backend::{AwaitEndOutcome, AwaitGoneOutcome, Backend, KillOutcome, Machine, MachineRecord, RequestBounds};
use crate::contain::VmProcess;
use crate::contain::contain_tests::Sleeper;
use crate::host;
use crate::progress::{Event, Progress};
use crate::store::lock::{FileLock, Mode};
use crate::test_support::claimed::claimed;
use crate::test_support::fixtures::{ChannelProgress, MemoryProgress, non_unicode_name, unicode_home};
use crate::test_support::manual_exit::ManualExit;
use crate::test_support::qemu::Sock;
use crate::test_support::vz::backend_over;

#[skuld::test]
fn the_end_of_a_vm_whose_serial_log_is_not_there_is_not_waited_for(#[fixture(unicode_home)] home: &Path) {
    let serial_log = home.join("serial.log");
    let (progress, messages) = ChannelProgress::new();

    wait_for_vm_end(host::current(), &*progress, &serial_log).unwrap();

    assert_eq!(messages.try_recv().ok(), None);
    assert!(!serial_log.exists(), "the wait made the serial log");
}

#[skuld::test]
fn the_end_of_a_vm_that_holds_its_serial_log_is_waited_for_saying_so(#[fixture(unicode_home)] home: &Path) {
    let serial_log = home.join("serial.log");
    let mut vm = FileLock::open(&serial_log).unwrap();
    assert!(vm.try_lock(Mode::Exclusive).unwrap());
    let (progress, messages) = ChannelProgress::new();

    std::thread::scope(|scope| {
        let waited = serial_log.clone();
        // The progress goes with the wait, so a wait that ends without a word ends the receive too.
        let wait = scope.spawn(move || wait_for_vm_end(host::current(), &*progress, &waited));
        assert_eq!(
            messages.recv().ok(),
            Some(format!(
                "waiting for the VM that writes {} to end",
                serial_log.display()
            ))
        );
        vm.unlock().unwrap();
        wait.join().unwrap().unwrap();
    });
}

/// A machine controlled through `sock`, whose claim file is gone, so no connect reaches the helper. The recorded process
/// is gone too, while its watch, `live`, says it runs.
fn unreachable_machine(home: &Path, sock: &Sock, live: &ManualExit) -> VzMachine {
    std::fs::remove_file(&sock.claim.path).unwrap();
    let sleeper = Sleeper::spawn();
    let record = MachineRecord {
        process: sleeper.record(),
        control: sock.endpoint.path().display().to_string(),
        ssh: Vec::new(),
        serial_log: home.join("serial.log"),
        leftovers: Vec::new(),
        claim: Some(sock.claim.clone()),
        no_reboot: false,
    };
    let vm = VmProcess::attach(&record.process).unwrap().expect("the sleeper runs");
    sleeper.finish();
    VzMachine::attached(
        vm,
        live.watch(),
        record,
        sock.claim.clone(),
        host::current(),
        Arc::new(MemoryProgress::default()),
    )
    .unwrap()
}

/// A connect can fail while the helper runs: the error is the connect's own, and the attach does not wait for the
/// helper to exit. The recorded process is gone while the watch says it runs, so an attach that did wait would return at
/// once, saying the helper exited.
#[skuld::test]
fn an_attach_that_cannot_reach_a_live_helper_fails_without_waiting_for_its_exit(#[fixture(unicode_home)] home: &Path) {
    let sock = Sock::new();
    let _listener = sock.listen();
    let live = ManualExit::new();
    let mut machine = unreachable_machine(home, &sock, &live);

    let error = machine
        .attach_usb(&home.join("disk.img"))
        .expect_err("the helper's claim is gone");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("claim file"), "{error}");
    assert!(!error.to_string().contains("exited"), "{error}");
}

/// An attach that asked the helper first would fail as `ConnectionLost`: the helper cannot be reached.
#[skuld::test]
fn an_attach_of_a_path_that_is_not_unicode_is_refused_before_the_helper_is_asked(#[fixture(unicode_home)] home: &Path) {
    let sock = Sock::new();
    let _listener = sock.listen();
    let live = ManualExit::new();
    let mut machine = unreachable_machine(home, &sock, &live);

    let error = machine
        .attach_usb(&home.join(non_unicode_name()))
        .expect_err("the protocol carries text");

    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
    assert!(error.message().contains("UTF-8"), "{error}");
}

/// The lock a VM that runs holds on its serial log.
fn running_vm(serial_log: &Path) -> FileLock {
    let mut vm = FileLock::open(serial_log).unwrap();
    assert!(vm.try_lock(Mode::Exclusive).unwrap());
    vm
}

/// Ends the VM as soon as a wait says that it waits for it, so that a wait that goes on finds it ended.
struct EndsWhenWaitedFor(Mutex<FileLock>);

impl Progress for EndsWhenWaitedFor {
    fn event(&self, event: &Event) {
        if let Event::Note { .. } = event {
            self.0.lock().unwrap().unlock().unwrap();
        }
    }
}

/// A machine whose helper has exited after its guest shut down, with the serial log and the file `leftover` under `home`.
fn machine_without_helper(home: &Path, progress: Arc<dyn Progress>) -> VzMachine {
    machine_ended_with(home, progress, Some(helper::Event::Stopped))
}

/// [`machine_without_helper`], whose helper left `last` as its last event, if any.
fn machine_ended_with(home: &Path, progress: Arc<dyn Progress>, last: Option<helper::Event>) -> VzMachine {
    if let Some(last) = last {
        std::fs::write(ending_file(&home.join("serial.log")), last.to_line()).unwrap();
    }
    let leftover = home.join("leftover");
    std::fs::write(&leftover, b"x").unwrap();
    let (leftovers, claim) = claimed(vec![leftover]);
    let helper = Sleeper::spawn();
    let identity = helper.record();
    let vm = VmProcess::attach(&identity).unwrap().expect("the helper runs");
    let process = host::current().watch_process(vm.id()).unwrap();
    let record = MachineRecord {
        process: identity,
        control: String::new(),
        ssh: Vec::new(),
        serial_log: home.join("serial.log"),
        leftovers,
        claim: claim.clone(),
        no_reboot: false,
    };
    helper.finish();
    VzMachine::attached(vm, process, record, claim.unwrap(), host::current(), progress).unwrap()
}

/// What the helper says of a VM that failed.
const VM_FAILURE: &str = "The virtual machine stopped unexpectedly.";

fn failed_vm() -> helper::Event {
    helper::Event::Error {
        message: VM_FAILURE.to_owned(),
        errors: Vec::new(),
    }
}

/// Every wait for the end of `machine`, and what it says of a VM that failed.
fn failures_of_each_wait(machine: &mut VzMachine) -> [crate::Error; 3] {
    let by = |machine: &mut VzMachine, deadline| match machine.await_end_by(deadline).unwrap() {
        AwaitEndOutcome::Failed(error) => error,
        other => panic!("{other:?}"),
    };
    [
        machine.await_end().expect_err("the VM failed"),
        by(machine, Instant::now()),
        by(machine, Instant::now() + Duration::from_secs(3600)),
    ]
}

/// A `stop` finds its machine by the record, and the OS does not tell it the helper's exit status.
#[skuld::test]
fn a_machine_found_by_its_record_whose_vm_failed_says_how(#[fixture(unicode_home)] home: &Path) {
    let (progress, _messages) = ChannelProgress::new();
    let mut machine = machine_ended_with(home, progress, Some(failed_vm()));
    std::fs::write(helper_log(home), "the output of an earlier launch").unwrap();

    for error in failures_of_each_wait(&mut machine) {
        assert_eq!(error.kind(), ErrorKind::Io, "{error}");
        assert!(error.message().contains(VM_FAILURE), "{error}");
        assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
        assert!(!error.to_string().contains("earlier launch"), "{error}");
    }
    assert!(home.join("leftover").exists(), "the leftovers are the kill's");
    assert_eq!(machine.kill(None).unwrap(), KillOutcome::Ended);
    assert!(!home.join("leftover").exists(), "the leftover was not removed");
}

/// The helper was killed, or crashed, while the guest shut down: what the guest still had to write may be lost.
#[skuld::test]
fn a_machine_whose_helper_left_no_ending_failed_and_the_error_names_its_log(#[fixture(unicode_home)] home: &Path) {
    let (progress, _messages) = ChannelProgress::new();
    let mut machine = machine_ended_with(home, progress, None);
    std::fs::write(helper_log(home), "the output of an earlier launch").unwrap();

    for error in failures_of_each_wait(&mut machine) {
        assert_eq!(error.kind(), ErrorKind::Io, "{error}");
        assert!(
            error
                .message()
                .starts_with("the VZ helper ended without saying how; its output is in "),
            "{error}"
        );
        assert!(
            error.message().contains(&helper_log(home).display().to_string()),
            "{error}"
        );
        assert!(!error.to_string().contains("earlier launch"), "{error}");
    }
}

#[skuld::test]
fn the_failure_of_a_vm_that_is_gone_is_the_one_its_helper_left_and_is_told_once(#[fixture(unicode_home)] home: &Path) {
    for (name, last, failed) in [
        ("failed", Some(failed_vm()), true),
        ("stopped", Some(helper::Event::Stopped), false),
        ("nothing", None, false),
    ] {
        let home = &home.join(name);
        std::fs::create_dir(home).unwrap();
        let (progress, _messages) = ChannelProgress::new();
        let record = machine_ended_with(home, progress.clone(), last).record();
        let backend = backend_over(&home.join("helper"), home, progress);

        let failure = backend.take_failure(&record);

        assert_eq!(failure.is_some(), failed, "{name}: {failure:?}");
        if let Some(error) = failure {
            assert!(error.message().contains(VM_FAILURE), "{name}: {error}");
        }
        let again = backend.take_failure(&record);
        assert!(again.is_none(), "{name}: {again:?}");
    }
}

/// Apple's VM process outlives the helper: a deadline that has passed looks once and waits no further.
#[skuld::test]
fn a_passed_deadline_leaves_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let outcome = machine.await_end_by(Instant::now()).unwrap();

    assert!(matches!(outcome, AwaitEndOutcome::ProcessRemains), "{outcome:?}");
    assert!(home.join("leftover").exists(), "the VM had not ended");
}

/// As after an install, which nothing else would end.
#[skuld::test]
fn a_bounded_await_leaves_a_vm_that_outlives_its_helper_and_says_so(#[fixture(unicode_home)] home: &Path) {
    let serial_log = home.join("serial.log");
    let vm = running_vm(&serial_log);
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let error = machine
        .helper
        .await_end_within(Duration::ZERO)
        .expect_err("the VM's process remains");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    let said = format!("macOS's process for it still holds {}", serial_log.display());
    assert!(error.message().contains(&said), "{error}");
    assert!(home.join("leftover").exists(), "the VM had not ended");
}

#[skuld::test]
fn a_bounded_await_with_time_left_ends_with_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    machine.helper.await_end_within(Duration::from_secs(3600)).unwrap();

    assert!(!home.join("leftover").exists(), "the leftover was not removed");
}

#[skuld::test]
fn an_await_with_time_left_ends_with_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let outcome = machine
        .await_end_by(Instant::now() + Duration::from_secs(3600))
        .unwrap();

    assert!(matches!(outcome, AwaitEndOutcome::Ended), "{outcome:?}");
    assert!(!home.join("leftover").exists(), "the leftover was not removed");
}

#[skuld::test]
fn a_deadline_that_passes_during_the_wait_for_the_vm_ends_it(#[fixture(unicode_home)] home: &Path) {
    let _vm = running_vm(&home.join("serial.log"));
    let (progress, _messages) = ChannelProgress::new();
    let mut machine = machine_without_helper(home, progress);

    let outcome = machine
        .await_end_by(Instant::now() + Duration::from_millis(100))
        .unwrap();

    assert!(matches!(outcome, AwaitEndOutcome::ProcessRemains), "{outcome:?}");
    assert!(home.join("leftover").exists(), "the VM had not ended");
}

#[skuld::test]
fn a_kill_by_a_passed_deadline_leaves_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let outcome = machine.kill(Some(Instant::now())).unwrap();

    assert_eq!(outcome, KillOutcome::ProcessRemains);
    assert!(home.join("leftover").exists(), "the VM had not ended");
}

#[skuld::test]
fn a_kill_waits_for_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let outcome = machine.kill(None).unwrap();

    assert_eq!(outcome, KillOutcome::Ended);
    assert!(!home.join("leftover").exists(), "the leftover was not removed");
}

/// As a stop finds it when the one before gave up on the VM's process.
#[skuld::test]
fn a_machine_that_no_longer_runs_is_waited_for_until_the_deadline(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let progress = Arc::new(EndsWhenWaitedFor(Mutex::new(vm)));
    let record = machine_without_helper(home, progress.clone()).record();
    let backend = backend_over(&home.join("helper"), home, progress);

    let looked = backend.await_gone_by(&record, Instant::now()).unwrap();
    backend.await_gone(&record).unwrap();
    let after = backend.await_gone_by(&record, Instant::now()).unwrap();

    assert_eq!(looked, AwaitGoneOutcome::ProcessRemains);
    assert_eq!(after, AwaitGoneOutcome::Gone, "the wait without a limit saw the end");
}

#[skuld::test]
fn the_power_button_that_a_macos_vm_lacks_was_not_pressed(#[fixture(unicode_home)] home: &Path) {
    let (progress, _messages) = ChannelProgress::new();
    let mut machine = machine_without_helper(home, progress);

    let error = machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap_err();

    let RequestError::NotSent(WaitError::Failed(error)) = error else {
        panic!("{error:?}");
    };
    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
}
