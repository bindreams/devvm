//! Starting a machine for an instance: the spec, the frozen launch, the record, the resume.

use std::sync::Arc;

use crate::access::keys::{InstanceKeys, client_key_path};
use crate::access::ssh_config::SshConfigEntry;
use crate::access::{Deadline, SshSession, SshTarget, humanly};
use crate::backend::{
    AwaitEndOutcome, Backend, Endpoint, KillOutcome, Machine, MachineRecord, MachineSpec, process_remains_text,
};
use crate::contain::Lifetime;
use crate::engine::keys::{ensure_keys, keys_dir, read_record, target_for};
use crate::engine::ready::connect_ready;
use crate::engine::{Engine, LaunchStep};
use crate::guest::{GuestOs, SeedKeys, SeedSpec};
use crate::instance::dir::{EndMachineError, InstanceDir, OpExclusive};
use crate::instance::record::RecordedMachine;
use crate::progress::Total;
use crate::vm::ops::{BootFailed, POWERING_OFF, START_WAITS};
use crate::vm::{remove_leftovers, warn_for};
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "launch_tests.rs"]
mod launch_tests;

/// A machine that runs and has answered, reached through `session`; still contained unless the hand-over released it.
pub(crate) struct Started {
    pub machine: Box<dyn Machine>,
    pub session: SshSession,
}

/// Launches the machine of `dir` unless it already runs (`None`), once a guest that a `stop` asked to shut down has
/// powered off ([`await_power_off`]), waits until the guest answers, runs `hand_over` on the machine (`start` releases it
/// there) and records it running. The machine comes back resumed, with the session that found the guest ready.
///
/// From before the resume until that last record, the record marks the launch unfinished. Contract: the mark is cleared
/// only here, under `op`, so a command that takes the op lock and finds it knows this launch died before the hand-over.
///
/// What a devvm killed before the machine is released leaves, by host:
/// - Windows: the machine dies with it. Killed inside cosca's frozen spawn, between creating the process and putting it
///   into its job, it leaves a frozen process that nothing kills or records.
/// - macOS: nothing kills the machine. Killed before the first record, it stays frozen and never runs, and nothing
///   records or ends it. Killed after that record and before the mark is cleared, frozen or running, the next devvm
///   command ends the machine by its record: the instance is stopped. Killed after the mark is cleared (an owned
///   launch, whose caller releases the machine later), the machine runs until the next devvm command reaps the
///   instance.
///
/// A failure at any step after the resume kills the machine and clears its record. `boot_failed` makes the error of a
/// guest that did not become ready.
pub(super) fn launch(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    lifetime: Lifetime,
    boot_failed: BootFailed,
    hand_over: &mut dyn FnMut(&mut dyn Machine) -> Result<()>,
) -> Result<Option<Started>> {
    let Some(Launched {
        mut machine,
        running,
        keys,
        guest,
        backend,
    }) = launch_machine(engine, dir, op, lifetime)?
    else {
        return Ok(None);
    };
    let backend = Some(&*backend);
    let session = match await_ready(engine, dir, &keys, &*guest, &running) {
        Ok(session) => session,
        Err(e) => {
            let error = boot_failed(e, &running.serial_log);
            return Err(abandon(engine, dir, op, backend, &mut *machine, error));
        }
    };
    engine.hooks().reached(LaunchStep::Answered, &running);
    if let Err(e) = hand_over(&mut *machine) {
        return Err(abandon(engine, dir, op, backend, &mut *machine, e));
    }
    // A machine may learn its endpoints only by running, so its record is written once more.
    let launched = RecordedMachine {
        machine: running,
        launch_unfinished: false,
        shutdown_requested: false,
    };
    if let Err(e) = dir.update(op, &mut |record| record.machine = Some(launched.clone())) {
        return Err(abandon(engine, dir, op, backend, &mut *machine, e));
    }
    Ok(Some(Started { machine, session }))
}

/// A machine `launch_machine` resumed, with what the wait for its guest needs.
struct Launched {
    machine: Box<dyn Machine>,
    /// The machine's record once running; the instance record names it once the machine is handed over.
    running: MachineRecord,
    keys: InstanceKeys,
    guest: Arc<dyn GuestOs>,
    backend: Arc<dyn Backend>,
}

