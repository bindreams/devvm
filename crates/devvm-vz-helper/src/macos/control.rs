//! The control socket. One thread serves one connection at a time and is the only one that touches it: the others
//! queue whole lines in the connection's buffer and wake the serving thread through a pipe. Each request is handed on
//! with the connection it came on, so its answers go there or nowhere; see the protocol for which events are answers.

use std::fs::File;
use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use devvm_vz_helper::accept::next_connection;
use devvm_vz_helper::connection::Connection;
use devvm_vz_helper::file::create_new;
use devvm_vz_helper::log;
use devvm_vz_helper::protocol::{CONNECTION_BOUND, Event, Fraction, Request, with_errors};

use super::bundle::sync_dir;

/// Where events go.
#[derive(Clone)]
pub(super) struct Events(Arc<Control>);

/// A connection, numbered in the order the helper accepted it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ConnectionId(u64);

struct Control {
    /// The socket's path, which the helper removes when it ends.
    socket: PathBuf,
    /// The file the last event is written to as well.
    ending: PathBuf,
    state: Mutex<State>,
    /// Notified when the served connection's buffer empties or the connection ends.
    flushed: Condvar,
    /// Wakes the serving thread. Non-blocking: when the pipe is full, a wake is already pending.
    wake: PipeWriter,
}

#[derive(Default)]
struct State {
    served: Option<Served>,
    /// The last event is queued: nothing follows it.
    finishing: bool,
    /// The last whole percent of progress queued.
    percent: Option<i64>,
}

/// The connection being served.
struct Served {
    id: ConnectionId,
    connection: Connection,
}

/// What became of an event.
#[derive(PartialEq, Eq)]
enum QueueOutcome {
    Queued,
    /// It did not fit, and its connection is dropped.
    Dropped,
    /// No connection takes it: none is served, or the helper is finishing.
    Nowhere,
}

/// The socket, and the end of the pipe that wakes the thread serving it.
pub(super) struct Listener {
    listener: UnixListener,
    woken: PipeReader,
}

/// Listens on the Unix socket `socket`, which must not exist. The last event goes to the file `ending` too.
pub(super) fn listen(socket: &Path, ending: PathBuf) -> std::io::Result<(Listener, Events)> {
    let (woken, wake) = std::io::pipe()?;
    set_nonblocking(woken.as_raw_fd())?;
    set_nonblocking(wake.as_raw_fd())?;
    let listener = UnixListener::bind(socket)?;
    let events = Events(Arc::new(Control {
        socket: socket.to_owned(),
        ending,
        state: Mutex::default(),
        flushed: Condvar::new(),
        wake,
    }));
    Ok((Listener { listener, woken }, events))
}

impl Events {
    /// Queues `event` for connection `to`, if it is still served. An `error` also goes to stderr.
    pub(super) fn answer(&self, to: ConnectionId, event: &Event) {
        log_error(event);
        let outcome = self.0.state.lock().unwrap().queue(Some(to), event);
        self.0.queued(outcome);
    }

    /// Answers the request from connection `to` with an error.
    pub(super) fn refuse(&self, to: ConnectionId, message: &str) {
        self.answer(
            to,
            &Event::Error {
                message: message.to_owned(),
                errors: Vec::new(),
            },
        );
    }

    /// Queues a `progress` event for the connection being served, if `fraction` reaches a whole percent that the last
    /// one queued did not.
    pub(super) fn progress(&self, fraction: Fraction) {
        let percent = (fraction.get() * 100.0).floor() as i64;
        let mut state = self.0.state.lock().unwrap();
        if state.percent.is_some_and(|last| last >= percent) {
            return;
        }
        state.percent = Some(percent);
        let outcome = state.queue(None, &Event::Progress { fraction });
        drop(state);
        self.0.queued(outcome);
    }

    /// Removes the socket, so no client finds it once the helper ends.
    pub(super) fn remove_socket(&self) {
        self.0.report_removal(self.0.remove_socket());
    }
}

impl State {
    /// Queues `event` for connection `to`, or the served one if `None`.
    fn queue(&mut self, to: Option<ConnectionId>, event: &Event) -> QueueOutcome {
        if self.finishing {
            return QueueOutcome::Nowhere;
        }
        let Some(served) = self
            .served
            .as_mut()
            .filter(|served| to.is_none_or(|to| to == served.id))
        else {
            return QueueOutcome::Nowhere;
        };
        if !served.connection.queue(&event.to_line()) {
            QueueOutcome::Nowhere
        } else if served.connection.dropped() {
            QueueOutcome::Dropped
        } else {
            QueueOutcome::Queued
        }
    }
}

impl QueueOutcome {
    /// Logs a dropped connection. Called without the state lock.
    fn report(&self) {
        if *self == QueueOutcome::Dropped {
            log!(
                "devvm-vz-helper: dropped the control connection: an event does not fit in its \
                 {CONNECTION_BOUND}-byte bound"
            );
        }
    }
}

impl Control {
    fn remove_socket(&self) -> std::io::Result<()> {
        std::fs::remove_file(&self.socket)
    }

