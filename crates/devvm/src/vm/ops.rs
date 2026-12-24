//! Guest operations over an SSH session: what `Instance` and `Vm` share once each has a session to its guest.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::access::session::RETRY_PAUSE;
use crate::access::{
    Attempts, CommandLine, Deadline, ExecChannel, ExecEnd, Keepalive, RequestError, SshSession, SshTarget, WaitError,
    humanly, is_vm_exited,
};
use crate::backend::{
    AwaitEndOutcome, Backend, KillOutcome, MACOS_PROCESS_END_BOUND, Machine, MachineRecord, NOT_ASKED, RequestBounds,
    process_remains_text,
};
use crate::contain::VmProcess;
use crate::engine::Engine;
use crate::engine::keys::{Running, read_record, running_of, target_of};
use crate::engine::ready::{WAITING_FOR_SSH, read_boot_id, reconnect_after_reset};
use crate::exit::{ExitStatus, Output};
use crate::guest::{GuestOs, Shutdown};
use crate::instance::dir::{InstanceDir, OpExclusive, OpHeld};
use crate::instance::record::InstanceRecord;
use crate::progress::{Task, Total};
use crate::vm::warn_for;
use crate::{Command, Error, ErrorKind, Result, StopWait};

#[cfg(test)]
#[path = "ops_tests.rs"]
pub(crate) mod ops_tests;
#[cfg(test)]
#[path = "requested_tests.rs"]
mod requested_tests;
#[cfg(test)]
#[path = "stop_tests.rs"]
pub(crate) mod stop_tests;

pub(super) fn run(guest: &dyn GuestOs, session: &SshSession, cmd: &Command) -> Result<Output> {
    session.exec_collect(guest.command_line(cmd)?)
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
    match session.exec(guest.command_line(cmd)?, out, err)? {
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

/// Until when each phase of [`Instance::stop`](crate::Instance::stop) may go on once it holds the op lock: [`StopWait`]
/// resolved. D is one deadline, made here: the timeout from now, or the handshake bound for a stop that does not wait. The
/// timeout is both deadlines of `Within`; the shutdown of a build's VM has two ([`shut_down`]).
///
/// | phase | `Within` | `NoWait` | `Unbounded` |
/// |---|---|---|---|
/// | find: the end of a machine that no longer runs | `ended` | D | none |
/// | connect | `sent` | D, one attempt | the engine's boot bound |
/// | send: until the request is sent | `sent` | D | the deadline of connect |
/// | answer: the answer to the request | `ended` | D | none |
/// | end: the power-off | `ended` | one look | none |
///
/// How the request ended decides whether the end phase comes ([`after_request`]).
///
/// The wait for the op lock comes before these and has none. A kill comes after them, with a bound of its own
/// ([`Machine::kill`]).
pub(super) enum StopBounds {
    Within {
        sent: Deadline,
        ended: Deadline,
    },
    NoWait(Deadline),
    /// The deadline of connecting and sending.
    Unbounded(Deadline),
}

impl StopBounds {
    pub(super) fn start(engine: &Engine, wait: StopWait) -> Result<StopBounds> {
        match wait {
            StopWait::NoWait => Ok(StopBounds::NoWait(Deadline::start(
                Keepalive::STANDARD.handshake_bound()?,
            )?)),
            StopWait::Within(timeout) => match Deadline::start(timeout) {
                Ok(deadline) => Ok(StopBounds::within(deadline)),
                Err(_too_long) => StopBounds::start(engine, StopWait::Unbounded),
            },
            StopWait::Unbounded => Ok(StopBounds::Unbounded(Deadline::start(engine.boot_bound())?)),
        }
    }

    /// One deadline for every phase.
    pub(super) fn within(deadline: Deadline) -> StopBounds {
        StopBounds::Within {
            sent: deadline.clone(),
            ended: deadline,
        }
    }

    pub(super) fn find(&self) -> Option<Instant> {
        self.answer().map(|deadline| deadline.at())
    }

    /// A stop that does not wait for the guest does not wait for its SSH to come up either.
    fn connect(&self) -> Attempts {
        match self {
            StopBounds::NoWait(deadline) => Attempts::Once(deadline.clone()),
            StopBounds::Within { sent: deadline, .. } | StopBounds::Unbounded(deadline) => {
                Attempts::UntilUp(deadline.clone().into())
            }
        }
    }

    fn send(&self) -> &Deadline {
        match self {
            StopBounds::Within { sent: deadline, .. }
            | StopBounds::NoWait(deadline)
            | StopBounds::Unbounded(deadline) => deadline,
        }
    }

    fn answer(&self) -> Option<Deadline> {
        match self {
            StopBounds::Within { ended: deadline, .. } | StopBounds::NoWait(deadline) => Some(deadline.clone()),
            StopBounds::Unbounded(_) => None,
        }
    }
}

/// Who ends a machine.
#[derive(Clone, Copy)]
enum Stopper<'a> {
    /// [`Instance::stop`](crate::Instance::stop) of a machine of `backend`.
    Command {
        kill: bool,
        no_wait: bool,
        backend: &'a dyn Backend,
    },
    /// A build. It kills a VM that fails to shut down.
    Build,
}

impl Stopper<'_> {
    /// `error`, which names a process that remains, with what becomes of that process.
    fn naming_who_waits(self, error: Error) -> Error {
        match self {
            Stopper::Command { .. } => error.with_step(START_WAITS),
            Stopper::Build => error,
        }
    }
}

