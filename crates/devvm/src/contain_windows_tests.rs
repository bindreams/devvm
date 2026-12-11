//! What only Windows does with a VM process: its kill-on-close job and its lack of a console.

use std::path::Path;

use super::contain_frozen_tests::owner;
use crate::contain::{Lifetime, VmProcess};
use crate::test_support::fake_vm::{STARTED, await_port, connect_when_up, first_record, frozen};
use crate::test_support::fixtures::unicode_home;

#[skuld::test]
fn a_dies_with_owner_vm_stays_in_its_kill_on_close_job_when_release_is_refused(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    let port = await_port(&vm, home);

    vm.release().expect_err("a DiesWithOwner VM cannot outlive its owner");

    assert!(connect_when_up(&vm, port).contains("kill-on-close=true"));
    vm.kill().unwrap();
}

#[skuld::test]
fn a_contained_vm_dies_when_its_owner_is_killed(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("contain-owner", home);
    let record = first_record(&mut owner);
    let vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the VM runs while its owner lives");

    owner.kill().unwrap();
    owner.wait().unwrap();
    // Blocks until the job's close has killed the VM; a regression hangs here.
    vm.wait().unwrap();
    assert!(!vm.is_alive().unwrap());
}

/// The job of a frozen VM kills it when its owner dies, before it has run.
#[skuld::test]
fn a_frozen_vm_dies_with_its_killed_owner_and_never_ran(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("frozen-owner", home);
    let record = first_record(&mut owner);

    owner.kill().unwrap();
    owner.wait().unwrap();

    if let Some(vm) = VmProcess::attach(&record).unwrap() {
        // Blocks until the job's close has killed the VM; a regression hangs here.
        vm.wait().unwrap();
    }
    assert!(!home.join(STARTED).exists(), "the VM never ran");
}

#[skuld::test]
fn an_unreleased_vm_reports_kill_on_close_and_a_released_one_does_not(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::OutlivesOwner);
    vm.resume().unwrap();
    let port = await_port(&vm, home);
    assert!(connect_when_up(&vm, port).contains("kill-on-close=true"));

    vm.release().unwrap();
    assert!(connect_when_up(&vm, port).contains("kill-on-close=false"));
    vm.kill().unwrap();
}

#[skuld::test]
fn an_outlives_owner_vm_has_no_console(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::OutlivesOwner);
    vm.resume().unwrap();
    assert!(connect_when_up(&vm, await_port(&vm, home)).ends_with("console=0"));
    vm.kill().unwrap();
}

#[skuld::test]
fn a_dies_with_owner_vm_has_no_console_either(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    assert!(connect_when_up(&vm, await_port(&vm, home)).ends_with("console=0"));
    vm.kill().unwrap();
}
