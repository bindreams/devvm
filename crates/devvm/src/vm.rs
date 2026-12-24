//! The public handles: [`Image`] (what instances are made from), [`Vm`] (a VM that dies with its handle) and
//! [`Instance`] (a named VM that stays until it is removed).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::access::SshSession;
use crate::backend::{EndError, FindOrAwaitGoneOutcome, MachineRecord};
use crate::contain::Lifetime;
use crate::engine::Engine;
use crate::engine::keys::{read_record, read_target};
use crate::exit::{ExitStatus, Output};
use crate::guest::GuestOs;
use crate::instance::dir::{EndMachineError, InstanceDir, OpExclusive, OpShared};
use crate::instance::name::InstanceName;
use crate::instance::registry::Owned;
use crate::store::fetch::LazyHttp;
use crate::vm::ops::{StopBounds, StopOutcome};
use crate::{Command, Result, StopOptions};

mod image;
mod launch;
mod ops;

pub(crate) use image::{DEFAULT_CPUS, DEFAULT_MEMORY};
pub use image::{Image, Vm, availability};
pub(crate) use launch::Started;
use launch::write_ssh_entry;
pub(crate) use ops::shut_down_by_command;

#[cfg(test)]
#[path = "vm_tests.rs"]
pub(crate) mod vm_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "vm_frozen_tests.rs"]
mod vm_frozen_tests;

#[cfg(all(test, windows))]
#[path = "vm_windows_tests.rs"]
mod vm_windows_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "vm_macos_tests.rs"]
mod vm_macos_tests;

#[cfg(all(test, not(any(windows, target_os = "macos"))))]
#[path = "vm_linux_tests.rs"]
mod vm_linux_tests;

/// Running commands in a guest and moving files in and out of it. Each method waits for the commands that change the
/// instance (`start`, `stop`, `remove`, `reboot`) and fails with `unavailable` when the VM is not running. A VM that
/// dies while a method works can fail it with `connection-lost` instead.
pub trait Guest {
    fn run(&self, cmd: &Command) -> Result<Output>;
    /// Resets the guest and waits until it has booted again. `unavailable` when an [`Instance::stop`] asked the guest to
    /// shut down: [`Instance::start`] boots it once it has powered off.
    fn reboot(&self) -> Result<()>;
    /// Copies the host file, symlink or directory `src` to the guest path `dest`.
    ///
    /// Names of one source directory that the destination directory takes for one are refused: names that differ only
    /// in case where it ignores case (Windows and macOS as they come), or only in Unicode normalization where it ignores
    /// that (every macOS volume).
    ///
    /// Contract: a copied tree has no name ending in a dot or a space and no Windows device name. Nothing checks this,
    /// and a tree that breaks it may be copied wrongly.
    fn copy_in(&self, src: &Path, dest: &str) -> Result<()>;
    /// Copies the guest file, symlink or directory `src` to the host path `dest`. Same contract as [`Guest::copy_in`].
    fn copy_out(&self, src: &str, dest: &Path) -> Result<()>;
}

/// Deletes what `machine` left outside the instance directory. Call it only once the machine is proven dead; a file
/// that cannot be deleted is a warning naming the instance.
pub(crate) fn remove_leftovers(engine: &Engine, dir: &InstanceDir, machine: &MachineRecord) {
    machine.remove_leftovers(engine.host(), &mut warn_for(engine, dir));
}

/// Removes the `ssh_config` entry of `dir`'s instance; a failure is a warning naming the instance. Call it before
/// `destroy`, while the name is still this instance's: once it is released, another command may place an instance of
/// the same name and write its entry, which this one must not remove.
pub(crate) fn remove_ssh_entry(engine: &Engine, dir: &InstanceDir) {
    if let Err(e) = engine.ssh_configs().remove_entry(dir.name()) {
        warn_for(engine, dir)(format!("cannot remove the ssh configuration entry: {}", e.message()));
    }
}