/// How [`stop`] or [`shut_down`] ended a machine, which no longer runs.
pub(super) enum StopOutcome {
    Ended,
    /// The stop fails with this error.
    Failed(Error),
}

pub(super) const POWERING_OFF: &str = "waiting for the guest to power off";

/// Stops `machine`, the machine of `dir`, within `bounds`, and with `kill` kills it when that fails. `None` is a guest
/// that was asked to shut down and not waited for. An error leaves the machine recorded: it still runs, or macOS's
/// process for it does. A VM that failed is cleaned up after with or without `kill`. Any failure names the serial log.
/// `found` is the machine's
/// [`shutdown_requested`](crate::instance::record::RecordedMachine::shutdown_requested), read under `op`.
#[allow(clippy::too_many_arguments, reason = "one caller, which has each of them")]
pub(super) fn stop(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    guest: &dyn GuestOs,
    backend: &dyn Backend,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
    found: bool,
    kill: bool,
) -> Result<Option<StopOutcome>> {
    let task = engine
        .progress()
        .task(format!("stopping {}", dir.name()), Total::Unknown);
    show_request(guest, &task);
    let request = request_shutdown(engine, dir, op, guest, machine, bounds, found);
    let warn = &mut warn_for(engine, dir);
    let Some(after) = after_request(request, found, bounds, kill, machine, &task, warn) else {
        task.finish();
        return Ok(None);
    };
    let no_wait = matches!(bounds, StopBounds::NoWait(_));
    let stopper = Stopper::Command { kill, no_wait, backend };
    let outcome = end(after, stopper, machine, &task)?;
    if let StopOutcome::Ended = outcome {
        task.finish();
    }
    Ok(Some(outcome))
}

/// How long the guest of a build's step gets to power off before its VM is killed: a failure bound for a guest that
/// hangs, past any healthy shutdown. A Windows guest that installs updates is the slowest: Windows gives its servicing
/// service (`TrustedInstaller`) an hour, and waits about 1.6 times that while the service reports progress. macOS's process
/// for the VM of a macOS guest has to be gone by then too.
const BUILD_SHUTDOWN_BOUND: Duration = Duration::from_secs(2 * 60 * 60);

/// Shuts down `machine`, the machine of `dir` and the VM of a build's step, as [`stop`] does with `kill`. The guest has
/// to be asked within the engine's boot bound and off within [`BUILD_SHUTDOWN_BOUND`], both from now. A request that was
/// refused or not sent is final: the step fails even if the VM has ended by itself, and a VM that still runs is killed at
/// once. After any other the guest may be going down, and gets its time.
///
/// The disk becomes a layer, so a VM that failed fails the step ([`Machine::await_end`]).
///
/// The record keeps no mark of the request: no `start` follows. `task` is the step's, which shows what is waited for.
pub(super) fn shut_down(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    task: &Task,
) -> Result<StopOutcome> {
    let ended = Deadline::start(BUILD_SHUTDOWN_BOUND)?;
    let bounds = StopBounds::Within {
        sent: Deadline::start(engine.boot_bound())?,
        ended: ended.clone(),
    };
    show_request(guest, task);
    let request = send_request(engine, dir, op, guest, machine, &bounds, None);
    let after = after_build_request(request, &bounds, &ended, machine, task);
    end(after, Stopper::Build, machine, task)
}

