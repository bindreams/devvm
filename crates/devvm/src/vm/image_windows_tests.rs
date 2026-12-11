//! `up`'s containment as the VM sees it: in a kill-on-close job, which only Windows has, until the handover. The job
//! kills the VM of a CLI killed before the handover.

use std::path::Path;
use std::sync::Arc;

use super::image_frozen_tests::{cli_run, memory_fixture, nothing_is_left, running, up_killed_at, wait_until_dead};
use crate::StartOptions;
use crate::engine::engine_tests::image_of;
use crate::store::layers::layers_tests::names;
use crate::test_support::fake_vm::{STARTED, answer, started_port};
use crate::test_support::fixtures::unicode_home;

#[skuld::test]
fn up_asks_the_guest_while_the_vm_is_in_its_kill_on_close_job_and_hands_over_out_of_it(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, _) = memory_fixture(home);
    let path = fx.env.dirs.instances().join("foo");
    let at_ready = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, dir) = (at_ready.clone(), path.clone());
    fx.guests.on_ready(move || {
        seen.lock()
            .unwrap()
            .push(answer(started_port(&dir)).contains("kill-on-close=true"))
    });

    let instance = image_of(&fx.engine).up("foo", &StartOptions::default()).unwrap();

    assert_eq!(
        *at_ready.lock().unwrap(),
        [true],
        "the guest is asked while the VM is contained"
    );
    let machine = instance
        .dir()
        .record()
        .unwrap()
        .machine
        .expect("the record names the machine")
        .machine;
    assert!(running(&machine));
    assert!(answer(started_port(&path)).contains("kill-on-close=false"));
    instance.remove().unwrap();
    nothing_is_left(&fx);
}

fn an_up_killed_at(step: &str, home: &Path) {
    let (fx, _) = memory_fixture(home);
    let machine = up_killed_at(home, step);
    let placed = names(&fx.env.dirs.instances());
    assert_eq!(placed.len(), 1, "{placed:?}");
    let started_marker = fx.env.dirs.instances().join(&placed[0]).join(STARTED);
    if step == "disarmed" {
        // The containment was disarmed, so the VM outlives the killed CLI until the reaper finds it.
        assert!(running(&machine), "a disarmed VM survives its owner");
    } else {
        wait_until_dead(&machine);
    }

    if step == "spawned" || step == "recorded" {
        assert!(!started_marker.exists(), "a VM killed before the resume never ran");
    }

    fx.engine.reap();

    wait_until_dead(&machine);
    assert!(!running(&machine), "the reaper kills a VM the owner left behind");
    nothing_is_left(&fx);
}

#[skuld::test]
fn an_up_killed_after_the_spawn_is_reaped_with_its_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("spawned", home);
}

#[skuld::test]
fn an_up_killed_after_the_record_is_reaped_with_its_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("recorded", home);
}

#[skuld::test]
fn an_up_killed_after_the_resume_is_reaped_with_its_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("resumed", home);
}

#[skuld::test]
fn an_up_killed_after_the_disarm_is_reaped_with_its_vm(#[fixture(unicode_home)] home: &Path) {
    an_up_killed_at("disarmed", home);
}

#[skuld::test]
fn an_owner_killed_while_its_vm_runs_is_reaped_with_the_vm(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let (mut cli, name, machine) = cli_run(home);
    assert!(running(&machine));
    assert!(fx.env.dirs.instances().join(&name).exists());

    cli.kill().unwrap();
    cli.wait().unwrap();
    wait_until_dead(&machine);
    fx.engine.reap();

    nothing_is_left(&fx);
}
