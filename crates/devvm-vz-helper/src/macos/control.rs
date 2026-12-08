//! The control socket. One client at a time: its requests go to the VM in the order they arrive, and the VM's events go
//! to it. Events that happen while no client is connected are not kept; `state` asks for the VM's state again.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use devvm_vz_helper::protocol::{Event, Request};

/// Where events go: the connected client, if any.
#[derive(Clone, Default)]
pub(super) struct Events(Arc<Mutex<Client>>);

#[derive(Default)]
struct Client {
    /// The number of the connection `stream` is.
    connection: u64,
    stream: Option<UnixStream>,
}

impl Events {
    /// Sends `event` to the client. A client that cannot take it is dropped; the read side of its connection ends it.
    pub(super) fn send(&self, event: &Event) {
        self.0.lock().unwrap().send(event);
    }

    fn attach(&self, connection: u64, stream: UnixStream) {
        *self.0.lock().unwrap() = Client {
            connection,
            stream: Some(stream),
        };
    }

    fn detach(&self, connection: u64) {
        let mut client = self.0.lock().unwrap();
        if client.connection == connection {
            client.stream = None;
        }
    }
}

impl Client {
    fn send(&mut self, event: &Event) {
        if let Some(stream) = &mut self.stream
            && stream.write_all(event.to_line().as_bytes()).is_err()
        {
            self.stream = None;
        }
    }
}

/// Sends `event`, then ends the process with `code`. The VM ends with it. The client lock is held until the exit, so
/// `event` is the last one sent, whichever thread sends another.
pub(super) fn finish(events: &Events, event: &Event, code: i32) -> ! {
    let mut client = events.0.lock().unwrap();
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
            let writer = match stream.try_clone() {
                Ok(writer) => writer,
                Err(e) => {
                    eprintln!("devvm-vz-helper: cannot share a control connection: {e}");
                    continue;
                }
            };
            events.attach(connection, writer);
            for line in BufReader::new(stream).lines() {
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
