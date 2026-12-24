//! The wait for a VM's end, on any host that locks files, and what a machine makes of a helper it cannot reach.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{VzMachine, wait_for_vm_end};
use crate::ErrorKind;
use crate::access::{RequestError, WaitError};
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

/// A machine whose helper has exited, with the serial log and the file `leftover` under `home`.
fn machine_without_helper(home: &Path, progress: Arc<dyn Progress>) -> VzMachine {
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

/// Apple's VM process outlives the helper: a deadline that has passed looks once and waits no further.
#[skuld::test]
fn a_passed_deadline_leaves_a_vm_that_outlives_its_helper(#[fixture(unicode_home)] home: &Path) {
    let vm = running_vm(&home.join("serial.log"));
    let mut machine = machine_without_helper(home, Arc::new(EndsWhenWaitedFor(Mutex::new(vm))));

    let outcome = machine.await_end_by(Instant::now()).unwrap();

    assert!(matches!(outcome, AwaitEndOutcome::ProcessRemains), "{outcome:?}");
    assert!(home.join("leftover").exists(), "the VM had not ended");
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
