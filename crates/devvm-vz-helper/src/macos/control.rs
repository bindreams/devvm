//! The control socket. One thread serves one connection at a time and is the only one that touches it: the others
//! queue whole lines in the connection's buffer and wake the serving thread through a pipe. Each request is handed on
//! with the connection it came on, so its answers go there or nowhere; see the protocol for which events are answers.
//! A request handed on holds a [`Ticket`] until it is carried out: the thread reads no more from a connection while its
//! tickets and unsent lines together pass `CONNECTION_BOUND` bytes.

use std::collections::VecDeque;
use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use devvm_vz_helper::protocol::{CONNECTION_BOUND, Event, Request};

/// Where events go.
#[derive(Clone)]
pub(super) struct Events(Arc<Control>);

/// A connection, numbered in the order the helper accepted it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ConnectionId(u64);

struct Control {
    /// The socket's path, which the helper removes when it ends.
    socket: PathBuf,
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
}

/// The connection being served.
struct Served {
    id: ConnectionId,
    /// Whole lines not yet written, at most `CONNECTION_BOUND` bytes.
    out: VecDeque<u8>,
    /// The bytes of the requests handed on and not yet carried out.
    in_flight: usize,
    /// It fell `CONNECTION_BOUND` bytes behind: the serving thread closes it.
    dropped: bool,
}

/// The socket, and the end of the pipe that wakes the thread serving it.
pub(super) struct Listener {
    listener: UnixListener,
    woken: PipeReader,
}

/// Listens on the Unix socket `socket`, which must not exist.
pub(super) fn listen(socket: &Path) -> std::io::Result<(Listener, Events)> {
    let (woken, wake) = std::io::pipe()?;
    set_nonblocking(woken.as_raw_fd())?;
    set_nonblocking(wake.as_raw_fd())?;
    let listener = UnixListener::bind(socket)?;
    let events = Events(Arc::new(Control {
        socket: socket.to_owned(),
        state: Mutex::default(),
        flushed: Condvar::new(),
        wake,
    }));
    Ok((Listener { listener, woken }, events))
}

impl Events {
    /// Queues `event` for the connection being served, if any.
    pub(super) fn send(&self, event: &Event) {
        self.queue(None, event);
    }

    /// Queues `event` for connection `to`, if it is still served.
    pub(super) fn answer(&self, to: ConnectionId, event: &Event) {
        self.queue(Some(to), event);
    }

    /// Removes the socket, so no client finds it once the helper ends.
    pub(super) fn remove_socket(&self) {
        if let Err(e) = std::fs::remove_file(&self.0.socket) {
            eprintln!("devvm-vz-helper: cannot remove {}: {e}", self.0.socket.display());
        }
    }

    fn queue(&self, to: Option<ConnectionId>, event: &Event) {
        let mut state = self.0.state.lock().unwrap();
        if state.queue(to, event) {
            self.0.wake();
        }
    }
}

impl State {
    /// Queues `event` for connection `to`, or the served one if `None`; whether the serving thread has work.
    fn queue(&mut self, to: Option<ConnectionId>, event: &Event) -> bool {
        if self.finishing {
            return false;
        }
        let Some(served) = self
            .served
            .as_mut()
            .filter(|served| !served.dropped && to.is_none_or(|to| to == served.id))
        else {
            return false;
        };
        let line = event.to_line();
        if served.out.len() + line.len() > CONNECTION_BOUND {
            served.dropped = true;
            served.out = VecDeque::new();
        } else {
            served.out.extend(line.as_bytes());
        }
        true
    }
}