/// `launch` up to and including the resume; the guest is not yet awaited, and the record still marks the launch
/// unfinished.
fn launch_machine(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    lifetime: Lifetime,
) -> Result<Option<Launched>> {
    let record = read_record(engine, dir, op)?;
    let backend = engine.backends().for_guest(record.guest)?;
    if let Some(recorded) = &record.machine {
        match recorded.launched() {
            Some(machine) => {
                match dir.find_machine(&**backend, machine)? {
                    Some(mut running) if recorded.shutdown_requested => {
                        await_power_off(engine, dir, &**backend, &mut *running)?;
                    }
                    Some(_) => return Ok(None),
                    None => {
                        backend.await_gone(machine)?;
                        if let Some(failure) = backend.take_failure(machine) {
                            warn_of_failed_vm(engine, dir, failure);
                        }
                    }
                }
                // The machine is dead, so its leftovers go.
                dir.retire_machine(op, machine, engine.host(), &mut warn_for(engine, dir))?;
            }
            // The mark is cleared only under this lock, so its launcher died: the machine was never handed over.
            None => dir
                .end_machine(
                    op,
                    &**backend,
                    &recorded.machine,
                    engine.host(),
                    None,
                    &mut warn_for(engine, dir),
                )
                .map_err(EndMachineError::into_error)?,
        }
    }

    let guest = engine.guests().os(record.guest)?;
    let accel = engine
        .host()
        .accelerator(record.arch)
        .map_err(|unavailable| Error::new(ErrorKind::Unavailable, unavailable.to_string()))?;
    let keys = ensure_keys(dir, op, engine.host(), &mut warn_for(engine, dir))?;
    let seed_dir = dir.path().join("seed");
    std::fs::create_dir_all(&seed_dir)
        .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", seed_dir.display()), e))?;
    let seed = guest.instance_seed(
        engine.host(),
        &SeedSpec {
            hostname: dir.id().hostname(),
            dir: seed_dir,
            instance_id: *dir.id(),
            keys: SeedKeys {
                client_public: keys.client_public.clone(),
                host_private: keys.host_private.clone(),
                host_public: keys.host_public.clone(),
            },
        },
    )?;
    let spec = MachineSpec {
        id: *dir.id(),
        dir: dir.path().to_path_buf(),
        arch: record.arch,
        accel,
        cpus: record.cpus,
        memory: record.memory,
        network: record.network,
        disk: dir.disk(),
        media: vec![seed.media],
        profile: guest.device_profile(record.arch),
        firmware: None,
        forwards: vec![Endpoint::Normal],
        serial_log: dir.serial_log(),
        lifetime,
    };

    let mut machine = backend.launch(&spec)?;
    let machine_record = machine.record();
    engine.hooks().reached(LaunchStep::Spawned, &machine_record);
    let unfinished = RecordedMachine {
        machine: machine_record.clone(),
        launch_unfinished: true,
        shutdown_requested: false,
    };
    if let Err(e) = dir.update(op, &mut |record| record.machine = Some(unfinished.clone())) {
        // Not recorded, so nothing could find it again: it must not run.
        return Err(match kill_unrecorded(engine, dir, &mut *machine) {
            Ok(KillOutcome::Ended) => e,
            Ok(KillOutcome::ProcessRemains) => left_process(e, &machine_record),
            Err(kill) => survivor(e, kill, "it was never recorded, so nothing can find it"),
        });
    }
    engine.hooks().reached(LaunchStep::Recorded, &machine_record);
    if let Err(e) = machine.resume() {
        // `e` is what the backend knows of the failure.
        return Err(abandon(engine, dir, op, None, &mut *machine, e));
    }
    let running = machine.record();
    engine.hooks().reached(LaunchStep::Resumed, &running);
    Ok(Some(Launched {
        machine,
        running,
        keys,
        guest,
        backend: backend.clone(),
    }))
}

/// Waits for the end of `machine`, the machine of `dir`, whose guest a `stop` asked to shut down, up to the engine's
/// boot bound. A guest that stays up, or whose VM QEMU has stopped, is left as it is, and the error says how to end
/// it. A VM that failed instead is over too: that is a warning. The wait for macOS's process for a VM that has ended has
/// no bound, as for a machine that is found gone.
fn await_power_off(engine: &Engine, dir: &InstanceDir, backend: &dyn Backend, machine: &mut dyn Machine) -> Result<()> {
    let name = dir.name();
    let task = engine.progress().task(format!("starting {name}"), Total::Unknown);
    task.status(POWERING_OFF);
    let bound = Deadline::start(engine.boot_bound())?;
    let record = machine.record();
    let kill = format!("`devvm stop --kill {name}` ends it");
    match machine.await_end_by(bound.at()) {
        Ok(AwaitEndOutcome::Ended) => {}
        Ok(AwaitEndOutcome::ProcessRemains) => backend.await_gone(&record)?,
        Ok(AwaitEndOutcome::Failed(failure)) => {
            warn_of_failed_vm(engine, dir, failure);
            // Reported, so no later command may find it, should the clean-up fail or be interrupted.
            drop(backend.take_failure(&record));
            // Cleans up after it.
            machine.kill(None)?;
        }
        Err(e) => return Err(e.with_step(kill)),
        Ok(AwaitEndOutcome::StillRunning) => {
            return Err(Error::new(
                ErrorKind::Unavailable,
                format!(
                    "the guest was asked to shut down and still runs after {}; {kill}",
                    humanly(bound.limit())
                ),
            )
            .with_serial_log(&record.serial_log));
        }
    }
    task.finish();
    Ok(())
}