/// Reports a problem with the files of a dead machine of `dir` on the progress channel, naming the instance.
pub(crate) fn warn_for<'a>(engine: &'a Engine, dir: &'a InstanceDir) -> impl FnMut(String) + 'a {
    move |text| engine.progress().warn(&format!("instance {}: {text}", dir.name()))
}

/// A named VM that stays until it is removed.
pub struct Instance {
    engine: Arc<Engine>,
    handle: Handle,
}

/// How an `Instance` reaches its directory: opened by name, or created by this process, which then still owns it.
enum Handle {
    Open(InstanceDir),
    Owned(Owned),
}

impl Instance {
    /// The instance called `name` (case-insensitive). Reaps leftovers of dead devvm processes first.
    pub fn open(name: &str) -> Result<Instance> {
        let name = InstanceName::parse(name)?;
        let engine = Engine::from_env_stderr(Arc::new(LazyHttp::new()))?;
        Instance::open_in(&engine, name.as_str())
    }

    /// `open` in a given engine.
    pub(crate) fn open_in(engine: &Arc<Engine>, name: &str) -> Result<Instance> {
        let name = InstanceName::parse(name)?;
        let dir = engine.registry().open(&name)?;
        Ok(Instance {
            engine: engine.clone(),
            handle: Handle::Open(dir),
        })
    }

    pub(crate) fn dir(&self) -> &InstanceDir {
        match &self.handle {
            Handle::Open(dir) => dir,
            Handle::Owned(owned) => owned.dir(),
        }
    }

    pub fn name(&self) -> &str {
        self.dir().name().as_str()
    }

    /// Starts the VM and leaves it running after this process exits. Does nothing if it already runs. Waits for other
    /// commands working on the instance; `not-found` if one of them removed it.
    ///
    /// A VM that still runs after an [`Instance::stop`] asked its guest to shut down is waited for, up to 10 minutes, and
    /// then booted again; a guest that is still up by then is `unavailable`, and the VM is left running. A VM found to have
    /// failed since the last start is reported on the progress channel, and booted again. A shutdown that was begun
    /// inside the guest is not noticed: the VM counts as running until it has powered off.
    ///
    /// Returns once the guest has finished booting and answers over SSH, the instance record names the machine and the
    /// machine has been released from this process. A guest that does not answer fails the start and is killed; when the
    /// VM of a macOS guest failed meanwhile, the error names how.
    /// VMs start on Windows and macOS hosts; on Linux this is `not-supported`.
    pub fn start(&self) -> Result<()> {
        let dir = self.dir();
        let op = dir.op_exclusive()?;
        // Released under the op lock: a second `start` must not find running a machine that is still contained.
        launch::launch(
            &self.engine,
            dir,
            &op,
            Lifetime::OutlivesOwner,
            ops::quoting_the_serial_log,
            &mut |machine| machine.release(),
        )
        .map(drop)
    }

    /// Launches under `op`, the exclusive op lock the caller took, and waits for the guest; `None` when the machine
    /// already runs. The machine is resumed and still contained: the caller keeps it, and the session that found the
    /// guest ready.
    pub(crate) fn start_with(&self, op: &OpExclusive, lifetime: Lifetime) -> Result<Option<Started>> {
        launch::launch(&self.engine, self.dir(), op, lifetime, ops::left_to_the_vm, &mut |_| {
            Ok(())
        })
    }