impl Control {
    fn wake(&self) {
        match (&self.wake).write(&[0]) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => eprintln!("devvm-vz-helper: cannot wake the control thread: {e}"),
        }
    }

    fn attach(&self, id: ConnectionId) {
        self.state.lock().unwrap().served = Some(Served {
            id,
            out: VecDeque::new(),
            in_flight: 0,
            dropped: false,
        });
    }

    fn detach(&self, id: ConnectionId) {
        let mut state = self.state.lock().unwrap();
        if state.served.as_ref().is_some_and(|served| served.id == id) {
            state.served = None;
        }
        self.flushed.notify_all();
    }

    /// What the serving thread does next for connection `id`.
    fn duty(&self, id: ConnectionId) -> Duty {
        match &self.state.lock().unwrap().served {
            Some(served) if served.id == id && !served.dropped => Duty::Serve {
                read: served.in_flight + served.out.len() < CONNECTION_BOUND,
                write: !served.out.is_empty(),
            },
            _ => Duty::Close,
        }
    }

    /// A ticket for a request of `bytes` from connection `id`, counted until it is dropped.
    fn ticket(self: &Arc<Control>, id: ConnectionId, bytes: usize) -> Ticket {
        if let Some(served) = self
            .state
            .lock()
            .unwrap()
            .served
            .as_mut()
            .filter(|served| served.id == id)
        {
            served.in_flight += bytes;
        }
        Ticket {
            control: self.clone(),
            id,
            bytes,
        }
    }

    /// Writes what `stream` takes now of connection `id`'s buffer.
    fn write_out(&self, id: ConnectionId, mut stream: &UnixStream) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(served) = state.served.as_mut().filter(|served| served.id == id) else {
            return Ok(());
        };
        let (front, _) = served.out.as_slices();
        match stream.write(front) {
            Ok(n) => drop(served.out.drain(..n)),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        if served.out.is_empty() {
            self.flushed.notify_all();
        }
        Ok(())
    }
}

enum Duty {
    Serve { read: bool, write: bool },
    Close,
}

/// Held while a request is carried out: until it is dropped, the request's bytes count against its connection's bound.
pub(super) struct Ticket {
    control: Arc<Control>,
    id: ConnectionId,
    bytes: usize,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        if let Some(served) = state.served.as_mut().filter(|served| served.id == self.id) {
            served.in_flight -= self.bytes;
        }
        drop(state);
        self.control.wake();
    }
}

/// Removes the socket, queues `event` as the last one, and ends the process with `code` once the served connection has
/// it or has ended. The VM ends with the process. The socket goes first: once the client has `event`, its path may be a
/// new helper's.
pub(super) fn finish(events: &Events, event: &Event, code: i32) -> ! {
    let control = &events.0;
    let mut state = control.state.lock().unwrap();
    events.remove_socket();
    state.queue(None, event);
    state.finishing = true;
    control.wake();
    let _flushed = control
        .flushed
        .wait_while(state, |state| {
            state
                .served
                .as_ref()
                .is_some_and(|served| !served.dropped && !served.out.is_empty())
        })
        .unwrap();
    std::process::exit(code)
}

/// Serves `listener` on a thread of its own, handing each request to `dispatch` with the connection it came on and a
/// ticket to drop once it is carried out.
pub(super) fn serve(
    listener: Listener,
    events: Events,
    dispatch: impl Fn(Request, ConnectionId, Ticket) + Send + 'static,
) {
    std::thread::spawn(move || {
        let Listener { listener, woken } = listener;
        for (id, stream) in (1..).map(ConnectionId).zip(listener.incoming()) {
            let stream = match stream.and_then(|stream| stream.set_nonblocking(true).map(|()| stream)) {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("devvm-vz-helper: cannot accept a control connection: {e}");
                    continue;
                }
            };
            events.0.attach(id);
            if let Err(e) = connection(&stream, id, &events, &woken, &dispatch) {
                eprintln!("devvm-vz-helper: control connection failed: {e}");
            }
            let _ = stream.shutdown(Shutdown::Both);
            events.0.detach(id);
        }
    });
}

/// Serves connection `id` until it ends: the client closes its side, it fails, or it is dropped.
fn connection(
    mut stream: &UnixStream,
    id: ConnectionId,
    events: &Events,
    mut woken: &PipeReader,
    dispatch: &impl Fn(Request, ConnectionId, Ticket),
) -> std::io::Result<()> {
    let mut inbound = Vec::new();
    let mut chunk = [0; 8192];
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
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => inbound.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
            let mut start = 0;
            while let Some(end) = inbound[start..].iter().position(|&byte| byte == b'\n') {
                let line = &inbound[start..start + end];
                start += end + 1;
                match serde_json::from_slice::<Request>(line) {
                    Ok(request) => dispatch(request, id, events.0.ticket(id, end + 1)),
                    Err(e) => events.answer(
                        id,
                        &Event::Error {
                            vz_code: None,
                            message: format!("not a request: {e}"),
                        },
                    ),
                }
            }
            inbound.drain(..start);
            if inbound.len() > CONNECTION_BOUND {
                return Ok(());
            }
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
