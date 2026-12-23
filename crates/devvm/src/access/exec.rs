//! Running one command over an SSH channel and mapping how it ended.

use std::sync::{Arc, Mutex, PoisonError};

use russh::client::Msg;
use russh::{Channel, ChannelMsg, Sig};
use tokio::sync::mpsc;

use crate::access::failure::{RequestError, WaitError};
use crate::access::runtime;
use crate::access::session::{Deadline, Inner, Watch, is_vm_exited};
use crate::exit::{ExitStatus, Output};
use crate::{Command, Error, ErrorKind};

#[cfg(test)]
#[path = "exec_tests.rs"]
mod exec_tests;

/// The most characters of a command that an error quotes.
const LONGEST_NAME: usize = 100;

/// A line for the guest's shell, and what an error calls it.
#[derive(Clone, Debug)]
pub(crate) struct CommandLine {
    line: String,
    name: String,
}

impl CommandLine {
    /// `line` is the guest's wrapping of `cmd`, often a long script.
    pub(crate) fn wrapping(cmd: &Command, line: String) -> CommandLine {
        let words: Vec<&str> = cmd.argv.iter().map(|word| word.trim()).collect();
        CommandLine {
            line,
            name: name_of(&words.join(" ")),
        }
    }
}

/// A line that nothing wraps, which an error quotes. Not from a `String`, which is what a guest's wrapping is.
impl From<&str> for CommandLine {
    fn from(line: &str) -> CommandLine {
        CommandLine {
            line: line.to_owned(),
            name: name_of(line.trim()),
        }
    }
}

/// Writes the name, never the line.
impl std::fmt::Display for CommandLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// The first line of `text`, cut to [`LONGEST_NAME`] characters; `...` stands for what is left out.
fn name_of(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default();
    let name: String = first.chars().take(LONGEST_NAME).collect();
    if name.len() == text.len() {
        name
    } else {
        format!("{name}...")
    }
}

/// How `SshSession::exec` ended.
#[derive(Debug)]
pub(crate) enum ExecEnd {
    /// The command ended with this status.
    Finished(ExitStatus),
    /// The command ended with `status`, but then came what devvm cannot carry (output on a stream it does not read, a
    /// refusal to run the command) or what ended the wait (the VM exited, the deadline passed); `lost` says what.
    /// The status stands: the error that follows an exit status does not take it back.
    FinishedWithLoss { status: ExitStatus, lost: Error },
    /// The host side of the output closed. `exec` returns at once without waiting for a status; the task closes the
    /// channel, which ends the guest process by SIGPIPE.
    HostOutputClosed {
        /// The failed write or flush.
        error: std::io::Error,
        /// The command's status, when it had arrived before the failure.
        status: Option<ExitStatus>,
        /// What could not be carried before the failure, as in [`ExecEnd::FinishedWithLoss`].
        lost: Option<Error>,
    },
}

/// Chunks of guest output the executing task may hold ahead of a slow host writer.
pub(super) const EVENT_BUFFER: usize = 16;

/// What the task running the command tells the thread that called `exec`, through a bounded buffer. Status and losses
/// go through [`Arrived`] so a full buffer cannot hold them back.
pub(super) enum Event {
    Out(Vec<u8>),
    Err(Vec<u8>),
    End(Result<ExitStatus, RequestError>),
}

/// What becomes of the session's deadline once a command is sent.
pub(super) enum OnceSent {
    Keep,
    /// This takes its place; `None` is no limit.
    Replace(Option<Deadline>),
}

/// What the task running the command has seen arrive, published as soon as it did and whatever the buffer holds. `exec`
/// reads it when a write to the host failed, to name what had arrived by then; nothing waits for more.
#[derive(Default)]
pub(super) struct Arrived(Mutex<Seen>);

#[derive(Default)]
struct Seen {
    /// The command's status.
    status: Option<ExitStatus>,
    /// The first thing that happened after the status had arrived and could not be carried; it does not change the
    /// status.
    lost: Option<Error>,
}

impl Arrived {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn set_status(&self, status: ExitStatus) {
        self.seen().status = Some(status);
    }

    pub(super) fn status(&self) -> Option<ExitStatus> {
        self.seen().status.clone()
    }

    pub(super) fn lose(&self, error: Error) {
        self.seen().lost.get_or_insert(error);
    }

    pub(super) fn lost(&self) -> Option<Error> {
        self.seen().lost.clone()
    }