/// [`after_request`] for the VM of a build's step, whose `request` was given `bounds` and which is to be off by `ended`.
/// A guest that may have got the request gets that time. A request that the guest did not get is final, however the VM
/// ends: one that is gone may have crashed.
fn after_build_request(
    request: std::result::Result<(), RequestError>,
    bounds: &StopBounds,
    ended: &Deadline,
    machine: &mut dyn Machine,
    task: &Task,
) -> AfterRequest {
    let request = match request {
        Err(request @ (RequestError::Refused(_) | RequestError::NotSent(_))) => request,
        Ok(()) | Err(RequestError::Unanswered(_)) => {
            let lost = request.err().map(|request| Unconfirmed::of(request, bounds, true));
            return match await_power_off(ended, lost.as_ref(), machine, task) {
                AfterRequest::ProcessRemains { error, by_itself } => AfterRequest::ProcessRemains {
                    error: naming_unconfirmed(error, lost.as_ref()),
                    by_itself,
                },
                after => after,
            };
        }
    };
    let unconfirmed = Unconfirmed::of(request, bounds, false);
    let serial_log = machine.record().serial_log;
    match machine.await_end_by(Instant::now()) {
        Ok(AwaitEndOutcome::Ended) => {
            AfterRequest::EndedByItself(unconfirmed.into_error(&serial_log).with_step(BY_ITSELF))
        }
        Ok(AwaitEndOutcome::ProcessRemains) => {
            let by_itself = unconfirmed.into_error(&serial_log).with_step(BY_ITSELF);
            AfterRequest::ProcessRemains {
                error: naming_process(by_itself.clone(), &serial_log),
                by_itself: Some(by_itself),
            }
        }
        Ok(AwaitEndOutcome::Failed(failure)) => AfterRequest::VmFailed(naming_unconfirmed(failure, Some(&unconfirmed))),
        Ok(AwaitEndOutcome::StillRunning) => AfterRequest::Fails(unconfirmed.into_error(&serial_log)),
        Err(look) => AfterRequest::Fails(naming_look(unconfirmed.into_error(&serial_log), &look)),
    }
}

/// Shows in `task` what asking `guest` to shut down waits for.
fn show_request(guest: &dyn GuestOs, task: &Task) {
    if let Shutdown::Command(_) = guest.shutdown() {
        task.status(WAITING_FOR_SSH);
    }
}

/// What the error of a build says of a VM that ended without a kill and without a failure.
const BY_ITSELF: &str = "the VM ended by itself";

/// Ends `machine` as `stopper` does once its request has ended as `after` says, under the `task` of the caller, who
/// finishes it.
fn end(after: AfterRequest, stopper: Stopper<'_>, machine: &mut dyn Machine, task: &Task) -> Result<StopOutcome> {
    let serial_log = machine.record().serial_log;
    let (error, vm_failed) = match after {
        AfterRequest::Ended => return Ok(StopOutcome::Ended),
        AfterRequest::EndedByItself(error) => return Ok(StopOutcome::Failed(error)),
        AfterRequest::ProcessRemains { error, .. } => return Err(stopper.naming_who_waits(error)),
        AfterRequest::Fails(error) => (error.of_guest(&serial_log), false),
        AfterRequest::VmFailed(error) => (error.of_guest(&serial_log), true),
    };
    if let (Stopper::Command { kill: false, .. }, false) = (stopper, vm_failed) {
        return Err(match error.kind() {
            ErrorKind::TimedOut => error.with_step("the VM is still running, and --kill would end it"),
            _ => error,
        });
    }
    task.status(if vm_failed {
        "cleaning up after the VM"
    } else {
        "killing the VM"
    });
    let killed = machine.kill(Some(Instant::now() + MACOS_PROCESS_END_BOUND));
    if let (Stopper::Command { backend, .. }, true) = (stopper, vm_failed) {
        // This stop reports it, and the machine may stay recorded for the next command to find.
        drop(backend.take_failure(&machine.record()));
    }
    let killed = match killed {
        Ok(killed) => killed,
        Err(failed) if vm_failed => {
            return Err(error.with_step_naming(&failed, |failed| format!("cleaning up failed as well ({failed})")));
        }
        Err(failed) => {
            return Err(failed.with_step_naming(&error, |error| format!("the VM was to be killed because of {error}")));
        }
    };
    let error = match stopper {
        _ if vm_failed => error,
        Stopper::Command { no_wait: true, .. } if error.kind() != ErrorKind::TimedOut => {
            error.with_context(ErrorKind::TimedOut, "the VM was killed without waiting for the guest")
        }
        Stopper::Command { .. } | Stopper::Build => error.with_step("the VM was killed"),
    };
    match killed {
        KillOutcome::Ended => Ok(StopOutcome::Failed(error)),
        KillOutcome::ProcessRemains => Err(stopper.naming_who_waits(naming_process(error, &serial_log))),
    }
}

/// `error` of a VM that has ended, naming macOS's process for it, which still holds `serial_log`.
pub(super) fn naming_process(error: Error, serial_log: &Path) -> Error {
    let remains = process_remains_text(serial_log, error.serial_log());
    error.with_step(remains)
}

