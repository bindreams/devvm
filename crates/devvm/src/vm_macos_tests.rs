//! A `devvm start` killed inside the launch on macOS. Nothing kills its VM then: it stays as the kill left it, frozen or
//! running. Unrecorded, nothing of devvm's can end it; recorded, the next devvm command ends it by its record.

use std::path::Path;

use super::vm_frozen_tests::{
    a_later_command_ends_a_launch_killed_at, assert_answers_as, killed_at, memory_fixture, recorded, running,
};
use crate::Instance;
use crate::contain::VmProcess;
use crate::contain::contain_macos_tests::is_stopped;
use crate::engine::LaunchStep;
use crate::engine::engine_tests::instance_in;
use crate::test_support::fake_vm::STARTED;
use crate::test_support::fixtures::unicode_home;

#[skuld::test]
fn a_cli_killed_after_the_spawn_leaves_an_unrecorded_vm_that_never_runs(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let (_cli, machine) = killed_at(&fx, home, LaunchStep::Spawned);

    assert!(is_stopped(machine.process.pid), "the VM is still frozen");
    assert!(!dir.path().join(STARTED).exists(), "the VM never ran");
    assert!(dir.record().unwrap().machine.is_none(), "nothing was recorded");

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().expect("a later start launches again");
    assert_eq!(fx.fake.launches(), 1);
    assert_answers_as(&recorded(&instance).unwrap());
    instance.remove().unwrap();
    // Nothing records the frozen VM, so nothing of devvm's can end it.
    VmProcess::attach(&machine.process).unwrap().unwrap().kill().unwrap();
}

#[skuld::test]
fn a_cli_killed_after_the_record_leaves_a_vm_that_never_runs_and_a_later_command_ends_it(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let (_cli, machine) = killed_at(&fx, home, LaunchStep::Recorded);

    assert!(is_stopped(machine.process.pid), "the VM is still frozen");
    assert!(!dir.path().join(STARTED).exists(), "the VM never ran");
    a_later_command_ends_a_launch_killed_at(&fx, &dir, &machine, LaunchStep::Recorded);
}

/// A CLI killed at `step`, after the resume and before the hand-over: its VM runs on until a later command ends it.
fn a_cli_killed_while_its_vm_runs_at(step: LaunchStep, home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let (_cli, machine) = killed_at(&fx, home, step);

    assert!(running(&machine) && !is_stopped(machine.process.pid), "the VM runs on");
    assert_answers_as(&machine);
    a_later_command_ends_a_launch_killed_at(&fx, &dir, &machine, step);
}

#[skuld::test]
fn a_cli_killed_after_the_resume_leaves_its_vm_running_until_a_later_command_ends_it(
    #[fixture(unicode_home)] home: &Path,
) {
    a_cli_killed_while_its_vm_runs_at(LaunchStep::Resumed, home);
}

#[skuld::test]
fn a_cli_killed_after_the_guest_answers_leaves_its_vm_running_until_a_later_command_ends_it(
    #[fixture(unicode_home)] home: &Path,
) {
    a_cli_killed_while_its_vm_runs_at(LaunchStep::Answered, home);
}
