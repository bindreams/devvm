//! Guest operations over an SSH session: what `Instance` and `Vm` share once each has a session to its guest.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::access::{
    Attempts, BootBound, ExecEnd, Keepalive, SshSession, SshTarget, humanly, is_bound_passed, is_not_started,
    is_vm_exited,
};
use crate::backend::{
    AwaitEndOutcome, Machine, MachineRecord, NOT_ASKED, RequestBounds, is_process_remains, process_remains_text,
};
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
#[cfg(test)]
#[path = "stop_tests.rs"]
mod stop_tests;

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
/// its process has exited, however long the guest takes. Only connecting to a guest that is shut down by a command has a
/// bound, the engine's boot bound. A guest that cannot be asked is the error, and the machine is left running.
pub(super) fn shut_down(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
) -> Result<()> {
    match guest.shutdown() {
        Shutdown::PowerButton => machine.request_shutdown(RequestBounds::NONE)?,
        Shutdown::Command(command) => {
            let attempts = Attempts::UntilUp(BootBound::start(engine.boot_bound())?);
            if let Some(session) = connect_unless_gone(engine, dir, op, machine, attempts)? {
                return shut_down_by_command(guest, &session, &command, machine);
            }
        }
    }
    machine.await_end(None).map(drop)
}

/// Until when each phase of [`Instance::stop`](crate::Instance::stop) may go on once it holds the op lock. D is one
/// deadline, made here: the timeout from now, or the handshake bound for a timeout of zero.
///
/// | phase | `--timeout T` | `--timeout 0` | `--no-timeout` |
/// |---|---|---|---|
/// | `find`: the end of a machine that no longer runs | D | D | none |
/// | `send`: connecting, until the request is sent | D | D | the engine's boot bound |
/// | `answer`: the answer to the request | D | D | none |
/// | `end`: the power-off | D | one look | none |
///
/// The wait for the op lock comes before these and has none. A kill comes after them, with bounds of its own
/// ([`Machine::kill`]).
pub(super) struct StopBounds {
    find: BootBound,
    send: BootBound,
    answer: BootBound,
    end: BootBound,
    kind: StopBoundsKind,
}

/// Which column of [`StopBounds`] it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopBoundsKind {
    Timeout,
    NoWait,
    NoTimeout,
}

impl StopBounds {
    pub(super) fn start(engine: &Engine, options: &StopOptions) -> Result<StopBounds> {
        let all = |bound, end, kind| StopBounds {
            find: bound,
            send: bound,
            answer: bound,
            end,
            kind,
        };
        if options.timeout == Some(Duration::ZERO) {
            let handshake = BootBound::start(Keepalive::STANDARD.handshake_bound()?)?;
            return Ok(all(
                handshake,
                BootBound::start(Duration::ZERO)?,
                StopBoundsKind::NoWait,
            ));
        }
        // A timeout too long for the clock is none.
        if let Some(timeout) = options.timeout.and_then(|timeout| BootBound::start(timeout).ok()) {
            return Ok(all(timeout, timeout, StopBoundsKind::Timeout));
        }
        Ok(StopBounds {
            send: BootBound::start(engine.boot_bound())?,
            ..all(BootBound::UNLIMITED, BootBound::UNLIMITED, StopBoundsKind::NoTimeout)
        })
    }

    pub(super) fn find(&self) -> Option<Instant> {
        self.find.deadline()
    }
}

/// How [`stop`] went.
pub(super) enum StopOutcome {
    Ended,
    /// The guest was asked to shut down and not waited for.
    Requested,
    /// The machine was killed; what the stop reports.
    Killed(Error),
}

/// Stops `machine`, the machine of `dir`, within `bounds`, and with `kill` kills it when that fails. An error leaves the
/// machine recorded: it still runs, or macOS's process for it does.
pub(super) fn stop(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
    kill: bool,
) -> Result<StopOutcome> {
    let task = engine
        .progress()
        .task(format!("stopping {}", dir.name()), Total::Unknown);
    if let Shutdown::Command(_) = guest.shutdown() {
        task.status(WAITING_FOR_SSH);
    }
    let no_wait = bounds.kind == StopBoundsKind::NoWait;
    let serial_log = machine.record().serial_log;
    let ended = match request_shutdown(engine, dir, op, guest, machine, bounds) {
        Ok(()) => {
            if !no_wait {
                task.status("waiting for the guest to power off");
            }
            machine.await_end(bounds.end.deadline())
        }
        Err(RequestError::NotAsked(e)) => Err(e.with_step(NOT_ASKED)),
        Err(RequestError::Refused(e)) => Err(e),
    };
    let limit = humanly(bounds.end.limit());
    let error = match ended {
        Ok(AwaitEndOutcome::Ended) => {
            task.finish();
            return Ok(StopOutcome::Ended);
        }
        Ok(AwaitEndOutcome::StillRunning | AwaitEndOutcome::ProcessRemains) if no_wait && !kill => {
            task.finish();
            return Ok(StopOutcome::Requested);
        }
        Ok(AwaitEndOutcome::ProcessRemains) => return Err(process_remains_in_time(&serial_log)),
        Ok(AwaitEndOutcome::StillRunning) => {
            let text = if no_wait {
                "the guest was asked to shut down".to_owned()
            } else {
                format!("the guest did not power off within {limit}")
            };
            Error::new(ErrorKind::TimedOut, text).with_serial_log(&serial_log)
        }
        Err(e) if bounds.kind == StopBoundsKind::Timeout && is_bound_passed(&e) => e.with_context(
            ErrorKind::TimedOut,
            format!("the guest did not shut down within {limit}"),
        ),
        Err(e) => e,
    };
    if !kill {
        return Err(match error.kind() {
            ErrorKind::TimedOut => error.with_step("the VM is still running, and --kill would end it"),
            _ => error,
        });
    }
    task.status("killing the VM");
    let killed = machine.kill();
    if let Err(failed) = &killed
        && !is_process_remains(failed)
    {
        return Err(failed
            .clone()
            .with_step_naming(&error, |error| format!("the VM was to be killed because of {error}")));
    }
    let error = if no_wait && error.kind() != ErrorKind::TimedOut {
        error.with_context(ErrorKind::TimedOut, "the VM was killed without waiting for the guest")
    } else {
        error.with_step("the VM was killed")
    };
    match killed {
        Ok(()) => Ok(StopOutcome::Killed(error)),
        Err(_) => Err(error
            .with_step(process_remains_text(&serial_log))
            .with_step(START_WAITS)),
    }
}