    /// Asks the guest to shut down and waits for its VM to end, as long as `options` say. Does nothing to an instance
    /// that is not running. With [`StopWait::NoWait`](crate::StopWait::NoWait), `Ok` also means that the guest was asked
    /// and still runs.
    ///
    /// A guest that is not down in time is `timed-out`, and a guest that cannot be asked, and that no earlier `stop`
    /// asked, is the error of that. The VM
    /// is then left running, and a guest that is only slow still powers off; the next [`Instance::start`] waits for a
    /// guest that was asked, or that an interrupted `stop` may have asked, and boots it. With [`StopOptions::kill`] it
    /// has been killed instead, and the error says so. A guest that was sent the request and whose answer was lost, or
    /// that an earlier `stop` asked, may be shutting down, and gets the same time, whether or not it can be asked
    /// again; with [`StopWait::NoWait`](crate::StopWait::NoWait) the error is what became of the request, unless the
    /// guest is down already. A VM that has ended in time while macOS's process for it has not
    /// is `timed-out` too: nothing is killed, and the next [`Instance::start`] waits for that process. With
    /// [`StopWait::NoWait`](crate::StopWait::NoWait) that holds for a VM that had ended before this stop; one that ends
    /// after this stop asked its guest is `Ok`, whatever its process does.
    ///
    /// If a macOS guest's VM failed, before or during this stop, the stop returns that error whatever `options` say; a
    /// helper that ends during the stop without saying how is `io`. No later stop or start reports the failure again: the
    /// next stop is `Ok` unless macOS's process for the VM remains.
    pub fn stop(&self, options: &StopOptions) -> Result<()> {
        if self.stop_machine(options)?.is_none() {
            self.engine
                .progress()
                .message(&format!("instance {}: shutdown requested", self.dir().name()));
            return Ok(());
        }
        self.engine
            .progress()
            .message(&format!("instance {} is stopped", self.dir().name()));
        Ok(())
    }

    /// `Ended` for an instance that is not running, too, and `None` for a guest that was asked and not waited for. A
    /// machine that has ended or was killed is no longer recorded.
    fn stop_machine(&self, options: &StopOptions) -> Result<Option<StopOutcome>> {
        let dir = self.dir();
        let op = dir.op_exclusive()?;
        let record = dir.record()?;
        let Some(recorded) = &record.machine else {
            return Ok(Some(StopOutcome::Ended));
        };
        let backend = self.engine.backends().for_guest(record.guest)?;
        let warn = &mut warn_for(&self.engine, dir);
        let bounds = StopBounds::start(&self.engine, options.wait)?;
        let Some(machine) = recorded.launched() else {
            // The mark is cleared only under this lock, so its launcher died: the machine was never handed over.
            let host = self.engine.host();
            return match dir.end_machine(&op, &**backend, &recorded.machine, host, bounds.find(), warn) {
                Ok(()) => Ok(Some(StopOutcome::Ended)),
                Err(EndMachineError::End(EndError::Remains(_))) => {
                    Err(ops::process_remains_in_time(&recorded.machine.serial_log).with_step(ops::START_WAITS))
                }
                Err(e) => Err(e.into_error()),
            };
        };
        let outcome = match dir.find_or_await_gone(&op, &**backend, machine, bounds.find())? {
            FindOrAwaitGoneOutcome::Running(mut running) => {
                let guest = self.engine.guests().os(record.guest)?;
                let stopped = ops::stop(
                    &self.engine,
                    dir,
                    &op,
                    &*guest,
                    &**backend,
                    &mut *running,
                    &bounds,
                    recorded.shutdown_requested,
                    options.kill,
                )?;
                let Some(outcome) = stopped else {
                    return Ok(None);
                };
                outcome
            }
            // The record is stale.
            FindOrAwaitGoneOutcome::Gone => match backend.take_failure(machine) {
                Some(error) => StopOutcome::Failed(error.of_guest(&machine.serial_log)),
                None => StopOutcome::Ended,
            },
            FindOrAwaitGoneOutcome::ProcessRemains => {
                let log = &machine.serial_log;
                let error = match backend.take_failure(machine) {
                    Some(failure) => ops::naming_process(failure.of_guest(log), log),
                    None => ops::process_remains_in_time(log),
                };
                return Err(error.with_step(ops::START_WAITS));
            }
        };
        ops::retire(&self.engine, dir, &op, machine, outcome).map(Some)
    }