    /// Logs a failed [`Control::remove_socket`]. Called without the state lock.
    fn report_removal(&self, removed: std::io::Result<()>) {
        if let Err(e) = removed {
            log!("devvm-vz-helper: cannot remove {}: {e}", self.socket.display());
        }
    }

    /// Logs `outcome`, and wakes the serving thread for an event that went to its connection. Called without the state
    /// lock.
    fn queued(&self, outcome: QueueOutcome) {
        outcome.report();
        if outcome != QueueOutcome::Nowhere {
            self.wake();
        }
    }

    fn wake(&self) {
        match (&self.wake).write(&[0]) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => log!("devvm-vz-helper: cannot wake the control thread: {e}"),
        }
    }

    fn attach(&self, id: ConnectionId) {
        self.state.lock().unwrap().served = Some(Served {
            id,
            connection: Connection::default(),
        });
    }

    fn detach(&self, id: ConnectionId) {
        let mut state = self.state.lock().unwrap();
        if state.served.as_ref().is_some_and(|served| served.id == id) {
            state.served = None;
        }
        self.flushed.notify_all();
    }

    /// What the serving thread waits for next on connection `id`.
    fn duty(&self, id: ConnectionId) -> Duty {
        match &self.state.lock().unwrap().served {
            Some(served) if served.id == id && !served.connection.dropped() => Duty::Serve {
                read: served.connection.readable(),
                write: !served.connection.unsent().is_empty(),
            },
            _ => Duty::Close,
        }
    }

    /// Reads from `stream` what connection `id` has room for now into `inbound`, which holds the start of a line and
    /// no newline; the lengths of the whole lines it then starts with, which count as in flight from now.
    fn read(&self, id: ConnectionId, mut stream: &UnixStream, inbound: &mut Vec<u8>) -> std::io::Result<ReadOutcome> {
        let mut state = self.state.lock().unwrap();
        let Some(served) = state.served.as_mut().filter(|served| served.id == id) else {
            return Ok(ReadOutcome::Lines(Vec::new()));
        };
        let mut chunk = [0; 8192];
        let take = served.connection.room().min(chunk.len());
        if take == 0 {
            return Ok(ReadOutcome::Lines(Vec::new()));
        }
        let old = inbound.len();
        match stream.read(&mut chunk[..take]) {
            Ok(0) => return Ok(ReadOutcome::Ended),
            Ok(n) => inbound.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                return Ok(ReadOutcome::Lines(Vec::new()));
            }
            Err(e) => return Err(e),
        }
        let mut lengths = Vec::new();
        let mut start = 0;
        let mut scan = old;
        while let Some(at) = inbound[scan..].iter().position(|&byte| byte == b'\n') {
            let end = scan + at + 1;
            lengths.push(end - start);
            start = end;
            scan = end;
        }
        served.connection.received(start, inbound.len() - start);
        // It had room before the read: a drop now is this read's.
        let dropped = served.connection.dropped();
        drop(state);
        if dropped {
            log!(
                "devvm-vz-helper: dropped the control connection: a request line reached its \
                 {CONNECTION_BOUND}-byte bound"
            );
        }
        Ok(ReadOutcome::Lines(lengths))
    }

    /// Writes what `stream` takes now of connection `id`'s buffer.
    fn write_out(&self, id: ConnectionId, mut stream: &UnixStream) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(served) = state.served.as_mut().filter(|served| served.id == id) else {
            return Ok(());
        };
        match stream.write(served.connection.unsent()) {
            Ok(n) => served.connection.sent(n),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        if served.connection.flushed() {
            self.flushed.notify_all();
        }
        Ok(())
    }
}

enum Duty {
    /// Wait to read if `read`, and to write if `write`.
    Serve {
        read: bool,
        write: bool,
    },
    Close,
}

enum ReadOutcome {
    /// The lengths of the whole lines read.
    Lines(Vec<usize>),
    /// The client closed its sending side.
    Ended,
}

/// Held while a line is carried out: until it is dropped, its bytes count against its connection's bound.
pub(super) struct Ticket {
    control: Arc<Control>,
    id: ConnectionId,
    bytes: usize,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        if let Some(served) = state.served.as_mut().filter(|served| served.id == self.id) {
            served.connection.carried_out(self.bytes);
        }
        drop(state);
        self.control.wake();
    }
}

/// Logs `event` if it is an `error`; whether it is one. Called without the state lock.
fn log_error(event: &Event) -> bool {
    let Event::Error { message, errors } = event else {
        return false;
    };
    log!("devvm-vz-helper: {}", with_errors(message, errors));
    true
}

/// Ends the helper as [`end`] does, once `event` is in the file `--ending`. A write that fails is logged.
pub(super) fn finish(events: &Events, event: &Event, code: i32) -> ! {
    let ending = &events.0.ending;
    if let Err(e) = create_new(ending, event.to_line().as_bytes(), File::sync_all, sync_dir) {
        log!("devvm-vz-helper: cannot write {}: {e}", ending.display());
    }
    end(events, event, code)
}

/// Ends the helper as [`end`] does for a `kill` request, which leaves no file: the guest did not shut down.
pub(super) fn finish_killed(events: &Events, event: &Event, code: i32) -> ! {
    end(events, event, code)
}