    /// The status and the loss, read together: the task may set one and then the other between two separate reads.
    pub(super) fn snapshot(&self) -> (Option<ExitStatus>, Option<Error>) {
        let seen = self.seen();
        (seen.status.clone(), seen.lost.clone())
    }
}

/// Copies the output of the command whose task sends to `events` to `out` and `err`, until the command ends or a write
/// to the host fails.
pub(super) fn relay(
    mut events: mpsc::Receiver<Event>,
    arrived: &Arrived,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<ExecEnd, RequestError> {
    loop {
        let (to_stderr, chunk) = match runtime::wait(events.recv()) {
            Some(Event::Out(chunk)) => (false, chunk),
            Some(Event::Err(chunk)) => (true, chunk),
            Some(Event::End(result)) => {
                // A partial line the host writers still buffer (a prompt) would otherwise be lost.
                let flushed_out = out.flush();
                let flushed = flushed_out.and(err.flush());
                return match (result, flushed, arrived.lost()) {
                    (Ok(status), Ok(()), None) => Ok(ExecEnd::Finished(status)),
                    (Ok(status), Ok(()), Some(lost)) => Ok(ExecEnd::FinishedWithLoss { status, lost }),
                    (Ok(status), Err(error), lost) => Ok(ExecEnd::HostOutputClosed {
                        error,
                        status: Some(status),
                        lost,
                    }),
                    (Err(e), Err(error), _) => {
                        Err(e.map(|e| e.together_with(format!("flushing the host output failed ({error})"))))
                    }
                    (Err(e), Ok(()), _) => Err(e),
                };
            }
            None => {
                return Err(RequestError::unanswered(Error::new(
                    ErrorKind::Internal,
                    "the SSH task for the command ended without a result",
                )));
            }
        };
        let sink: &mut dyn std::io::Write = if to_stderr { &mut *err } else { &mut *out };
        if let Err(e) = sink.write_all(&chunk) {
            // The other sink may hold a partial line (a prompt); its flush is best effort, the write failure is the
            // result.
            let other: &mut dyn std::io::Write = if to_stderr { &mut *out } else { &mut *err };
            let _ = other.flush();
            // Dropping `events` tells the task to close the channel.
            drop(events);
            let (status, lost) = arrived.snapshot();
            return Ok(ExecEnd::HostOutputClosed { error: e, status, lost });
        }
    }
}

/// The name an `exit-signal` request carries.
fn signal_name(signal: &Sig) -> String {
    match signal {
        Sig::ABRT => "ABRT".to_owned(),
        Sig::ALRM => "ALRM".to_owned(),
        Sig::FPE => "FPE".to_owned(),
        Sig::HUP => "HUP".to_owned(),
        Sig::ILL => "ILL".to_owned(),
        Sig::INT => "INT".to_owned(),
        Sig::KILL => "KILL".to_owned(),
        Sig::PIPE => "PIPE".to_owned(),
        Sig::QUIT => "QUIT".to_owned(),
        Sig::SEGV => "SEGV".to_owned(),
        Sig::TERM => "TERM".to_owned(),
        Sig::USR1 => "USR1".to_owned(),
        Sig::Custom(name) => name.clone(),
    }
}

/// An open channel for one command that was not sent yet ([`SshSession::open_exec`]). Dropped unused, it is closed.
///
/// [`SshSession::open_exec`]: crate::access::SshSession::open_exec
pub(crate) struct ExecChannel {
    inner: Arc<Inner>,
    /// `None` once the command's task has it.
    channel: Option<Channel<Msg>>,
    command: CommandLine,
}

impl ExecChannel {
    /// Opens a channel for `command`, unless the VM or the session's deadline ends the wait first.
    pub(super) async fn open(inner: Arc<Inner>, command: CommandLine) -> Result<ExecChannel, RequestError> {
        let awaiting = awaiting(&command);
        let channel = tokio::select! {
            biased;
            opened = inner.handle.channel_open_session() => {
                opened.map_err(|e| RequestError::not_sent(inner.channel_not_opened(&awaiting, e)))?
            }
            why = inner.interrupted(&awaiting, Watch::VmAndDeadline) => return Err(before_sent(why)),
        };
        Ok(ExecChannel {
            inner,
            channel: Some(channel),
            command,
        })
    }

    /// Sends the command and copies its output to `out` and `err` until it ends: the second half of
    /// [`SshSession::exec`](crate::access::SshSession::exec).
    pub(super) fn run(
        mut self,
        once_sent: OnceSent,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
    ) -> Result<ExecEnd, RequestError> {
        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        let arrived = Arc::new(Arrived::default());
        let channel = self
            .channel
            .take()
            .expect("only `run` takes the channel, and it consumes `self`");
        runtime::spawn(run_exec(
            self.inner.clone(),
            channel,
            self.command.clone(),
            once_sent,
            sender,
            arrived.clone(),
        ))
        .map_err(RequestError::not_sent)?;
        relay(receiver, &arrived, out, err)
    }

    /// Runs the command as a request, its output into memory: the session's deadline covers sending it, and `answer`
    /// (`None` is no limit) takes its place from then on.
    pub(crate) fn collect_answered_by(self, answer: Option<Deadline>) -> Result<Output, RequestError> {
        self.collect(OnceSent::Replace(answer))
    }

    /// [`ExecChannel::run`] into memory.
    pub(super) fn collect(self, once_sent: OnceSent) -> Result<Output, RequestError> {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        match self.run(once_sent, &mut stdout, &mut stderr)? {
            ExecEnd::Finished(status) => Ok(Output {
                status,
                stdout,
                stderr,
                loss: None,
            }),
            ExecEnd::FinishedWithLoss { status, lost } => Ok(Output {
                status,
                stdout,
                stderr,
                loss: Some(lost),
            }),
            ExecEnd::HostOutputClosed { error, lost, .. } => {
                let error = Error::io(ErrorKind::Internal, "a memory sink refused output", error);
                Err(RequestError::unanswered(match lost {
                    Some(lost) => {
                        error.with_step_naming(&lost, |lost| format!("the command's output was lost as well ({lost})"))
                    }
                    None => error,
                }))
            }
        }
    }
}

impl Drop for ExecChannel {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            let (inner, awaiting) = (self.inner.clone(), awaiting(&self.command));
            // Without the runtime the connection is gone too, and the channel with it.
            let _ = runtime::spawn(async move { close(&inner, &channel, &awaiting).await });
        }
    }
}