/// `outcome` once `machine`, the machine of `dir`, is no longer recorded. A failure is its error.
pub(super) fn retire(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    machine: &MachineRecord,
    outcome: StopOutcome,
) -> Result<StopOutcome> {
    let retired = dir.retire_machine(op, machine, engine.host(), &mut warn_for(engine, dir));
    match outcome {
        StopOutcome::Failed(error) => Err(match retired {
            Ok(()) => error,
            Err(e) => error.with_step_naming(&e, |e| format!("the machine is still recorded ({e})")),
        }),
        StopOutcome::Ended => retired.map(|()| outcome),
    }
}

/// What a stop, or a build's shutdown of a step's VM, does once its request to shut down has ended.
enum AfterRequest {
    /// It succeeds: the VM has ended.
    Ended,
    /// It fails with this error and kills nothing: the VM has ended without a failure, though the guest did not get the
    /// request. Only of a build, for which that is a failure.
    EndedByItself(Error),
    /// It fails with `error` and kills nothing: the VM has ended, and macOS's process for it has not. `by_itself` is what
    /// [`AfterRequest::EndedByItself`] would hold without that process, if the VM ended so.
    ProcessRemains { error: Error, by_itself: Option<Error> },
    /// It fails with this error, and with `kill` kills the VM first.
    Fails(Error),
    /// It fails with this error of a VM that failed ([`AwaitEndOutcome::Failed`]), and cleans up after it first.
    VmFailed(Error),
}

impl AfterRequest {
    /// [`AfterRequest::ProcessRemains`] of `machine`, whose guest was not found to have missed a build's request.
    fn process_remains(machine: &dyn Machine) -> AfterRequest {
        AfterRequest::ProcessRemains {
            error: process_remains_in_time(machine.serial_log()),
            by_itself: None,
        }
    }
}

/// What became of a request that the guest did not confirm, and the error that says so.
struct Unconfirmed {
    what: &'static str,
    error: Error,
}

impl Unconfirmed {
    /// `gets_time` says whether the guest is given the end phase of `bounds` all the same.
    fn of(request: RequestError, bounds: &StopBounds, gets_time: bool) -> Unconfirmed {
        match request {
            RequestError::Unanswered(e) => Unconfirmed {
                what: "the answer to the request to shut down was lost",
                error: e.into(),
            },
            RequestError::Refused(error) => Unconfirmed {
                what: "the request to shut down was refused",
                error,
            },
            RequestError::NotSent(e) => Unconfirmed {
                what: "the request to shut down could not be sent",
                error: match (e.map(|e| e.with_step(NOT_ASKED)), bounds) {
                    (WaitError::OutOfTime(e), StopBounds::Within { sent, .. }) if !gets_time => e.with_context(
                        ErrorKind::TimedOut,
                        format!("the guest did not shut down within {}", humanly(sent.limit())),
                    ),
                    (WaitError::OutOfTime(e) | WaitError::Failed(e), _) => e,
                },
            },
        }
    }

    /// The error of a guest whose serial log is `serial_log`.
    fn into_error(self, serial_log: &Path) -> Error {
        self.error.with_step(self.what).of_guest(serial_log)
    }
}

/// Waits for the end of `machine` once the `request` to its guest has ended, and says what the stop does then. `None`: it
/// succeeds, as the guest was asked and the stop does not wait for it.
///
/// A guest that an earlier stop asked (`found`), or that this request may have reached without a refusal, gets the end
/// phase of `bounds`. Any other gets one look, and then the stop fails with what became of the request.
fn after_request(
    request: std::result::Result<(), RequestError>,
    found: bool,
    bounds: &StopBounds,
    kill: bool,
    machine: &mut dyn Machine,
    task: &Task,
    warn: &mut dyn FnMut(String),
) -> Option<AfterRequest> {
    let gets_time = match &request {
        Ok(()) | Err(RequestError::Unanswered(_)) => true,
        Err(RequestError::Refused(_) | RequestError::NotSent(_)) => found,
    };
    let sent = !matches!(request, Err(RequestError::NotSent(_)));
    let unconfirmed = request.err().map(|request| Unconfirmed::of(request, bounds, gets_time));
    Some(match (bounds, gets_time) {
        (StopBounds::Within { ended, .. }, true) => await_power_off(ended, unconfirmed.as_ref(), machine, task),
        (StopBounds::Unbounded(_), true) => {
            // This wait may not end, and then no error names it.
            if let Some(Unconfirmed { what, error }) = &unconfirmed {
                warn(format!("{what} ({})", error.message()));
            }
            task.status(POWERING_OFF);
            await_end(machine, unconfirmed.as_ref())
        }
        (StopBounds::NoWait(_), _) | (StopBounds::Within { .. } | StopBounds::Unbounded(_), false) => {
            match (machine.await_end_by(Instant::now()), unconfirmed) {
                (Ok(AwaitEndOutcome::Ended), _) => AfterRequest::Ended,
                (Ok(AwaitEndOutcome::StillRunning), Some(unconfirmed)) => AfterRequest::Fails(unconfirmed.error),
                (Ok(AwaitEndOutcome::StillRunning), None) if kill => {
                    AfterRequest::Fails(Error::new(ErrorKind::TimedOut, "the guest was asked to shut down"))
                }
                (Ok(AwaitEndOutcome::StillRunning), None) => return None,
                // The VM ended without this stop, as one that is found ended does.
                (Ok(AwaitEndOutcome::ProcessRemains), _) if !(sent && gets_time) => {
                    await_process_end(machine, bounds.find())
                }
                (Ok(AwaitEndOutcome::ProcessRemains), _) if kill => AfterRequest::process_remains(machine),
                (Ok(AwaitEndOutcome::ProcessRemains), _) => return None,
                (Ok(AwaitEndOutcome::Failed(e)), unconfirmed) => {
                    AfterRequest::VmFailed(naming_unconfirmed(e, unconfirmed.as_ref()))
                }
                (Err(look), Some(unconfirmed)) => AfterRequest::Fails(naming_look(unconfirmed.error, &look)),
                (Err(e), None) => AfterRequest::Fails(e),
            }
        }
    })
}

