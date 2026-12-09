//! The SSH relay: a loopback port whose connections are forwarded to the guest's SSH port at its NAT address. The
//! address comes from the DHCP lease file by the guest's MAC, from a lease that has not expired and was not already there
//! before the VM started. A connection that arrives before the guest has such a lease waits for it, and the lease file
//! is read again each time the OS reports a change to its directory. The wait has no bound of its own: devvm's
//! readiness wait, which holds the connection, is its failure bound.

use std::io;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::leases::{guest_address, last_end};
use crate::mac::MacAddress;

#[cfg(test)]
#[path = "relay_tests.rs"]
mod relay_tests;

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
                eprintln!("relay: watching the lease file failed: {e}");
            }
            on_change.change();
        })
        .map_err(io::Error::other)?;
        watcher
            .watch(directory, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        std::thread::spawn(move || {
            let closes = Arc::new(Closes::default());
            loop {
                match listener.accept() {
                    Ok((client, _)) => {
                        let lease = lease.clone();
                        let closing = Closing(closes.clone());
                        std::thread::spawn(move || {
                            serve(client, &lease, guest_port);
                            drop(closing);
                        });
                    }
                    Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
                    Err(e) => {
                        // Persistent, such as out of descriptors: retried once a connection closes.
                        eprintln!("relay: accept failed: {e}");
                        closes.wait_for_next();
                    }
                }
            }
        });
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
fn serve(client: TcpStream, lease: &LeaseWatch, guest_port: u16) {
    let address = match lease.wait() {
        Ok(address) => address,
        Err(e) => return eprintln!("relay: {e}"),
    };
    let guest = match TcpStream::connect((address, guest_port)) {
        Ok(guest) => guest,
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return,
        Err(e) => return eprintln!("relay: cannot connect to {address}:{guest_port}: {e}"),
    };
    let (Ok(client_reader), Ok(guest_reader)) = (client.try_clone(), guest.try_clone()) else {
        return eprintln!("relay: cannot share a connection between its two directions");
    };
    let upward = std::thread::spawn(move || pipe(client_reader, guest));
    pipe(guest_reader, client);
    let _ = upward.join();
}

/// Copies `from` to `to` until `from` ends, then ends `to`'s writing half.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    if let Err(e) = io::copy(&mut from, &mut to)
        .map(drop)
        .and_then(|()| to.shutdown(Shutdown::Write))
        && !matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected
        )
    {
        eprintln!("relay: {e}");
    }
}

/// The number of the relay's connections that have closed.
#[derive(Default)]
struct Closes {
    count: Mutex<u64>,
    changed: Condvar,
}

impl Closes {
    /// Waits until another connection closes.
    fn wait_for_next(&self) {
        let count = self.count.lock().unwrap();
        let seen = *count;
        let _closed = self.changed.wait_while(count, |count| *count == seen).unwrap();
    }
}

/// Counts its connection as closed when dropped.
struct Closing(Arc<Closes>);

impl Drop for Closing {
    fn drop(&mut self) {
        *self.0.count.lock().unwrap() += 1;
        self.0.changed.notify_all();
    }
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
    /// The number of changes reported so far.
    changes: Mutex<u64>,
    changed: Condvar,
}

impl LeaseWatch {
    fn new(baseline: LeaseBaseline) -> LeaseWatch {
        LeaseWatch {
            baseline,
            changes: Mutex::new(0),
            changed: Condvar::new(),
        }
    }

    /// Counts a change to the lease file and wakes the connections waiting for a lease.
    fn change(&self) {
        *self.changes.lock().unwrap() += 1;
        self.changed.notify_all();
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

    /// The address of the guest's current lease, once the file has one. The file is read again after each change.
    fn wait(&self) -> Result<Ipv4Addr, String> {
        let mut changes = self.changes.lock().unwrap();
        loop {
            // Counted before the read, so a change during it is waited past, not lost.
            let seen = *changes;
            drop(changes);
            if let Some(address) = self.current()? {
                return Ok(address);
            }
            changes = self
                .changed
                .wait_while(self.changes.lock().unwrap(), |now| *now == seen)
                .unwrap();
        }
    }
}
