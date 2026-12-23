//! The wait for a VM's end, on any host that locks files, and what a machine makes of a helper it cannot reach.

use std::path::Path;
use std::sync::Arc;

use super::{VzMachine, wait_for_vm_end};
use crate::ErrorKind;
use crate::backend::MachineRecord;
use crate::contain::VmProcess;
use crate::contain::contain_tests::Sleeper;
use crate::host;
use crate::store::lock::{FileLock, Mode};
use crate::test_support::fixtures::{ChannelProgress, MemoryProgress, unicode_home};
use crate::test_support::manual_exit::ManualExit;
use crate::test_support::qemu::Sock;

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

/// A connect can fail while the helper runs (here its claim file is gone): the error is the connect's own, and the
/// attach does not wait for the helper to exit. The recorded process is gone, so an attach that does wait returns, with
/// an error that says the helper exited, which the watch denies.
#[skuld::test]
fn an_attach_that_cannot_reach_a_live_helper_fails_without_waiting_for_its_exit(#[fixture(unicode_home)] home: &Path) {
    let sock = Sock::new();
    let _listener = sock.listen();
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
    let live = ManualExit::new();
    let mut machine = VzMachine::attached(
        vm,
        live.watch(),
        record,
        sock.claim.clone(),
        host::current(),
        Arc::new(MemoryProgress::default()),
    )
    .unwrap();

    let error = machine
        .attach_usb(&home.join("disk.img"))
        .expect_err("the helper's claim is gone");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("claim file"), "{error}");
    assert!(!error.to_string().contains("exited"), "{error}");
}