/// Waits until `deadline` for the guest of `machine`, which may have been asked, to power off. `unconfirmed` is what
/// became of a request that it did not confirm.
fn await_power_off(
    deadline: &Deadline,
    unconfirmed: Option<&Unconfirmed>,
    machine: &mut dyn Machine,
    task: &Task,
) -> AfterRequest {
    task.status(POWERING_OFF);
    match machine.await_end_by(deadline.at()) {
        Ok(AwaitEndOutcome::Ended) => AfterRequest::Ended,
        Ok(AwaitEndOutcome::StillRunning) => {
            let text = format!("the guest did not power off within {}", humanly(deadline.limit()));
            let error = Error::new(ErrorKind::TimedOut, text).with_serial_log(machine.serial_log());
            AfterRequest::Fails(naming_unconfirmed(error, unconfirmed))
        }
        Ok(AwaitEndOutcome::ProcessRemains) => AfterRequest::process_remains(machine),
        Ok(AwaitEndOutcome::Failed(failure)) => AfterRequest::VmFailed(naming_unconfirmed(failure, unconfirmed)),
        Err(e) => AfterRequest::Fails(naming_unconfirmed(e, unconfirmed)),
    }
}

/// Waits for the end of `machine` without a limit, else as [`await_power_off`] does.
fn await_end(machine: &mut dyn Machine, unconfirmed: Option<&Unconfirmed>) -> AfterRequest {
    match machine.await_end() {
        Ok(()) => AfterRequest::Ended,
        // `await_end`'s error may be the VM's or the wait's; only `await_end_by` tells them apart.
        Err(error) => match machine.await_end_by(Instant::now()) {
            Ok(AwaitEndOutcome::Failed(failure)) => AfterRequest::VmFailed(naming_unconfirmed(failure, unconfirmed)),
            Ok(AwaitEndOutcome::Ended | AwaitEndOutcome::StillRunning | AwaitEndOutcome::ProcessRemains) => {
                AfterRequest::Fails(naming_unconfirmed(error, unconfirmed))
            }
            Err(look) => AfterRequest::Fails(naming_look(naming_unconfirmed(error, unconfirmed), &look)),
        },
    }
}

/// `error`, naming the failed `look` whether the VM has ended.
fn naming_look(error: Error, look: &Error) -> Error {
    error.with_step_naming(look, |look| format!("looking whether the VM has ended failed ({look})"))
}

/// Waits until `deadline` (`None` is no limit) for macOS's process for the VM of `machine`, which has ended.
fn await_process_end(machine: &mut dyn Machine, deadline: Option<Instant>) -> AfterRequest {
    let Some(deadline) = deadline else {
        return await_end(machine, None);
    };
    match machine.await_end_by(deadline) {
        Ok(AwaitEndOutcome::Ended) => AfterRequest::Ended,
        Ok(AwaitEndOutcome::ProcessRemains | AwaitEndOutcome::StillRunning) => AfterRequest::process_remains(machine),
        Ok(AwaitEndOutcome::Failed(failure)) => AfterRequest::VmFailed(failure),
        Err(e) => AfterRequest::Fails(e),
    }
}

/// `error`, met while the VM's end was awaited, naming what became of the request.
fn naming_unconfirmed(error: Error, unconfirmed: Option<&Unconfirmed>) -> Error {
    match unconfirmed {
        Some(Unconfirmed { what, error: why }) => error.with_step_naming(why, |why| format!("{what} ({why})")),
        None => error,
    }
}

