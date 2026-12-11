//! `up` killed before the handover on macOS. Nothing kills its VM then: the next devvm command reaps it by its record.
//! A VM killed before it was recorded stays frozen and never runs.

use std::path::Path;

use super::image_frozen_tests::{cli_run, memory_fixture, nothing_is_left, running, up_killed_at, wait_until_dead};
use crate::contain::VmProcess;
use crate::contain::contain_macos_tests::is_stopped;
use crate::store::layers::layers_tests::names;
use crate::test_support::fake_vm::STARTED;
use crate::test_support::fixtures::unicode_home;

#[skuld::test]
fn an_owner_killed_while_its_vm_runs_leaves_the_vm_to_the_next_reap(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let (mut cli, name, machine) = cli_run(home);
    assert!(fx.env.dirs.instances().join(&name).exists());

    cli.kill().unwrap();
    cli.wait().unwrap();
    assert!(running(&machine), "nothing kills the VM of a killed owner");
    fx.engine.reap();

    wait_until_dead(&machine);
    nothing_is_left(&fx);
}

fn an_up_killed_at(step: &str, home: &Path) {
    let (fx, _) = memory_fixture(home);
    let machine = up_killed_at(home, step);
    let placed = names(&fx.env.dirs.instances());
    assert_eq!(placed.len(), 1, "{placed:?}");
    let ran = fx.env.dirs.instances().join(&placed[0]).join(STARTED).exists();
    let frozen = step == "spawned" || step == "recorded";
    assert_eq!(is_stopped(machine.process.pid), frozen, "the VM is as the kill left it");
    assert_eq!(ran, !frozen, "a VM killed before the resume never ran");

    fx.engine.reap();

    if step == "spawned" {
        // Nothing recorded the VM, so the reaper cannot find it.
        assert!(is_stopped(machine.process.pid), "the unrecorded VM stays frozen");
        VmProcess::attach(&machine.process).unwrap().unwrap().kill().unwrap();
    }
    wait_until_dead(&machine);
    assert!(!running(&machine), "the reaper kills a VM the owner left behind");
    nothing_is_left(&fx);
}

#[skuld::test]
fn an_up_killed_after_the_spawn_leaves_a_frozen_vm_and_its_instance_is_reaped(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("spawned", home);
}

#[skuld::test]
fn an_up_killed_after_the_record_is_reaped_with_its_frozen_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("recorded", home);
}

#[skuld::test]
fn an_up_killed_after_the_resume_is_reaped_with_its_running_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("resumed", home);
}

#[skuld::test]
fn an_up_killed_after_the_disarm_is_reaped_with_its_running_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("disarmed", home);
}
