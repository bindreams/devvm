//! Guest operations over an SSH session: what `Instance` and `Vm` share once each has a session to its guest.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::access::{Boot, BootBound, ExecEnd, Keepalive, SshSession, SshTarget, is_not_started, is_vm_exited};
use crate::backend::{Machine, MachineRecord};
use crate::contain::VmProcess;
use crate::engine::Engine;
use crate::engine::keys::{Running, read_record, running_of, target_of};
use crate::engine::ready::{read_boot_id, reconnect_after_reset};
use crate::exit::{ExitStatus, Output};
use crate::guest::{GuestOs, Shutdown};
use crate::instance::dir::{InstanceDir, OpExclusive, OpHeld};
use crate::instance::record::InstanceRecord;
use crate::{Command, Error, ErrorKind, Result};

#[cfg(test)]
#[path = "ops_tests.rs"]
pub(crate) mod ops_tests;

pub(super) fn run(guest: &dyn GuestOs, session: &SshSession, cmd: &Command) -> Result<Output> {
    session.exec_collect(&guest.wrap(cmd)?)
}

/// Runs `cmd`, writing its output to `out` and `err` as it arrives. The command's status is the result: what could not
/// be carried after it (`FinishedWithLoss`) goes to `warn`, and a host writer that closed is an `io` error.
pub(super) fn run_to(
    guest: &dyn GuestOs,
    session: &SshSession,
    cmd: &Command,
    out: &mut dyn Write,
    err: &mut dyn Write,
    warn: &dyn Fn(Error),
) -> Result<ExitStatus> {
    match session.exec(&guest.wrap(cmd)?, out, err)? {
        ExecEnd::Finished(status) => Ok(status),
        ExecEnd::FinishedWithLoss { status, lost } => {
            warn(lost);
            Ok(status)
        }
        ExecEnd::HostOutputClosed { error, status, lost } => {
            let context = match status {
                None => "writing the guest command's output failed, so the guest command was stopped".to_owned(),
                Some(status) => format!(
                    "writing the guest command's output failed after the guest command ended with {}",
                    status.describe()
                ),
            };
            let error = Error::io(ErrorKind::Io, context, error);
            Err(match lost {
                Some(lost) => {
                    error.with_step_naming(&lost, |lost| format!("the command's output was lost as well ({lost})"))
                }
                None => error,
            })
        }
    }
}

pub(super) fn copy_in(
    engine: &Engine,
    guest: &Arc<dyn GuestOs>,
    session: &SshSession,
    src: &Path,
    dest: &str,
) -> Result<()> {
    session
        .sftp()?
        .copy_in(src, dest, engine.host(), guest, engine.progress().as_ref())
}

pub(super) fn copy_out(
    engine: &Engine,
    guest: &Arc<dyn GuestOs>,
    session: &SshSession,
    src: &str,
    dest: &Path,
) -> Result<()> {
    session
        .sftp()?
        .copy_out(src, dest, engine.host(), guest, engine.progress().as_ref())
}

/// Ends `machine`, the machine of `dir`, gracefully, as `guest` is shut down ([`GuestOs::shutdown`]), and returns once
/// its process has exited: by the power button, or by the guest's own command, run over a new connection to `machine`
/// ([`shut_down_by_command`]).
///
/// The connection is made as a booting guest's is: it is retried until it succeeds, the machine's process exits or the
/// engine's boot bound passes. A connection that cannot be made is the error, and the machine is left running, unless
/// its process has exited: the machine is then ended as it was. Any failure names the serial log.
pub(super) fn shut_down(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
) -> Result<()> {
    let serial_log = machine.record().serial_log;
    end_by_guest(engine, dir, op, guest, machine).map_err(|e| e.of_guest(&serial_log))
}

fn end_by_guest(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
) -> Result<()> {
    let command = match guest.shutdown() {
        Shutdown::PowerButton => return machine.shutdown(),
        Shutdown::Command(command) => command,
    };
    let record = machine.record();
    let session = match target_of(engine, dir, &record, op).and_then(|target| connect_up(engine, &target, &record)) {
        Ok(session) => session,
        Err(e) if is_vm_exited(&e) => return machine.await_end(),
        // An error the watcher did not mark (no watch, no target): a process seen gone is gone.
        Err(e) => {
            return match VmProcess::attach(&record.process) {
                Ok(None) => machine.await_end(),
                Ok(Some(_)) => Err(e),
                Err(unknown) => Err(e.with_step_naming(&unknown, |unknown| {
                    format!("whether the VM process still runs is unknown: {unknown}")
                })),
            };
        }
    };
    shut_down_by_command(guest, &session, &command, machine)
}