/// `command` as the errors name it.
fn awaiting(command: &CommandLine) -> String {
    format!("the command `{command}`")
}

/// The failure of a command that `why` ended before it was sent. A VM that has exited is not `NotSent`: there is nobody
/// left to send it to again. One that can no longer be watched may still run.
fn before_sent(why: WaitError) -> RequestError {
    match &why {
        WaitError::Failed(e) if is_vm_exited(e) => RequestError::Unanswered(why),
        WaitError::Failed(_) | WaitError::OutOfTime(_) => RequestError::NotSent(why),
    }
}

/// Closes `channel`: russh's `Channel` sends no close when dropped, and the guest command would keep an output pipe that
/// nobody reads.
///
/// The close joins the session's bounded queue of outgoing messages, which nothing drains while the peer holds back a
/// window or a socket write (a frozen guest, another channel's upload in flight): the VM's end and the deadline bound
/// this wait too, so the close is sent if there is room and given up if there is none.
async fn close(inner: &Inner, channel: &Channel<Msg>, awaiting: &str) {
    let _ = inner
        .guarded(awaiting, Watch::VmAndDeadline, async {
            Ok(channel.close().await.is_ok())
        })
        .await;
}

/// Sends `command` over the open `channel` and runs it; sends output and then the end to `events`, and publishes the
/// status and the losses in `arrived`. A receiver that has gone away means the host output closed: the channel is closed
/// and nothing more is sent.
pub(super) async fn run_exec(
    inner: Arc<Inner>,
    mut channel: Channel<Msg>,
    command: CommandLine,
    once_sent: OnceSent,
    events: mpsc::Sender<Event>,
    arrived: Arc<Arrived>,
) {
    let awaiting = awaiting(&command);
    // The interruption is looked at first: a deadline that passed, or a VM that ended, since the channel was opened
    // means that nothing is sent.
    let sent = tokio::select! {
        biased;
        why = inner.interrupted(&awaiting, Watch::VmAndDeadline) => Err(before_sent(why)),
        // It fails only when the connection's task is gone and did not take the command.
        sent = channel.exec(true, command.line.as_bytes()) => {
            sent.map_err(|e| RequestError::not_sent(inner.connection_ended(&awaiting).with_source(e)))
        }
    };
    let (outcome, left_open) = match sent {
        Err(e) => (Err(e), true),
        Ok(()) => {
            if let OnceSent::Replace(deadline) = once_sent {
                inner.set_deadline(deadline);
            }
            // The channel's end is the authority on whether the connection died, so the guard does not watch the
            // transport.
            tokio::select! {
                biased;
                outcome = pump(&inner, &mut channel, &awaiting, &events, &arrived) => (outcome, false),
                why = inner.interrupted(&awaiting, Watch::VmAndDeadline) => (Err(RequestError::Unanswered(why)), true),
            }
        }
    };
    if left_open {
        close(&inner, &channel, &awaiting).await;
    }
    // Read after `pump`, which the guard may have dropped: a status that had arrived is still the command's result.
    match (outcome, arrived.status()) {
        (Ok(None), _) => {} // The host side went away; there is nobody to tell.
        (Ok(Some(status)), _) => {
            let _ = events.send(Event::End(Ok(status))).await;
        }
        // The VM exited or the deadline passed after the status arrived: the status stands, and the end is said.
        (Err(e), Some(status)) => {
            arrived.lose(e.into());
            let _ = events.send(Event::End(Ok(status))).await;
        }
        (Err(e), None) => {
            let _ = events.send(Event::End(Err(e))).await;
        }
    }
}

