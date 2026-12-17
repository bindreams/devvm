//! The SSH relay: a loopback port whose connections are forwarded to the guest's SSH port at its NAT address. The
//! address comes from the DHCP lease file by the guest's MAC, from a lease that has not expired and was not already there
//! before the VM started. A connection that arrives before the guest has such a lease waits for it, and the lease file
//! is read again each time the OS reports a change to its directory. The wait has no bound of its own: devvm's
//! readiness wait, which holds the connection, is its failure bound. A client that hangs up, or sends more than
//! [`EARLY_BOUND`] bytes, before the guest is reachable ends it. What the client sent before goes to the guest first,
//! and a client that ended its sending side is relayed if the guest already has a lease.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::accept::next_connection;
use crate::leases::{guest_address, last_end};
use crate::mac::MacAddress;

#[cfg(test)]
#[path = "relay_tests.rs"]
mod relay_tests;

/// The most bytes the relay holds of what a client sends before the guest is reachable.
const EARLY_BOUND: usize = 64 << 10;

/// The guest's SSH port.
pub const SSH_PORT: u16 = 22;

/// A running relay. Its connections are served for as long as the process lives.
pub struct Relay {
    address: SocketAddr,
    _watcher: RecommendedWatcher,
}

impl Relay {
    /// Listens on `127.0.0.1:0` and forwards each connection to `guest_port` at the address the lease file `leases`
    /// gives `mac`.
    pub fn start(baseline: LeaseBaseline, guest_port: u16) -> io::Result<Relay> {
        let lease = Arc::new(LeaseWatch::new(baseline));
        let directory = lease
            .baseline
            .file
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the lease file has no directory"))?;
        let on_change = lease.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            if let Err(e) = result {
                crate::log!("relay: watching the lease file failed: {e}");
            }
            on_change.wake();
        })
        .map_err(io::Error::other)?;
        watcher
            .watch(directory, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        std::thread::Builder::new().name("relay".to_owned()).spawn(move || {
            loop {
                let client = next_connection("relay", || listener.accept().map(|(client, _)| client));
                let lease = lease.clone();
                // A connection that gets no thread is closed with the closure that holds it.
                if let Err(e) = std::thread::Builder::new().spawn(move || serve(client, &lease, guest_port)) {
                    crate::log!("relay: cannot serve a connection: {e}");
                }
            }
        })?;
        Ok(Relay {
            address,
            _watcher: watcher,
        })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

/// Forwards `client` to the guest once it has a lease. A guest that refuses ends the connection, as a closed port
/// would.
fn serve(client: TcpStream, lease: &Arc<LeaseWatch>, guest_port: u16) {
    let upward = Arc::new(Upward::new());
    let reading = match client.try_clone().and_then(|reader| {
        let upward = upward.clone();
        let lease = lease.clone();
        std::thread::Builder::new().spawn(move || log_carried(upward.carry(reader, &lease)))
    }) {
        Ok(reading) => reading,
        Err(e) => return crate::log!("relay: cannot serve a connection: {e}"),
    };
    let address = match lease.wait(|| upward.ended()) {
        Ok(Some(address)) => address,
        Ok(None) => return,
        Err(e) => return end(&upward, &client, Some(&e)),
    };
    let guest = match TcpStream::connect((address, guest_port)) {
        Ok(guest) => guest,
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return end(&upward, &client, None),
        Err(e) => {
            return end(
                &upward,
                &client,
                Some(&format!("cannot connect to {address}:{guest_port}: {e}")),
            );
        }
    };
    let guest_reader = match guest.try_clone() {
        Ok(reader) => reader,
        Err(e) => {
            return end(
                &upward,
                &client,
                Some(&format!("cannot share the guest's connection: {e}")),
            );
        }
    };
    if !upward.relay_to(guest, &client) {
        return;
    }
    pipe(guest_reader, client, "guest to client");
    let _ = reading.join();
}

/// Logs why the client's direction of a connection ended, unless it ended as connections do.
fn log_carried(outcome: CarryOutcome) {
    let why = match outcome {
        CarryOutcome::Ended => return,
        CarryOutcome::Overflowed => {
            format!("the client sent more than {EARLY_BOUND} bytes before the guest was reachable")
        }
        CarryOutcome::Unreadable(e) => format!("cannot read the client: {e}"),
    };
    crate::log!("relay: {why}");
}

/// Ends a connection before it is relayed, logging `why`. The thread reading the client sees the end at its next read,
/// which closing the client's socket brings.
fn end(upward: &Upward, client: &TcpStream, why: Option<&str>) {
    upward.end();
    let _ = client.shutdown(Shutdown::Both);
    if let Some(why) = why {
        crate::log!("relay: {why}");
    }
}

/// Copies `from` to `to` until `from` ends, however it ends, then ends `to`'s writing half. An error ending the copy
/// is logged with `direction` (a reset included: it is how a guest's sshd refuses a connection it cannot serve yet).
fn pipe(mut from: impl Read, mut to: TcpStream, direction: &str) {
    if let Err(e) = io::copy(&mut from, &mut to) {
        crate::log!("relay: {direction}: {e}");
    }
    // `NotConnected`: the socket is already gone, so there is nothing left to end.
    if let Err(e) = to.shutdown(Shutdown::Write)
        && e.kind() != io::ErrorKind::NotConnected
    {
        crate::log!("relay: {direction}: cannot end the connection: {e}");
    }
}

/// The client's direction of a connection. One thread reads the client from the start: it holds what the client sends
/// until the guest is reachable, then forwards it.
struct Upward(Mutex<UpwardState>);

enum UpwardState {
    /// No guest yet: what the client has sent so far.
    Waiting(Vec<u8>),
    /// No guest yet, and the client has ended its sending side: what it sent.
    Sent(Vec<u8>),
    /// The guest, which the reading thread takes at its next read.
    Relaying(TcpStream),
    /// The connection ended before it was relayed, or the reading thread has taken the guest.
    Over,
}

impl Upward {
    fn new() -> Upward {
        Upward(Mutex::new(UpwardState::Waiting(Vec::new())))
    }

    /// Whether the client ended before the connection was relayed: it hung up, failed or sent too much.
    fn ended(&self) -> bool {
        matches!(*self.0.lock().unwrap(), UpwardState::Sent(_) | UpwardState::Over)
    }

    fn end(&self) {
        *self.0.lock().unwrap() = UpwardState::Over;
    }

    /// Sends `guest` what `client` has sent so far and hands it to the reading thread; whether the connection is
    /// still there to relay. A failed send ends the connection.
    fn relay_to(&self, mut guest: TcpStream, client: &TcpStream) -> bool {
        let mut state = self.0.lock().unwrap();
        let (early, sent) = match std::mem::replace(&mut *state, UpwardState::Over) {
            UpwardState::Waiting(early) => (early, false),
            UpwardState::Sent(early) => (early, true),
            UpwardState::Relaying(_) | UpwardState::Over => return false,
        };
        let written = guest.write_all(&early);
        match written.and_then(|()| if sent { guest.shutdown(Shutdown::Write) } else { Ok(()) }) {
            Ok(()) if !sent => *state = UpwardState::Relaying(guest),
            Ok(()) => {}
            Err(e) => {
                drop(state);
                end(
                    self,
                    client,
                    Some(&format!("cannot send the guest what the client sent: {e}")),
                );
                return false;
            }
        }
        true
    }

    /// Reads `client` until the connection ends: into the early bytes until the guest is reachable, then to the guest.
    /// The end of the client's sending side, a failed read or too many early bytes before then wake `lease`'s waits.
    fn carry(&self, mut client: TcpStream, lease: &LeaseWatch) -> CarryOutcome {
        let mut chunk = [0; 8192];
        loop {
            let read = match client.read(&mut chunk) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                read => read,
            };
            let mut state = self.0.lock().unwrap();
            match std::mem::replace(&mut *state, UpwardState::Over) {
                UpwardState::Waiting(mut early) => {
                    let outcome = match read {
                        Ok(0) => {
                            *state = UpwardState::Sent(early);
                            CarryOutcome::Ended
                        }
                        Ok(n) if early.len() + n <= EARLY_BOUND => {
                            early.extend_from_slice(&chunk[..n]);
                            *state = UpwardState::Waiting(early);
                            continue;
                        }
                        Ok(_) => CarryOutcome::Overflowed,
                        Err(e) => CarryOutcome::Unreadable(e),
                    };
                    drop(state);
                    lease.wake();
                    return outcome;
                }
                UpwardState::Relaying(guest) => {
                    drop(state);
                    return match read {
                        Ok(n) => {
                            pipe((&chunk[..n]).chain(client), guest, "client to guest");
                            CarryOutcome::Ended
                        }
                        Err(e) => {
                            let _ = guest.shutdown(Shutdown::Write);
                            CarryOutcome::Unreadable(e)
                        }
                    };
                }
                UpwardState::Sent(_) | UpwardState::Over => return CarryOutcome::Ended,
            }
        }
    }
}

