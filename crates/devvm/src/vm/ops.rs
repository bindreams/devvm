//! Guest operations over an SSH session: what `Instance` and `Vm` share once each has a session to its guest.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::access::session::RETRY_PAUSE;
use crate::access::{
    Attempts, CommandLine, Deadline, ExecChannel, ExecEnd, Keepalive, RequestError, SshSession, SshTarget, WaitError,
    humanly, is_vm_exited,
};
use crate::backend::{
    AwaitEndOutcome, KillOutcome, MACOS_PROCESS_END_BOUND, Machine, NOT_ASKED, RequestBounds, process_remains_text,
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
mod stop_tests;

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

/// Ends `machine`, the machine of `dir`, gracefully, as `guest` is shut down ([`GuestOs::shutdown`]), and returns once
/// its process has exited, however long the guest takes: a stop within [`StopBounds::of_build`]. A guest that cannot be
/// asked is the error, and the machine is left running. Any failure names the serial log.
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
    let bounds = StopBounds::of_build(engine)?;
    send_request(engine, dir, op, guest, machine, &bounds, None)?;
    machine.await_end()
}

/// Until when each phase of [`Instance::stop`](crate::Instance::stop) may go on once it holds the op lock: [`StopWait`]
/// resolved. D is one deadline, made here: the timeout from now, or the handshake bound for a stop that does not wait.
///
/// | phase | `Within` | `NoWait` | `Unbounded` |
/// |---|---|---|---|
/// | find: the end of a machine that no longer runs | D | D | none |
/// | connect | D | D, one attempt | the engine's boot bound |
/// | send: until the request is sent | D | D | `send` |
/// | answer: the answer to the request | D | D | none |
/// | end: the power-off | D | one look | none |
///
/// How the request ended decides whether the end phase comes ([`after_request`]). A build has none after a request that
/// failed: it ends with that error.
///
/// The wait for the op lock comes before these and has none. A kill comes after them, with a bound of its own
/// ([`Machine::kill`]).
pub(super) enum StopBounds {
    Within(Deadline),
    NoWait(Deadline),
    Unbounded {
        connect: Deadline,
        /// `connect` for a stop, and `None` for a build.
        send: Option<Deadline>,
    },
}

impl StopBounds {
    pub(super) fn start(engine: &Engine, wait: StopWait) -> Result<StopBounds> {
        match wait {
            StopWait::NoWait => Ok(StopBounds::NoWait(Deadline::start(
                Keepalive::STANDARD.handshake_bound()?,
            )?)),
            StopWait::Within(timeout) => match Deadline::start(timeout) {
                Ok(deadline) => Ok(StopBounds::Within(deadline)),
                Err(_too_long) => StopBounds::start(engine, StopWait::Unbounded),
            },
            StopWait::Unbounded => {
                let connect = Deadline::start(engine.boot_bound())?;
                Ok(StopBounds::Unbounded {
                    send: Some(connect.clone()),
                    connect,
                })
            }
        }
    }

    /// The bounds of a guest that a build shuts down: only connecting to it has one.
    fn of_build(engine: &Engine) -> Result<StopBounds> {
        Ok(StopBounds::Unbounded {
            connect: Deadline::start(engine.boot_bound())?,
            send: None,
        })
    }

    pub(super) fn find(&self) -> Option<Instant> {
        self.answer().map(|deadline| deadline.at())
    }

    /// A stop that does not wait for the guest does not wait for its SSH to come up either.
    fn connect(&self) -> Attempts {
        match self {
            StopBounds::NoWait(deadline) => Attempts::Once(deadline.clone()),
            StopBounds::Within(deadline) | StopBounds::Unbounded { connect: deadline, .. } => {
                Attempts::UntilUp(deadline.clone().into())
            }
        }
    }

    fn send(&self) -> Option<Deadline> {
        match self {
            StopBounds::Within(deadline) | StopBounds::NoWait(deadline) => Some(deadline.clone()),
            StopBounds::Unbounded { send, .. } => send.clone(),
        }
    }

