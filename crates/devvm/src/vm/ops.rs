//! Guest operations over an SSH session: what `Instance` and `Vm` share once each has a session to its guest.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::access::{
    BootBound, ExecEnd, Keepalive, SshSession, SshTarget, humanly, is_bound_passed, is_not_started, is_vm_exited,
};
use crate::backend::{AwaitEndOutcome, Machine, MachineRecord, NOT_ASKED};
use crate::contain::VmProcess;
use crate::engine::Engine;
use crate::engine::keys::{Running, read_record, running_of, target_of};
use crate::engine::ready::{WAITING_FOR_SSH, read_boot_id, reconnect_after_reset};
use crate::exit::{ExitStatus, Output};
use crate::guest::{GuestOs, Shutdown};
use crate::instance::dir::{InstanceDir, OpExclusive, OpHeld};
use crate::instance::record::InstanceRecord;
use crate::progress::Total;
use crate::{Command, Error, ErrorKind, Result, StopOptions};

#[cfg(test)]
#[path = "ops_tests.rs"]
pub(crate) mod ops_tests;

pub(super) fn run(guest: &dyn GuestOs, session: &SshSession, cmd: &Command) -> Result<Output> {
    session.exec_collect(&guest.wrap(cmd)?)
}

/// Runs `cmd`, writing its output to `out` and `err` as it arrives. The command's status is the result: what could not
/// be carried after it (`FinishedWithLoss`) goes to the progress channel, and a host writer that closed is an `io`
/// error.
pub(super) fn run_to(
    engine: &Engine,
    guest: &dyn GuestOs,
    session: &SshSession,
    cmd: &Command,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<ExitStatus> {
    match session.exec(&guest.wrap(cmd)?, out, err)? {
        ExecEnd::Finished(status) => Ok(status),
        ExecEnd::FinishedWithLoss { status, lost } => {
            engine.progress().warn(lost.message());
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
/// its process has exited, however long the guest takes. The guest is asked within the engine's boot bound. A guest
/// that cannot be asked is the error, and the machine is left running.
pub(super) fn shut_down(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
) -> Result<()> {
    let connect = BootBound::start(engine.boot_bound())?;
    request_shutdown(engine, dir, op, guest, machine, Some(connect), BootBound::UNLIMITED)?;
    machine.await_end(None).map(drop)
}

/// How [`stop`] went.
pub(super) enum StopOutcome {
    Ended,
    /// The guest was asked to shut down and not waited for.
    Requested,
    /// The machine was killed; what the stop reports.
    Killed(Error),
}

/// Stops `machine`, the machine of `dir`, as `options` say. An error leaves the machine as it was.
pub(super) fn stop(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    options: &StopOptions,
) -> Result<StopOutcome> {
    let task = engine
        .progress()
        .task(format!("stopping {}", dir.name()), Total::Unknown);
    if let Shutdown::Command(_) = guest.shutdown() {
        task.status(WAITING_FOR_SSH);
    }
    let no_wait = options.timeout == Some(Duration::ZERO);
    let bound = match options.timeout {
        None => BootBound::UNLIMITED,
        // The guest is not waited for, but a request that gets no answer has to end.
        Some(_) if no_wait => BootBound::start(Keepalive::STANDARD.handshake_bound()?)?,
        Some(limit) => BootBound::start(limit).unwrap_or(BootBound::UNLIMITED),
    };
    let limit = humanly(bound.limit());
    let limited = bound.deadline().is_some();
    // Asking ends even when the wait for the power-off does not: an SSH that never takes a connection is not a guest
    // that is slow to shut down.
    let ask_within = if limited {
        (!no_wait).then_some(bound)
    } else {
        Some(BootBound::start(engine.boot_bound())?)
    };
    let requested = request_shutdown(engine, dir, op, guest, machine, ask_within, bound);
    let ended = requested.and_then(|()| {
        if no_wait {
            return machine.await_end(Some(Instant::now()));
        }
        task.status("waiting for the guest to power off");
        machine.await_end(bound.deadline())
    });
    let error = match ended {
        Ok(AwaitEndOutcome::Ended) => {
            task.finish();
            return Ok(StopOutcome::Ended);
        }
        Ok(AwaitEndOutcome::StillRunning) if no_wait && !options.kill => {
            task.finish();
            return Ok(StopOutcome::Requested);
        }
        Ok(AwaitEndOutcome::StillRunning) => {
            let text = if no_wait {
                "the guest was asked to shut down".to_owned()
            } else {
                format!("the guest did not power off within {limit}")
            };
            Error::new(ErrorKind::TimedOut, text).with_serial_log(machine.record().serial_log)
        }
        Err(e) if limited && !no_wait && (e.kind() == ErrorKind::TimedOut || is_bound_passed(&e)) => e.with_context(
            ErrorKind::TimedOut,
            format!("the guest did not shut down within {limit}"),
        ),
        // `TimedOut` is the stop's own time, and it had none.
        Err(e) if e.kind() == ErrorKind::TimedOut => {
            e.with_context(ErrorKind::Unavailable, "cannot ask the guest to shut down")
        }
        Err(e) => e,
    };
    if !options.kill {
        return Err(match error.kind() {
            ErrorKind::TimedOut => error.with_step("the VM is still running, and --kill would end it"),
            _ => error,
        });
    }
    task.status("killing the VM");
    if let Err(kill) = machine.kill() {
        return Err(kill.with_step_naming(&error, |error| format!("the VM was to be killed because of {error}")));
    }
    Ok(StopOutcome::Killed(if no_wait && error.kind() != ErrorKind::TimedOut {
        error.with_context(ErrorKind::TimedOut, "the VM was killed without waiting for the guest")
    } else {
        error.with_step("the VM was killed")
    }))
}

/// Asks the guest of `machine`, the machine of `dir`, to shut down, as `guest` is ([`GuestOs::shutdown`]): by the power
/// button, or by the guest's own command, run over a new connection ([`connect`], with `connect_within`). `request`
/// bounds the asking, not what the guest then does; a command that is still running when it passes has reached the
/// guest. A press of the power button is bounded by `connect_within`, where there is one. A machine whose process has
/// exited needs no asking. An error leaves the machine running, and says so when the guest was not asked.
fn request_shutdown(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    connect_within: Option<BootBound>,
    request: BootBound,
) -> Result<()> {
    let command = match guest.shutdown() {
        Shutdown::PowerButton => return machine.request_shutdown(connect_within.unwrap_or(request).deadline()),
        Shutdown::Command(command) => command,
    };
    let record = machine.record();
    let connected =
        target_of(engine, dir, &record, op).and_then(|target| connect(engine, &target, &record, connect_within));
    let session = match connected {
        Ok(session) => session,
        Err(e) if is_vm_exited(&e) => return Ok(()),
        // An error the watcher did not mark (no watch, no target): a process seen gone is gone.
        Err(e) => {
            return match VmProcess::attach(&record.process) {
                Ok(None) => Ok(()),
                Ok(Some(_)) => Err(e.with_step(NOT_ASKED)),
                Err(unknown) => Err(e.with_step(NOT_ASKED).with_step_naming(&unknown, |unknown| {
                    format!("whether the VM process still runs is unknown: {unknown}")
                })),
            };
        }
    };
    // What bounded the connect must not end the command.
    session.bound_by(Some(request));
    run_shutdown_command(guest, &session, &command)
}

/// Runs `guest`'s shutdown `command` over `session`, a connection to `machine`, as [`run_shutdown_command`] does, then
/// waits for the machine's end.
pub(crate) fn shut_down_by_command(
    guest: &dyn GuestOs,
    session: &SshSession,
    command: &Command,
    machine: &mut dyn Machine,
) -> Result<()> {
    // The boot bound ended the connect; it must not end the shutdown command.
    session.finish_boot();
    run_shutdown_command(guest, session, command)?;
    machine.await_end(None).map(drop)
}

/// Runs `guest`'s shutdown `command` over `session`. A command whose connection or time is lost after it reached the
/// guest, or that TERM or HUP ended without a core dump (how a guest going down ends its processes), has started the
/// shutdown. Another status than 0 is `unavailable`, naming the command and the status.
fn run_shutdown_command(guest: &dyn GuestOs, session: &SshSession, command: &Command) -> Result<()> {
    match run(guest, session, command) {
        Ok(output) if output.status == ExitStatus::Code(0) || is_going_down(&output.status) => Ok(()),
        Ok(output) => Err(Error::new(
            ErrorKind::Unavailable,
            format!(
                "the guest's shutdown command `{}` ended with {}: {}",
                command.argv.join(" "),
                output.status.describe(),
                output.stderr_lossy().trim()
            ),
        )),
        Err(e) if is_not_started(&e) => Err(e.with_step(NOT_ASKED)),
        Err(e) if e.kind() == ErrorKind::ConnectionLost => Ok(()),
        Err(e) => Err(e),
    }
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
    let session = connect(engine, &running.target, &running.record, None)?;
    Ok((running, session))
}

/// A new connection to `machine` at `target`. With `within` it is retried as a booting guest's is, until it succeeds,
/// the machine's process exits (`is_vm_exited`) or `within` passes, and the session keeps that bound. Without, it is a
/// single attempt, so a failure is final. (A guest that is still booting is `ready::reconnect_after_reset`'s.)
fn connect(
    engine: &Engine,
    target: &SshTarget,
    machine: &MachineRecord,
    within: Option<BootBound>,
) -> Result<SshSession> {
    SshSession::connect(
        target,
        Keepalive::STANDARD,
        engine.vm_exit(machine)?,
        within,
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
    running.machine.reset()?;
    // The connection to the old boot is no use to anyone now.
    drop(before);
    reconnect_after_reset(engine, &*guest, dir.name(), &running.target, &running.record, &old_id)
}