/// What becomes of a process that [`process_remains_text`] names.
pub(super) const START_WAITS: &str = "the next `start` waits for it";

/// The `timed-out` error for a VM that has ended while macOS's process for it has not. What becomes of the process is the
/// caller's to say ([`START_WAITS`]).
pub(super) fn process_remains_in_time(serial_log: &Path) -> Error {
    Error::new(ErrorKind::TimedOut, process_remains_text(serial_log, Some(serial_log))).with_serial_log(serial_log)
}

/// Keeps [`shutdown_requested`](crate::instance::record::RecordedMachine::shutdown_requested), by the field's contract,
/// while the guest is asked to shut down. A write that fails is a warning, each given once, and the request goes on.
struct Mark<'a> {
    dir: &'a InstanceDir,
    op: &'a OpExclusive,
    warn: &'a mut dyn FnMut(String),
    /// The mark when the stop began.
    found: bool,
    /// The mark the record holds.
    recorded: bool,
    /// Whether an attempt is under way or ended without saying that it sent nothing.
    open: bool,
    warned: Vec<Unwritten>,
}

/// Which write of a [`Mark`] failed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unwritten {
    BeforeSend,
    Asked,
    NotAsked,
}

impl Mark<'_> {
    fn before_send(&mut self) {
        self.open = true;
        self.write(true, Unwritten::BeforeSend);
    }

    /// The guest was not asked, or refused.
    fn not_asked(&mut self) {
        self.open = false;
        self.write(self.found, Unwritten::NotAsked);
    }

    /// Leaves the mark that the end of the request asks for.
    fn settle(&mut self, asked: &std::result::Result<(), RequestError>) {
        match asked {
            Ok(()) | Err(RequestError::Unanswered(_)) if self.open => self.write(true, Unwritten::Asked),
            _ => self.not_asked(),
        }
    }

    fn write(&mut self, requested: bool, unwritten: Unwritten) {
        if self.recorded == requested {
            return;
        }
        match self.dir.set_shutdown_requested(self.op, requested) {
            Ok(()) => self.recorded = requested,
            Err(e) if !self.warned.contains(&unwritten) => {
                self.warned.push(unwritten);
                let e = e.message();
                (self.warn)(match unwritten {
                    Unwritten::BeforeSend => format!(
                        "cannot record that the guest is asked to shut down ({e}); a `start` after an interrupted \
                         `stop` will not wait for the power-off"
                    ),
                    Unwritten::Asked => {
                        format!(
                            "cannot record that the guest was asked to shut down ({e}); `start` will not wait for the \
                             power-off"
                        )
                    }
                    Unwritten::NotAsked => format!(
                        "cannot record that the guest was not asked to shut down ({e}); `start` may wait for a \
                         power-off that does not come"
                    ),
                });
            }
            Err(_) => {}
        }
    }
}

/// Asks the guest of `machine`, the machine of `dir`, to shut down, as `guest` is ([`GuestOs::shutdown`]): by the power
/// button, or by the guest's own command, run over a new connection. `Ok` once the request was sent and answered, or the
/// time for the answer ran out. A machine whose process has exited needs no asking. `found` is the machine's mark in the
/// record; [`Mark`] says what the record holds during and after the request.
fn request_shutdown(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
    found: bool,
) -> std::result::Result<(), RequestError> {
    let mut warn = warn_for(engine, dir);
    let mut mark = Mark {
        dir,
        op,
        warn: &mut warn,
        found,
        recorded: found,
        open: false,
        warned: Vec::new(),
    };
    let asked = send_request(engine, dir, op, guest, machine, bounds, Some(&mut mark));
    mark.settle(&asked);
    asked
}