/// Carries the command that was sent over `channel` to its end; `Ok(None)` when the host output closed. `arrived` has the
/// command's status as soon as it arrives. On every way out the channel has ended or is closed here, unless this future
/// is dropped.
async fn pump(
    inner: &Inner,
    channel: &mut Channel<Msg>,
    awaiting: &str,
    events: &mpsc::Sender<Event>,
    arrived: &Arrived,
) -> Result<Option<ExitStatus>, RequestError> {
    // The command has no stdin, as with `ssh host cmd </dev/null`: one that reads it would wait forever. A send that
    // fails means the connection is gone, which the wait below reports.
    let _ = channel.eof().await;
    loop {
        let message = tokio::select! {
            message = channel.wait() => message,
            // The host output closed while the guest is quiet: nothing else would wake this task to close the channel.
            () = events.closed() => {
                let _ = channel.close().await;
                return Ok(None);
            }
        };
        let Some(message) = message else {
            // The channel's sender is gone without a close: the connection ended under it. A status that arrived
            // first is still the command's result.
            return arrived
                .status()
                .map(Some)
                .ok_or_else(|| RequestError::unanswered(inner.connection_ended(awaiting)));
        };
        let event = match message {
            ChannelMsg::Data { data } => Event::Out(data.to_vec()),
            ChannelMsg::ExtendedData { data, ext: 1 } => Event::Err(data.to_vec()),
            // Only stderr is defined; output on another stream would be dropped without a trace.
            ChannelMsg::ExtendedData { ext, .. } => {
                let lost = Error::new(
                    ErrorKind::Io,
                    format!(
                        "the server sent output of {awaiting} on extended data stream {ext}, which devvm does not read"
                    ),
                );
                if arrived.status().is_none() {
                    let _ = channel.close().await;
                    return Err(RequestError::unanswered(lost));
                }
                arrived.lose(lost);
                continue;
            }
            ChannelMsg::ExitStatus { exit_status } => {
                // SSH carries the status as 32 unsigned bits; a Windows status such as 0xC0000005 is the same bits as
                // the negative code the guest's own tools report. How many bits a status has is the guest's contract: a
                // Linux server's is 0..=255, and this does not check it.
                arrived.set_status(ExitStatus::Code(exit_status as i32));
                continue;
            }
            ChannelMsg::ExitSignal {
                signal_name: signal,
                core_dumped,
                ..
            } => {
                arrived.set_status(ExitStatus::Signal {
                    name: signal_name(&signal),
                    core_dumped,
                });
                continue;
            }
            ChannelMsg::Failure => {
                let lost = Error::new(
                    ErrorKind::Io,
                    format!("the server at {} refused to run {awaiting}", inner.ctx.addr),
                );
                if arrived.status().is_none() {
                    let _ = channel.close().await;
                    return Err(RequestError::Refused(lost));
                }
                arrived.lose(lost);
                continue;
            }
            ChannelMsg::Close => {
                return arrived.status().map(Some).ok_or_else(|| {
                    let error = Error::new(
                        ErrorKind::NoExitStatus,
                        format!("the channel for {awaiting} closed without an exit status"),
                    );
                    RequestError::unanswered(error.with_serial_log(&inner.ctx.serial_log))
                });
            }
            // Success, Eof and the requests only a client sends.
            _ => continue,
        };
        if events.send(event).await.is_err() {
            let _ = channel.close().await;
            return Ok(None);
        }
    }
}