/// How [`Upward::carry`] ended.
#[derive(Debug)]
enum CarryOutcome {
    /// The client ended its sending side, or the connection ended, before it was relayed or after.
    Ended,
    /// The client sent more than [`EARLY_BOUND`] bytes before the guest was reachable.
    Overflowed,
    /// Reading the client failed.
    Unreadable(io::Error),
}

/// The lease file and the guest's MAC, with the end of the guest's lease as the file held it before its VM started: a
/// lease that ends no later is a previous run's, whose address may be another VM's now.
pub struct LeaseBaseline {
    file: PathBuf,
    mac: MacAddress,
    ends: u64,
}

impl LeaseBaseline {
    /// Reads the lease file `file` for `mac`; a file that does not exist holds no lease.
    pub fn read(file: &Path, mac: MacAddress) -> io::Result<LeaseBaseline> {
        let ends = match std::fs::read_to_string(file) {
            Ok(text) => last_end(&text, mac).unwrap_or(0),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok(LeaseBaseline {
            file: file.to_owned(),
            mac,
            ends,
        })
    }
}

/// The guest's lease file, and the changes the OS reports to it.
struct LeaseWatch {
    baseline: LeaseBaseline,
    /// The number of wakes so far: changes reported to the file, and connections that ended while waiting.
    wakes: Mutex<u64>,
    woken: Condvar,
}

impl LeaseWatch {
    fn new(baseline: LeaseBaseline) -> LeaseWatch {
        LeaseWatch {
            baseline,
            wakes: Mutex::new(0),
            woken: Condvar::new(),
        }
    }