/// Warns that the last VM of `dir` failed, which does not keep the next one from booting. The serial log is not named: the
/// next VM's replaces it.
fn warn_of_failed_vm(engine: &Engine, dir: &InstanceDir, failure: Error) {
    warn_for(engine, dir)(failure.without_serial_log().message().to_owned());
}

/// Writes the instance's `ssh_config` entry for plain `ssh` and editors: the top-level `config` and the entry for
/// `target`. A failed `config` does not keep the entry from being written (an editor may include `<name>.conf` on its
/// own); the first failure is returned, with the second named after it. The embedded client does not read it, so a
/// start reports a failure and goes on; `Instance::ssh_config` does not.
pub(crate) fn write_ssh_entry(engine: &Engine, dir: &InstanceDir, target: &SshTarget) -> Result<()> {
    let configs = engine.ssh_configs();
    let top_level = configs.ensure_top_level();
    let entry = SshConfigEntry {
        name: dir.name().clone(),
        id: *dir.id(),
        port: target.addr.port(),
        identity: client_key_path(&keys_dir(dir)),
        known_hosts: dir.path().join("known_hosts"),
    };
    match (top_level, configs.write_entry(&entry, &target.host_public)) {
        (Err(first), Err(second)) => Err(first.with_step_naming(&second, |second| format!("{second} as well"))),
        (Err(first), Ok(())) => Err(first),
        (Ok(()), written) => written,
    }
}

fn await_ready(
    engine: &Engine,
    dir: &InstanceDir,
    keys: &InstanceKeys,
    guest: &dyn GuestOs,
    running: &MachineRecord,
) -> Result<SshSession> {
    let target = target_for(format_args!("instance {}", dir.name()), running, keys)?;
    if let Err(e) = write_ssh_entry(engine, dir, &target) {
        warn_for(engine, dir)(format!("cannot write the ssh configuration: {}", e.message()));
    }
    connect_ready(engine, guest, dir.name(), &target, running)
}

/// A recorded machine that must not run after all: kills it and clears the record that names it. `cause` is why the
/// start failed and comes back as the error. A machine that cannot be killed may still run, so its record stays and the
/// next stop or remove of the instance ends it; the returned error then names both failures. A VM that failed by itself
/// may be why: `backend` is asked how, and the error names that too. `None` when `cause` says it already.
fn abandon(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    backend: Option<&dyn Backend>,
    machine: &mut dyn Machine,
    cause: Error,
) -> Error {
    let killed = machine.kill(None);
    let cause = match backend.and_then(|backend| backend.take_failure(&machine.record())) {
        Some(failure) => cause.with_step(failure.without_serial_log().message()),
        None => cause,
    };
    match killed {
        Ok(KillOutcome::Ended) => {}
        Ok(KillOutcome::ProcessRemains) => return left_process(cause, &machine.record()),
        Err(kill) => {
            return survivor(
                cause,
                kill,
                "its record is kept, and the next stop or remove of the instance ends it",
            );
        }
    }
    if let Err(clear) = dir.retire_machine(op, &machine.record(), engine.host(), &mut warn_for(engine, dir)) {
        engine.progress().warn(&format!(
            "instance {} could not be started, and its record still names the machine ({}); the next devvm \
             command on it clears that",
            dir.name(),
            clear.message()
        ));
    }
    cause
}

/// Kills a machine that must not run, and deletes its leftovers once it is over. The error is the failed kill.
fn kill_unrecorded(engine: &Engine, dir: &InstanceDir, machine: &mut dyn Machine) -> Result<KillOutcome> {
    let killed = machine.kill(None)?;
    if killed == KillOutcome::Ended {
        remove_leftovers(engine, dir, &machine.record());
    }
    Ok(killed)
}

/// The error of a start that failed (`cause`) and killed `machine`, which left macOS's process for it.
fn left_process(cause: Error, machine: &MachineRecord) -> Error {
    let remains = process_remains_text(&machine.serial_log, cause.serial_log());
    cause.with_step(remains).with_step(START_WAITS)
}

/// The error of a start that failed (`cause`) while the machine it had launched could not be killed (`kill`).
fn survivor(cause: Error, kill: Error, what_happens: &str) -> Error {
    cause.with_step_naming(&kill, |kill| {
        format!(
            "the machine that failed to start could not be killed either ({kill}) and may still run: {what_happens}"
        )
    })
}