/// Sends the request of [`request_shutdown`], keeping `mark` for each attempt; how the last one ends is the caller's to
/// settle. A build keeps none.
///
/// A session that fails before the command is sent is tried again as a failed connect is, until the bound of connecting
/// passes: a guest that is going down may still accept connections. Neither a pause nor an attempt starts after that.
fn send_request(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
    mut mark: Option<&mut Mark<'_>>,
) -> std::result::Result<(), RequestError> {
    let command = match guest.shutdown() {
        Shutdown::PowerButton => {
            let bounds = RequestBounds {
                sent: Some(bounds.send().at()),
                answered: bounds.answer().map(|deadline| deadline.at()),
            };
            return machine.request_shutdown(bounds, &mut || {
                if let Some(mark) = &mut mark {
                    mark.before_send();
                }
            });
        }
        Shutdown::Command(command) => command,
    };
    let mut lost: Option<Error> = None;
    let not_sent = |e: WaitError, lost: Option<&Error>| {
        RequestError::NotSent(match lost {
            Some(lost) => e.map(|e| {
                e.with_step_naming(lost, |lost| {
                    format!("the last session could not send the request ({lost})")
                })
            }),
            None => e,
        })
    };
    loop {
        let connected =
            connect_unless_gone(engine, dir, op, machine, bounds.connect()).map_err(|e| not_sent(e, lost.as_ref()))?;
        let Some(session) = connected else {
            return Ok(());
        };
        session.set_deadline(Some(bounds.send().clone()));
        let line = guest
            .command_line(&command)
            .map_err(|e| not_sent(e.into(), lost.as_ref()))?;
        let asked = session.open_exec(line.clone()).and_then(|channel| {
            if let Some(mark) = &mut mark {
                mark.before_send();
            }
            run_shutdown_command(channel, &line, bounds.answer())
        });
        match silence_is_going_down(asked) {
            Err(RequestError::NotSent(WaitError::Failed(e))) if !matches!(bounds, StopBounds::NoWait(_)) => {
                if let Some(mark) = &mut mark {
                    mark.not_asked();
                }
                lost = Some(e);
            }
            Err(RequestError::NotSent(e)) => return Err(not_sent(e, lost.as_ref())),
            asked => return asked,
        }
        let left = bounds
            .connect()
            .deadline()
            .at()
            .saturating_duration_since(Instant::now());
        std::thread::sleep(RETRY_PAUSE.min(left));
    }
}

/// A new connection to `machine`, the machine of `dir`, by `attempts`; `None` when the machine's process has exited.
fn connect_unless_gone(
    engine: &Engine,
    dir: &InstanceDir,
    op: &impl OpHeld,
    machine: &dyn Machine,
    attempts: Attempts,
) -> std::result::Result<Option<SshSession>, WaitError> {
    let record = machine.record();
    let connect = |target: SshTarget| {
        SshSession::connect_by(
            &target,
            Keepalive::STANDARD,
            engine.vm_exit(&record)?,
            attempts,
            engine.progress().as_ref(),
        )
    };
    match target_of(engine, dir, &record, op)
        .map_err(WaitError::Failed)
        .and_then(connect)
    {
        Ok(session) => Ok(Some(session)),
        Err(WaitError::Failed(e)) if is_vm_exited(&e) => Ok(None),
        // An error the watcher did not mark (no watch, no target): a process seen gone is gone.
        Err(e) => match VmProcess::attach(&record.process) {
            Ok(None) => Ok(None),
            Ok(Some(_)) => Err(e),
            Err(unknown) => Err(e.map(|e| {
                e.with_step_naming(&unknown, |unknown| {
                    format!("whether the VM process still runs is unknown: {unknown}")
                })
            })),
        },
    }
}

/// Shuts down `machine`, the VM of a build's step, by running `guest`'s shutdown `command` over `session`, a connection to
/// it: within `boot_bound` the command is sent, and within [`BUILD_SHUTDOWN_BOUND`] the guest is off, both from now, as
/// in [`shut_down`]. macOS's process for a VM that has ended is waited for until then too; one that remains is no failure
/// and is not named.
///
/// The caller kills the machine in every case: after an error its VM may still run, and after `Ok` the kill says whether
/// macOS's process remains.
pub(crate) fn shut_down_by_command(
    guest: &dyn GuestOs,
    session: &SshSession,
    command: &Command,
    machine: &mut dyn Machine,
    boot_bound: Duration,
    task: &Task,
) -> Result<()> {
    let sent = Deadline::start(boot_bound)?;
    let ended = Deadline::start(BUILD_SHUTDOWN_BOUND)?;
    shut_down_over(guest, session, command, machine, sent, ended, task)
}

/// [`shut_down_by_command`] with the command `sent` and the guest off by `ended`.
fn shut_down_over(
    guest: &dyn GuestOs,
    session: &SshSession,
    command: &Command,
    machine: &mut dyn Machine,
    sent: Deadline,
    ended: Deadline,
    task: &Task,
) -> Result<()> {
    // In place of the connect's, which must not end the shutdown command.
    session.set_deadline(Some(sent.clone()));
    let command = guest.command_line(command)?;
    let asked = session
        .open_exec(command.clone())
        .and_then(|channel| run_shutdown_command(channel, &command, Some(ended.clone())));
    let bounds = StopBounds::Within {
        sent,
        ended: ended.clone(),
    };
    match after_build_request(silence_is_going_down(asked), &bounds, &ended, machine, task) {
        AfterRequest::Ended | AfterRequest::ProcessRemains { by_itself: None, .. } => Ok(()),
        AfterRequest::EndedByItself(error)
        | AfterRequest::ProcessRemains {
            by_itself: Some(error), ..
        }
        | AfterRequest::Fails(error)
        | AfterRequest::VmFailed(error) => Err(error.of_guest(machine.serial_log())),
    }
}