    fn answer(&self) -> Option<Deadline> {
        match self {
            StopBounds::Within(deadline) | StopBounds::NoWait(deadline) => Some(deadline.clone()),
            StopBounds::Unbounded { .. } => None,
        }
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

pub(super) const POWERING_OFF: &str = "waiting for the guest to power off";

/// Stops `machine`, the machine of `dir`, within `bounds`, and with `kill` kills it when that fails. An error leaves the
/// machine recorded: it still runs, or macOS's process for it does. Any failure names the serial log. `found` is its
/// [`shutdown_requested`](crate::instance::record::RecordedMachine::shutdown_requested), read under `op`.
#[allow(clippy::too_many_arguments, reason = "one caller, which has each of them")]
pub(super) fn stop(
    engine: &Engine,
    dir: &InstanceDir,
    op: &OpExclusive,
    guest: &dyn GuestOs,
    machine: &mut dyn Machine,
    bounds: &StopBounds,
    found: bool,
    kill: bool,
) -> Result<StopOutcome> {
    let task = engine
        .progress()
        .task(format!("stopping {}", dir.name()), Total::Unknown);
    if let Shutdown::Command(_) = guest.shutdown() {
        task.status(WAITING_FOR_SSH);
    }
    let no_wait = matches!(bounds, StopBounds::NoWait(_));
    let serial_log = machine.record().serial_log;
    let request = request_shutdown(engine, dir, op, guest, machine, bounds, found);
    let warn = &mut warn_for(engine, dir);
    let error = match after_request(request, found, bounds, kill, machine, &task, warn) {
        AfterRequest::Ended => {
            task.finish();
            return Ok(StopOutcome::Ended);
        }
        AfterRequest::Requested => {
            task.finish();
            return Ok(StopOutcome::Requested);
        }
        AfterRequest::ProcessRemains => return Err(process_remains_in_time(&serial_log)),
        AfterRequest::Fails(error) => error.of_guest(&serial_log),
    };
    if !kill {
        return Err(match error.kind() {
            ErrorKind::TimedOut => error.with_step("the VM is still running, and --kill would end it"),
            _ => error,
        });
    }
    task.status("killing the VM");
    let killed = machine
        .kill(Some(Instant::now() + MACOS_PROCESS_END_BOUND))
        .map_err(|failed| {
            failed.with_step_naming(&error, |error| format!("the VM was to be killed because of {error}"))
        })?;
    let error = if no_wait && error.kind() != ErrorKind::TimedOut {
        error.with_context(ErrorKind::TimedOut, "the VM was killed without waiting for the guest")
    } else {
        error.with_step("the VM was killed")
    };
    match killed {
        KillOutcome::Ended => Ok(StopOutcome::Killed(error)),
        KillOutcome::ProcessRemains => {
            let remains = process_remains_text(&serial_log, error.serial_log());
            Err(error.with_step(remains).with_step(START_WAITS))
        }
    }
}

/// What a stop does once its request to shut down has ended.
enum AfterRequest {
    /// It succeeds: the VM has ended.
    Ended,
    /// It succeeds: the guest was asked, and the stop does not wait for it.
    Requested,
    /// It fails and kills nothing: the VM has ended, and macOS's process for it has not.
    ProcessRemains,
    /// It fails with this error, and with `kill` kills the VM first.
    Fails(Error),
}

/// What became of a request that the guest did not confirm, and the error that says so.
struct Unconfirmed {
    what: &'static str,
    error: Error,
}

/// Waits for the end of `machine` once the `request` to its guest has ended, and says what the stop does then.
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
) -> AfterRequest {
    let gets_time = match &request {
        Ok(()) | Err(RequestError::Unanswered(_)) => true,
        Err(RequestError::Refused(_) | RequestError::NotSent(_)) => found,
    };
    let sent = !matches!(request, Err(RequestError::NotSent(_)));
    let unconfirmed = match request {
        Ok(()) => None,
        Err(RequestError::Unanswered(e)) => Some(Unconfirmed {
            what: "the answer to the request to shut down was lost",
            error: e.into(),
        }),
        Err(RequestError::Refused(error)) => Some(Unconfirmed {
            what: "the request to shut down was refused",
            error,
        }),
        Err(RequestError::NotSent(e)) => Some(Unconfirmed {
            what: "the request to shut down could not be sent",
            error: match (e.map(|e| e.with_step(NOT_ASKED)), bounds) {
                (WaitError::OutOfTime(e), StopBounds::Within(deadline)) if !gets_time => e.with_context(
                    ErrorKind::TimedOut,
                    format!("the guest did not shut down within {}", humanly(deadline.limit())),
                ),
                (WaitError::OutOfTime(e) | WaitError::Failed(e), _) => e,
            },
        }),
    };
    match (bounds, gets_time) {
        (StopBounds::Within(deadline), true) => {
            task.status(POWERING_OFF);
            match machine.await_end_by(deadline.at()) {
                Ok(AwaitEndOutcome::Ended) => AfterRequest::Ended,
                Ok(AwaitEndOutcome::StillRunning) => {
                    let text = format!("the guest did not power off within {}", humanly(deadline.limit()));
                    let error = Error::new(ErrorKind::TimedOut, text).with_serial_log(machine.serial_log());
                    AfterRequest::Fails(naming_unconfirmed(error, unconfirmed))
                }
                Ok(AwaitEndOutcome::ProcessRemains) => AfterRequest::ProcessRemains,
                Err(e) => AfterRequest::Fails(naming_unconfirmed(e, unconfirmed)),
            }
        }
        (StopBounds::Unbounded { .. }, true) => {
            // This wait may not end, and then no error names it.
            if let Some(Unconfirmed { what, error }) = &unconfirmed {
                warn(format!("{what} ({})", error.message()));
            }
            task.status(POWERING_OFF);
            match machine.await_end() {
                Ok(()) => AfterRequest::Ended,
                Err(e) => AfterRequest::Fails(naming_unconfirmed(e, unconfirmed)),
            }
        }
        (StopBounds::NoWait(_), _) | (StopBounds::Within(_) | StopBounds::Unbounded { .. }, false) => {
            match (machine.await_end_by(Instant::now()), unconfirmed) {
                (Ok(AwaitEndOutcome::Ended), _) => AfterRequest::Ended,
                (Ok(AwaitEndOutcome::StillRunning), Some(unconfirmed)) => AfterRequest::Fails(unconfirmed.error),
                (Ok(AwaitEndOutcome::StillRunning), None) if kill => {
                    AfterRequest::Fails(Error::new(ErrorKind::TimedOut, "the guest was asked to shut down"))
                }
                (Ok(AwaitEndOutcome::StillRunning), None) => AfterRequest::Requested,
                // The VM ended without this stop, as one that is found ended does.
                (Ok(AwaitEndOutcome::ProcessRemains), _) if !(sent && gets_time) => {
                    await_process_end(machine, bounds.find())
                }
                (Ok(AwaitEndOutcome::ProcessRemains), _) if kill => AfterRequest::ProcessRemains,
                (Ok(AwaitEndOutcome::ProcessRemains), _) => AfterRequest::Requested,
                (Err(look), Some(unconfirmed)) => {
                    AfterRequest::Fails(unconfirmed.error.with_step_naming(&look, |look| {
                        format!("looking whether the VM has ended failed ({look})")
                    }))
                }
                (Err(e), None) => AfterRequest::Fails(e),
            }
        }
    }
}

/// Waits until `deadline` (`None` is no limit) for macOS's process for the VM of `machine`, which has ended.
fn await_process_end(machine: &mut dyn Machine, deadline: Option<Instant>) -> AfterRequest {
    let ended = match deadline {
        Some(deadline) => machine.await_end_by(deadline),
        None => machine.await_end().map(|()| AwaitEndOutcome::Ended),
    };
    match ended {
        Ok(AwaitEndOutcome::Ended) => AfterRequest::Ended,
        Ok(AwaitEndOutcome::ProcessRemains | AwaitEndOutcome::StillRunning) => AfterRequest::ProcessRemains,
        Err(e) => AfterRequest::Fails(e),
    }
}

/// `error`, met while the guest was given its time, naming what became of the request.
fn naming_unconfirmed(error: Error, unconfirmed: Option<Unconfirmed>) -> Error {
    match unconfirmed {
        Some(Unconfirmed { what, error: why }) => error.with_step_naming(&why, |why| format!("{what} ({why})")),
        None => error,
    }
}

/// What becomes of a process that [`process_remains_text`] names.
pub(super) const START_WAITS: &str = "the next `start` waits for it";

/// The error of a stop whose time ran out when the VM had ended and macOS's process for it had not.
pub(super) fn process_remains_in_time(serial_log: &Path) -> Error {
    Error::new(ErrorKind::TimedOut, process_remains_text(serial_log, Some(serial_log)))
        .with_step(START_WAITS)
        .with_serial_log(serial_log)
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
                sent: bounds.send().map(|deadline| deadline.at()),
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
        session.set_deadline(bounds.send());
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

/// Runs `guest`'s shutdown `command` over `session`, a connection to `machine`, as [`run_shutdown_command`] does, then
/// waits for the machine's end.
pub(crate) fn shut_down_by_command(
    guest: &dyn GuestOs,
    session: &SshSession,
    command: &Command,
    machine: &mut dyn Machine,
) -> Result<()> {
    // The deadline of the connect must not end the shutdown command.
    session.lift_deadline();
    let command = guest.command_line(command)?;
    let asked = session
        .open_exec(command.clone())
        .and_then(|channel| run_shutdown_command(channel, &command, None));
    silence_is_going_down(asked)?;
    machine.await_end()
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
