//! The control socket. One client at a time: its requests go to the VM in the order they arrive, and the VM's events go
//! to it. Events that happen while no client is connected are not kept; `state` asks for the VM's state again.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use devvm_vz_helper::protocol::{Event, Request};

/// Where events go: the connected client, if any.
#[derive(Clone)]
pub(super) struct Events(Arc<Control>);

struct Control {
    /// The socket's path, which the helper removes when it ends.
    socket: PathBuf,
    client: Mutex<Client>,
}

#[derive(Default)]
struct Client {
    /// The number of the connection `stream` is.
    connection: u64,
    stream: Option<UnixStream>,
}

/// Listens on the Unix socket `socket`, which must not exist.
pub(super) fn listen(socket: &Path) -> std::io::Result<(UnixListener, Events)> {
    let listener = UnixListener::bind(socket)?;
    let events = Events(Arc::new(Control {
        socket: socket.to_owned(),
        client: Mutex::default(),
    }));
    Ok((listener, events))
}

impl Events {
    /// Sends `event` to the client. A client whose connection cannot take the whole event now is dropped: the
    /// connection is shut down, and the next client is served. The caller never waits on a client.
    pub(super) fn send(&self, event: &Event) {
        self.0.client.lock().unwrap().send(event);
    }

    /// Removes the socket, so no client finds it once the helper ends.
    pub(super) fn remove_socket(&self) {
        if let Err(e) = std::fs::remove_file(&self.0.socket) {
            eprintln!("devvm-vz-helper: cannot remove {}: {e}", self.0.socket.display());
        }
    }

    fn attach(&self, connection: u64, stream: UnixStream) {
        *self.0.client.lock().unwrap() = Client {
            connection,
            stream: Some(stream),
        };
    }

    fn detach(&self, connection: u64) {
        let mut client = self.0.client.lock().unwrap();
        if client.connection == connection {
            client.stream = None;
        }
    }
}

impl Client {
    fn send(&mut self, event: &Event) {
        let Some(stream) = &self.stream else { return };
        let line = event.to_line();
        // The connection is non-blocking, so this write takes what the socket has room for now.
        if !matches!((&*stream).write(line.as_bytes()), Ok(n) if n == line.len()) {
            // Ends the read side too, so `serve` moves on to the next client.
            let _ = stream.shutdown(Shutdown::Both);
            self.stream = None;
        }
    }
}

/// Removes the socket, sends `event`, then ends the process with `code`. The VM ends with it. The client lock is held
/// until the exit, so `event` is the last one sent, whichever thread sends another. The socket goes first: once the
/// client has `event`, its path may be a new helper's.
pub(super) fn finish(events: &Events, event: &Event, code: i32) -> ! {
    let mut client = events.0.client.lock().unwrap();
    events.remove_socket();
    client.send(event);
    std::process::exit(code)
}

/// Serves `listener` on a thread of its own, handing each request to `dispatch`.
pub(super) fn serve(listener: UnixListener, events: Events, dispatch: impl Fn(Request) + Send + 'static) {
    std::thread::spawn(move || {
        for (connection, stream) in (1..).zip(listener.incoming()) {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("devvm-vz-helper: accept failed: {e}");
                    continue;
                }
            };
            // Non-blocking for `Client::send`; `Readable` waits for the requests. One flag serves both: it is the
            // connection's, not a descriptor's.
            let writer = match stream.set_nonblocking(true).and_then(|()| stream.try_clone()) {
                Ok(writer) => writer,
                Err(e) => {
                    eprintln!("devvm-vz-helper: cannot share a control connection: {e}");
                    continue;
                }
            };
            events.attach(connection, writer);
            for line in BufReader::new(Readable(&stream)).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Request>(&line) {
                    Ok(request) => dispatch(request),
                    Err(e) => events.send(&Event::Error {
                        vz_code: None,
                        message: format!("not a request: {e}"),
                    }),
                }
            }
            events.detach(connection);
        }
    });
}

/// A non-blocking connection read as a blocking one: a read with nothing to take waits until the connection is
/// readable.
struct Readable<'a>(&'a UnixStream);

impl Read for Readable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => wait_readable(self.0)?,
                done => return done,
            }
        }
    }
}

fn wait_readable(stream: &UnixStream) -> std::io::Result<()> {
    let mut poll = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one valid `pollfd`, which outlives the call.
        if unsafe { libc::poll(&mut poll, 1, -1) } >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
