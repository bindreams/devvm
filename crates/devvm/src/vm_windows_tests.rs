//! `Instance::start` facts only Windows has: a record the test holds open without sharing, so it cannot be written, and
//! the VM's kill-on-close job, which kills it with a CLI killed inside the launch.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::vm_frozen_tests::{Spied, assert_answers_as, killed_at, memory_fixture, recorded, running, wait_until_dead};
use crate::backend::MachineRecord;
use crate::engine::engine_tests::{engine_fixture_from, engine_fixture_with, instance_in, leaking_backend};
use crate::engine::{LaunchHooks, LaunchStep};
use crate::test_support::fake_vm::{STARTED, answer, started_port};
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::{ErrorKind, Instance, InstanceState, ListFilter};

/// Holds `record.json` open without sharing from the `step` on, so that no record read or write succeeds.
struct HoldsRecordFrom {
    step: LaunchStep,
    instance_dir: std::sync::OnceLock<std::path::PathBuf>,
    held: std::sync::Mutex<Option<std::fs::File>>,
}

impl HoldsRecordFrom {
    fn new(step: LaunchStep) -> Arc<HoldsRecordFrom> {
        Arc::new(HoldsRecordFrom {
            step,
            instance_dir: std::sync::OnceLock::new(),
            held: std::sync::Mutex::new(None),
        })
    }

    fn release(&self) {
        *self.held.lock().unwrap() = None;
    }
}

impl LaunchHooks for HoldsRecordFrom {
    fn reached(&self, step: LaunchStep, _machine: &MachineRecord) {
        if step == self.step {
            use std::os::windows::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(
                    self.instance_dir
                        .get()
                        .expect("the test set the directory")
                        .join("record.json"),
                )
                .unwrap();
            *self.held.lock().unwrap() = Some(file);
        }
    }
}

#[skuld::test]
fn a_record_write_that_fails_after_the_spawn_kills_the_unrecorded_machine(#[fixture(unicode_home)] home: &Path) {
    let hooks = HoldsRecordFrom::new(LaunchStep::Spawned);
    let (wrap, kills) = Spied::wrap(false);
    let fx = engine_fixture_with(home, Arc::new(MemoryProgress::default()), hooks.clone(), wrap);
    let dir = instance_in(&fx, "foo", home);
    hooks.instance_dir.set(dir.path().to_path_buf()).unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the record cannot be written");

    hooks.release();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert_eq!(fx.fake.launches(), 1);
    assert_eq!(kills.load(Ordering::SeqCst), 1, "the unrecorded machine is killed");
    let machine = &fx.fake.launched()[0];
    wait_until_dead(machine);
    assert!(!running(machine), "an unrecorded machine must not run");
    assert!(recorded(&instance).is_none());
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    instance.remove().unwrap();
}

#[skuld::test]
fn a_second_record_write_that_fails_kills_the_machine_and_deletes_its_leftovers(#[fixture(unicode_home)] home: &Path) {
    let hooks = HoldsRecordFrom::new(LaunchStep::Resumed);
    let progress = Arc::new(MemoryProgress::default());
    let (wrap, kills) = Spied::wrap(false);
    let fx = engine_fixture_from(home, progress.clone(), hooks.clone(), leaking_backend(home), wrap);
    let dir = instance_in(&fx, "foo", home);
    hooks.instance_dir.set(dir.path().to_path_buf()).unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the record cannot be written");

    hooks.release();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert_eq!(kills.load(Ordering::SeqCst), 1, "the machine is killed");
    let machine = fx.fake.launched()[0].clone();
    wait_until_dead(&machine);
    assert!(
        !running(&machine),
        "a machine whose endpoints could not be recorded must not run"
    );
    assert!(!machine.leftovers.is_empty());
    for leftover in &machine.leftovers {
        assert!(!leftover.exists(), "the failed start left {}", leftover.display());
    }
    assert!(
        progress
            .warnings()
            .iter()
            .any(|m| m.contains("foo") && m.contains("record still names")),
        "the record could not be cleared either, and the warning says so: {:?}",
        progress.warnings()
    );
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    // The record names a dead machine, which the next command on the instance clears.
    instance.stop().unwrap();
    assert!(recorded(&instance).is_none());
    instance.remove().unwrap();
}