/// Removes the socket, queues `event` as the last one, and ends the process with `code` once the served connection has
/// it or has ended. The VM ends with the process. The socket goes first: once the client has `event`, its path may be a
/// new helper's. An `error`, and an event no connection takes, also go to stderr.
fn end(events: &Events, event: &Event, code: i32) -> ! {
    let control = &events.0;
    let mut state = control.state.lock().unwrap();
    let removed = control.remove_socket();
    let outcome = state.queue(None, event);
    state.finishing = true;
    drop(state);
    control.report_removal(removed);
    outcome.report();
    if !log_error(event) && outcome != QueueOutcome::Queued {
        log!("devvm-vz-helper: undelivered: {}", event.to_line().trim_end());
    }
    control.wake();
    let _flushed = control
        .flushed
        .wait_while(control.state.lock().unwrap(), |state| {
            state.served.as_ref().is_some_and(|served| !served.connection.flushed())
        })
        .unwrap();
    std::process::exit(code)
}

/// A line from a client: a request, or why it is not one.
pub(super) type Line = Result<Request, serde_json::Error>;

/// Serves `listener` on a thread of its own, handing each line to `dispatch` with the connection it came on and a
/// ticket to drop once it is carried out.
pub(super) fn serve(
    listener: Listener,
    events: Events,
    dispatch: impl Fn(Line, ConnectionId, Ticket) + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new().name("control".to_owned()).spawn(move || {
        let Listener { listener, woken } = listener;
        let mut accepted = 0;
        loop {
            let stream = next_connection("devvm-vz-helper: control socket", || {
                listener.accept().map(|(stream, _)| stream)
            });
            if let Err(e) = stream.set_nonblocking(true) {
                log!("devvm-vz-helper: cannot accept a control connection: {e}");
                continue;
            }
            accepted += 1;
            let id = ConnectionId(accepted);
            events.0.attach(id);
            if let Err(e) = connection(&stream, id, &events, &woken, &dispatch) {
                log!("devvm-vz-helper: control connection failed: {e}");
            }
            let _ = stream.shutdown(Shutdown::Both);
            events.0.detach(id);
        }
    })?;
    Ok(())
}

/// Serves connection `id` until it ends: the client closes its side, it fails, or it is dropped.
fn connection(
    stream: &UnixStream,
    id: ConnectionId,
    events: &Events,
    mut woken: &PipeReader,
    dispatch: &impl Fn(Line, ConnectionId, Ticket),
) -> std::io::Result<()> {
    let mut inbound = Vec::new();
    loop {
        let (read, write) = match events.0.duty(id) {
            Duty::Serve { read, write } => (read, write),
            Duty::Close => return Ok(()),
        };
        let want = (if read { libc::POLLIN } else { 0 }) | (if write { libc::POLLOUT } else { 0 });
        // Nothing to do on the socket: poll leaves it out, as it would report a hang-up whatever is asked.
        let fd = if want == 0 { -1 } else { stream.as_raw_fd() };
        let [socket, wake] = poll([(fd, want), (woken.as_raw_fd(), libc::POLLIN)])?;
        if wake != 0 {
            drain(&mut woken)?;
        }
        // One read per wait, so a client that keeps sending cannot hold the thread from its writes. A hang-up or an
        // error with no read asked for is the write's to report.
        if read && socket & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let lengths = match events.0.read(id, stream, &mut inbound)? {
                ReadOutcome::Lines(lengths) => lengths,
                ReadOutcome::Ended => {
                    if !inbound.is_empty() {
                        log!(
                            "devvm-vz-helper: the control connection ended inside a request line: {} bytes discarded",
                            inbound.len()
                        );
                    }
                    return Ok(());
                }
            };
            let mut start = 0;
            for bytes in lengths {
                let line = serde_json::from_slice::<Request>(&inbound[start..start + bytes - 1]);
                start += bytes;
                let ticket = Ticket {
                    control: events.0.clone(),
                    id,
                    bytes,
                };
                dispatch(line, id, ticket);
            }
            inbound.drain(..start);
        }
        if write && socket & (libc::POLLOUT | libc::POLLHUP | libc::POLLERR) != 0 {
            events.0.write_out(id, stream)?;
        }
    }
}

/// Waits, with no timeout, until one of `fds` has one of the events asked for it; the events each has.
fn poll<const N: usize>(fds: [(RawFd, libc::c_short); N]) -> std::io::Result<[libc::c_short; N]> {
    let mut polled = fds.map(|(fd, events)| libc::pollfd { fd, events, revents: 0 });
    loop {
        // SAFETY: `N` valid `pollfd`s, which outlive the call.
        if unsafe { libc::poll(polled.as_mut_ptr(), N as libc::nfds_t, -1) } >= 0 {
            return Ok(polled.map(|fd| fd.revents));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Reads what the non-blocking `pipe` holds.
fn drain(pipe: &mut &PipeReader) -> std::io::Result<()> {
    let mut chunk = [0; 64];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: `fcntl` on a descriptor the caller owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