/// Runs a guest's shutdown `command` over `channel`, opened for it. The session's deadline covers
/// sending it; `answer` covers its status, and `None` is no limit. A command that TERM or HUP ended without a core dump
/// (how a guest going down ends its processes) has started the shutdown. Another status than 0 is a refusal:
/// `unavailable`, naming the command and the status.
fn run_shutdown_command(
    channel: ExecChannel,
    command: &CommandLine,
    answer: Option<Deadline>,
) -> std::result::Result<(), RequestError> {
    match channel.collect_answered_by(answer) {
        Ok(output) if output.status == ExitStatus::Code(0) || is_going_down(&output.status) => Ok(()),
        Ok(output) => Err(RequestError::Refused(Error::new(
            ErrorKind::Unavailable,
            format!(
                "the guest's shutdown command `{command}` ended with {}: {}",
                output.status.describe(),
                output.stderr_lossy().trim()
            ),
        ))),
        Err(e) => Err(e),
    }
}

/// A shutdown command whose connection or time was lost after it was sent, or whose VM has ended, has started the
/// shutdown.
fn silence_is_going_down(asked: std::result::Result<(), RequestError>) -> std::result::Result<(), RequestError> {
    match asked {
        Err(RequestError::Unanswered(e)) if e.is_silence() => Ok(()),
        asked => asked,
    }
}

/// Whether `status` is a signal a guest sends its processes as it goes down. A crash (another signal, a core dump) is
/// not.
fn is_going_down(status: &ExitStatus) -> bool {
    matches!(status, ExitStatus::Signal { name, core_dumped: false } if name == "TERM" || name == "HUP")
}

/// The machine of `dir`, named by its `record` (read under `op`), and a new connection to it ([`connect_once`]).
pub(super) fn reach(
    engine: &Engine,
    dir: &InstanceDir,
    record: &InstanceRecord,
    op: &impl OpHeld,
) -> Result<(Running, SshSession)> {
    let running = running_of(engine, dir, record, op)?;
    let session = connect_once(engine, &running)?;
    Ok((running, session))
}

/// A new connection to `running`, whose guest should be up; the exit of its machine's process ends it. (A guest that is
/// still booting is `ready::reconnect_after_reset`'s.)
fn connect_once(engine: &Engine, running: &Running) -> Result<SshSession> {
    SshSession::connect(
        &running.target,
        Keepalive::STANDARD,
        engine.vm_exit(&running.record)?,
        None,
        engine.progress().as_ref(),
    )
}

/// Resets the running guest of `dir` in place and returns the session to the new boot, once the guest has booted and
/// is ready. The new boot is the one whose boot id differs from the old one's, read on a connection of its own. The
/// caller holds the exclusive op lock. A failure after the reset leaves the machine running.
///
/// A guest that a `stop` asked to shut down is `unavailable`, and nothing is reset: a press of the power button that it
/// has not read would reach the new boot. QEMU 11.1.2 keeps one over a reset of its arm64 machine.
///
/// `boot_failed` makes the error of a failed wait for the new boot.
pub(super) fn reboot(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    boot_failed: BootFailed,
) -> Result<SshSession> {
    let record = read_record(engine, dir, op)?;
    let guest = engine.guests().os(record.guest)?;
    let mut running = running_of(engine, dir, &record, op)?;
    if record
        .machine
        .as_ref()
        .is_some_and(|machine| machine.shutdown_requested)
    {
        let name = dir.name();
        return Err(Error::new(
            ErrorKind::Unavailable,
            format!(
                "the guest was asked to shut down and cannot be rebooted; `devvm start {name}` waits for it to power off \
                 and boots it"
            ),
        ));
    }
    let before = connect_once(engine, &running)?;
    let old_id = read_boot_id(&*guest, &before)?.into_id()?;
    running.machine.reset()?;
    // The connection to the old boot is no use to anyone now.
    drop(before);
    reconnect_after_reset(engine, &*guest, dir.name(), &running.target, &running.record, &old_id)
        .map_err(|e| boot_failed(e, &running.target.serial_log))
}

/// Makes the error of a failed boot wait from the wait's own and the path of the serial log, under the op lock.
pub(super) type BootFailed = fn(Error, &Path) -> Error;

/// The [`BootFailed`] of an [`Instance`](crate::Instance): the error ends with the end of the serial log.
pub(super) fn quoting_the_serial_log(error: Error, serial_log: &Path) -> Error {
    error.with_log_tail("the serial log", serial_log)
}

/// The [`BootFailed`] of a [`Vm`](crate::Vm), which quotes the log in every error about its guest.
pub(super) fn left_to_the_vm(error: Error, _serial_log: &Path) -> Error {
    error
}