#[skuld::test]
fn an_unrecorded_machine_that_cannot_be_killed_is_named_in_the_error(#[fixture(unicode_home)] home: &Path) {
    let hooks = HoldsRecordFrom::new(LaunchStep::Spawned);
    let (wrap, kills) = Spied::wrap_with(false, true);
    let fx = engine_fixture_with(home, Arc::new(MemoryProgress::default()), hooks.clone(), wrap);
    let dir = instance_in(&fx, "foo", home);
    hooks.instance_dir.set(dir.path().to_path_buf()).unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the record cannot be written");

    hooks.release();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert_eq!(kills.load(Ordering::SeqCst), 1);
    let text = error.to_string();
    assert!(
        text.contains("refused the kill") && text.contains("never recorded"),
        "{text}"
    );
    instance.remove().unwrap();
}

#[skuld::test]
fn start_asks_the_guest_while_the_vm_is_in_its_kill_on_close_job_and_releases_it_after(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let at_ready = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, path) = (at_ready.clone(), dir.path().to_path_buf());
    fx.guests.on_ready(move || {
        seen.lock()
            .unwrap()
            .push(answer(started_port(&path)).contains("kill-on-close=true"))
    });
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    assert_eq!(
        *at_ready.lock().unwrap(),
        [true],
        "the guest is asked while the VM is contained"
    );
    assert!(
        answer(started_port(dir.path())).contains("kill-on-close=false"),
        "the machine is released once the guest has answered"
    );
    assert!(running(&recorded(&instance).unwrap()));
    instance.remove().unwrap();
}

fn a_cli_killed_at(step: LaunchStep, home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let (_cli, machine) = killed_at(&fx, home, step);
    wait_until_dead(&machine);

    assert!(!running(&machine), "the VM died with the CLI");
    let before_the_run = !matches!(step, LaunchStep::Resumed);
    if before_the_run {
        assert!(
            !dir.path().join(STARTED).exists(),
            "a VM killed before the resume never ran"
        );
    }
    let record = dir.record().unwrap().machine;
    match step {
        LaunchStep::Spawned => assert!(record.is_none(), "nothing was recorded yet"),
        LaunchStep::Recorded => assert_eq!(record, Some(machine)),
        // The endpoints are recorded after the `Resumed` step, so a CLI killed there left the record from before.
        LaunchStep::Resumed => assert_eq!(
            record,
            Some(MachineRecord {
                ssh: Vec::new(),
                ..machine
            })
        ),
    }
    assert_eq!(
        fx.engine.list(ListFilter::All).unwrap()[0].state,
        InstanceState::Stopped
    );

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().expect("a later start launches again");
    assert_eq!(fx.fake.launches(), 1);
    let restarted = recorded(&instance).unwrap();
    assert!(running(&restarted));
    assert_answers_as(&restarted);
    instance.remove().unwrap();
}

#[skuld::test]
fn a_cli_killed_after_the_spawn_leaves_no_vm(#[fixture(unicode_home)] home: &Path) {
    a_cli_killed_at(LaunchStep::Spawned, home);
}

#[skuld::test]
fn a_cli_killed_after_the_record_leaves_no_vm(#[fixture(unicode_home)] home: &Path) {
    a_cli_killed_at(LaunchStep::Recorded, home);
}

#[skuld::test]
fn a_cli_killed_after_the_resume_leaves_no_vm(#[fixture(unicode_home)] home: &Path) {
    a_cli_killed_at(LaunchStep::Resumed, home);
}