    /// Kills the VM by its recorded identity and deletes the instance. Waits for other commands working on it; if
    /// another command removed it first, that is `not-found`.
    pub fn remove(self) -> Result<()> {
        let dir = self.dir();
        let op = dir.op_exclusive()?;
        let record = dir.record()?;
        if let Some(recorded) = &record.machine {
            let backend = self.engine.backends().for_guest(record.guest)?;
            // Cleared first: a destroy that fails below must not leave a record naming a dead machine.
            dir.end_machine(
                &op,
                &**backend,
                &recorded.machine,
                self.engine.host(),
                None,
                &mut warn_for(&self.engine, dir),
            )
            .map_err(EndMachineError::into_error)?;
        }
        remove_ssh_entry(&self.engine, dir);
        dir.destroy(op)?;
        self.engine
            .progress()
            .message(&format!("removed instance {}", dir.name()));
        Ok(())
    }

    /// The `ssh_config` file through which the system `ssh` reaches this instance by its name, after writing the
    /// instance's entry in it from the machine that runs now. Fails with `unavailable`, as `run_to` does, when the
    /// instance's machine is not running.
    ///
    /// No lock is held while `ssh` runs: a `stop` or `rm` ends the session.
    pub fn ssh_config(&self) -> Result<PathBuf> {
        let dir = self.dir();
        let op = dir.op_shared()?;
        let running = read_target(&self.engine, dir, &op)?;
        write_ssh_entry(&self.engine, dir, &running.target).map_err(|e| {
            let kind = e.kind();
            e.with_context(
                kind,
                format!("cannot write the ssh configuration of instance {}", dir.name()),
            )
        })?;
        Ok(self.engine.ssh_configs().config())
    }
}

impl Instance {
    /// The guest of this instance and a new connection to it, with the shared op lock that keeps `stop`, `remove` and
    /// `reboot` from ending the machine under the caller.
    fn reached(&self) -> Result<(Arc<dyn GuestOs>, SshSession, OpShared)> {
        let dir = self.dir();
        let op = dir.op_shared()?;
        let record = read_record(&self.engine, dir, &op)?;
        let guest = self.engine.guests().os(record.guest)?;
        let (_, session) = ops::reach(&self.engine, dir, &record, &op)?;
        Ok((guest, session, op))
    }

    /// Runs `cmd` in the guest, writing its output to `out` and `err` as it arrives, and returns how it ended.
    ///
    /// Output the guest sent after the command's status that devvm cannot carry is reported on the progress channel;
    /// the status stands. A writer that fails is an `io` error, and the guest command is stopped, unless the command had
    /// already ended: the error then names its status.
    pub fn run_to(&self, cmd: &Command, out: &mut dyn Write, err: &mut dyn Write) -> Result<ExitStatus> {
        let (guest, session, _op) = self.reached()?;
        ops::run_to(&*guest, &session, cmd, out, err, &|lost| {
            self.engine.progress().warn(lost.message())
        })
    }
}

impl Guest for Instance {
    fn run(&self, cmd: &Command) -> Result<Output> {
        let (guest, session, _op) = self.reached()?;
        ops::run(&*guest, &session, cmd)
    }

    fn reboot(&self) -> Result<()> {
        let dir = self.dir();
        let op = dir.op_exclusive()?;
        ops::reboot(&self.engine, dir, &op, ops::quoting_the_serial_log).map(drop)
    }

    fn copy_in(&self, src: &Path, dest: &str) -> Result<()> {
        let (guest, session, _op) = self.reached()?;
        ops::copy_in(&self.engine, &guest, &session, src, dest)
    }

    fn copy_out(&self, src: &str, dest: &Path) -> Result<()> {
        let (guest, session, _op) = self.reached()?;
        ops::copy_out(&self.engine, &guest, &session, src, dest)
    }
}