    /// Wakes the connections waiting for a lease to check again.
    fn wake(&self) {
        *self.wakes.lock().unwrap() += 1;
        self.woken.notify_all();
    }

    /// The address of the guest's current lease as the file holds it now: one that ends after both the clock's now and
    /// the end of the lease the guest had before its VM started.
    fn current(&self) -> Result<Option<Ipv4Addr>, String> {
        let LeaseBaseline { file, mac, ends } = &self.baseline;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is past the epoch")
            .as_secs();
        match std::fs::read_to_string(file) {
            Ok(text) => Ok(guest_address(&text, *mac, now.max(*ends))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", file.display())),
        }
    }

    /// The address of the guest's current lease, once the file has one; `None` if `ended` holds while it has none.
    /// Both are checked again after each wake.
    fn wait(&self, ended: impl Fn() -> bool) -> Result<Option<Ipv4Addr>, String> {
        let mut wakes = self.wakes.lock().unwrap();
        loop {
            // Counted before the checks, so a wake during them is waited past, not lost.
            let seen = *wakes;
            drop(wakes);
            if let Some(address) = self.current()? {
                return Ok(Some(address));
            }
            if ended() {
                return Ok(None);
            }
            wakes = self
                .woken
                .wait_while(self.wakes.lock().unwrap(), |now| *now == seen)
                .unwrap();
        }
    }
}