/// What becomes of a process that [`process_remains_text`] names.
const START_WAITS: &str = "the next `start` waits for it";

/// The error of a stop whose time ran out when the VM had ended and macOS's process for it had not.
pub(super) fn process_remains_in_time(serial_log: &Path) -> Error {
    Error::new(ErrorKind::TimedOut, process_remains_text(serial_log)).with_step(START_WAITS)
}

/// Why [`request_shutdown`] failed. The machine is left running.
enum RequestError {
    /// Nothing of the request reached the guest.
    NotAsked(Error),
    /// The request was sent, and its answer is a failure.
    Refused(Error),
}

/// Asks the guest of `machine`, the machine of `dir`, to shut down, as `guest` is ([`GuestOs::shutdown`]): by the power
/// button, or by the guest's own command, run over a new connection. `Ok` once the request was sent and answered, or the
/// time for the answer ran out. A machine whose process has exited needs no asking.
fn request_shutdown(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
) -> std::result::Result<(), RequestError> {
    let failed = |e: Error| {
        if is_not_started(&e) {
            RequestError::NotAsked(e)
        } else {
            RequestError::Refused(e)
        }
    };
    let command = match guest.shutdown() {
        Shutdown::PowerButton => {
            return machine
                .request_shutdown(RequestBounds {
                    sent: bounds.send.deadline(),
                    answered: bounds.answer.deadline(),
                })
                .map_err(failed);
        }
        Shutdown::Command(command) => command,
    };
    // A stop that does not wait for the guest does not wait for its SSH to come up either.
    let attempts = match bounds.kind {
        StopBoundsKind::NoWait => Attempts::Once(bounds.send),
        StopBoundsKind::Timeout | StopBoundsKind::NoTimeout => Attempts::UntilUp(bounds.send),
    };
    let connected = connect_unless_gone(engine, dir, op, machine, attempts).map_err(RequestError::NotAsked)?;
    let Some(session) = connected else {
        return Ok(());
    };
    session.bound_by(Some(bounds.send));
    run_shutdown_command(guest, &session, &command, bounds.answer).map_err(failed)
}

/// A new connection to `machine`, the machine of `dir`, by `attempts`; `None` when the machine's process has exited.
fn connect_unless_gone(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    machine: &dyn Machine,
    attempts: Attempts,
) -> Result<Option<SshSession>> {
    let record = machine.record();
    match target_of(engine, dir, &record, op).and_then(|target| connect(engine, &target, &record, attempts)) {
        Ok(session) => Ok(Some(session)),
        Err(e) if is_vm_exited(&e) => Ok(None),
        // An error the watcher did not mark (no watch, no target): a process seen gone is gone.
        Err(e) => match VmProcess::attach(&record.process) {
            Ok(None) => Ok(None),
            Ok(Some(_)) => Err(e),
            Err(unknown) => Err(e.with_step_naming(&unknown, |unknown| {
                format!("whether the VM process still runs is unknown: {unknown}")
            })),
        },
    }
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
    run_shutdown_command(guest, session, command, BootBound::UNLIMITED)?;
    machine.await_end(None).map(drop)
}

/// Runs `guest`'s shutdown `command` over `session`, whose bound covers sending it; `answer` covers its status. A command
/// whose connection or time is lost after it was sent, or that TERM or HUP ended without a core dump (how a guest going
/// down ends its processes), has started the shutdown. Another status than 0 is `unavailable`, naming the command and
/// the status.
fn run_shutdown_command(guest: &dyn GuestOs, session: &SshSession, command: &Command, answer: BootBound) -> Result<()> {
    match session.exec_collect_answered_by(&guest.wrap(command)?, answer) {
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
        Err(e) if e.kind() == ErrorKind::ConnectionLost && !is_not_started(&e) => Ok(()),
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
    let attempts = Attempts::once(Keepalive::STANDARD)?;
    let session = connect(engine, &running.target, &running.record, attempts)?;
    Ok((running, session))
}

/// A new connection to `machine` at `target`, by `attempts`; the exit of the machine's process ends it (`is_vm_exited`).
/// (A guest that is still booting is `ready::reconnect_after_reset`'s.)
fn connect(engine: &Engine, target: &SshTarget, machine: &MachineRecord, attempts: Attempts) -> Result<SshSession> {
    SshSession::connect_by(
        target,
        Keepalive::STANDARD,
        engine.vm_exit(machine)?,
        attempts,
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