/// Runs `guest`'s shutdown `command` over `session`, a connection to `machine`, then waits for the machine's end. A
/// command whose connection is lost after it reached the guest, or that TERM or HUP ended without a core dump (how a
/// guest going down ends its processes), has started the shutdown. Another status than 0 is `unavailable`, naming the
/// command and the status; it and any other failure leave the machine running.
pub(crate) fn shut_down_by_command(
    guest: &dyn GuestOs,
    session: &SshSession,
    command: &Command,
    machine: &mut dyn Machine,
) -> Result<()> {
    // The boot bound ended the connect; it must not end the shutdown command.
    session.finish_boot();
    match run(guest, session, command) {
        Ok(output) if output.status == ExitStatus::Code(0) || is_going_down(&output.status) => {}
        Ok(output) => {
            return Err(Error::new(
                ErrorKind::Unavailable,
                format!(
                    "the guest's shutdown command `{}` ended with {}: {}",
                    command.argv.join(" "),
                    output.status.describe(),
                    output.stderr_lossy().trim()
                ),
            ));
        }
        Err(e) if e.kind() == ErrorKind::ConnectionLost && !is_not_started(&e) => {}
        Err(e) => return Err(e),
    }
    machine.await_end()
}

/// Whether `status` is a signal a guest sends its processes as it goes down. A crash (another signal, a core dump) is
/// not.
fn is_going_down(status: &ExitStatus) -> bool {
    matches!(status, ExitStatus::Signal { name, core_dumped: false } if name == "TERM" || name == "HUP")
}

/// The machine of `dir`, named by its `record` (read under `op`), and a new connection to it ([`connect`]).
pub(super) fn reach(
    engine: &Engine,
    dir: &InstanceDir,
    record: &InstanceRecord,
    op: &impl OpHeld,
) -> Result<(Running, SshSession)> {
    let running = running_of(engine, dir, record, op)?;
    let session = connect(engine, &running.target, &running.record)?;
    Ok((running, session))
}

/// A new connection to `machine` at `target`, retried as a booting guest's is: it ends with a session, with the exit of
/// the machine's process (`is_vm_exited`) or when the engine's boot bound passes. The session is still booting.
fn connect_up(engine: &Engine, target: &SshTarget, machine: &MachineRecord) -> Result<SshSession> {
    let bound = BootBound::start(engine.boot_bound())?;
    SshSession::connect(
        target,
        Keepalive::STANDARD,
        engine.vm_exit(machine)?,
        Some(Boot::from_now_on(bound, &target.serial_log, engine.progress().as_ref())),
        engine.progress().as_ref(),
    )
}

/// A new connection to `machine` at `target`: a single attempt, so a failure is final. (A guest that is still booting
/// is `ready::reconnect_after_reset`'s.)
fn connect(engine: &Engine, target: &SshTarget, machine: &MachineRecord) -> Result<SshSession> {
    SshSession::connect(
        target,
        Keepalive::STANDARD,
        engine.vm_exit(machine)?,
        None,
        engine.progress().as_ref(),
    )
}

/// Resets the running guest of `dir` in place and returns the session to the new boot, once the guest has booted and
/// is ready. The new boot is the one whose boot id differs from the old one's, read on a connection of its own. The
/// caller holds the exclusive op lock. A failure after the reset leaves the machine running.
pub(super) fn reboot(engine: &Engine, dir: &InstanceDir, op: &OpExclusive) -> Result<SshSession> {
    let record = read_record(engine, dir, op)?;
    let guest = engine.guests().os(record.guest)?;
    let (mut running, before) = reach(engine, dir, &record, op)?;
    let old_id = read_boot_id(&*guest, &before)?.into_id()?;
    let log_from = running.machine.reset()?;
    // The connection to the old boot is no use to anyone now.
    drop(before);
    reconnect_after_reset(
        engine,
        &*guest,
        dir.name(),
        &running.target,
        &running.record,
        &old_id,
        log_from,
    )
}
