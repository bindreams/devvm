//! The SSH relay: a loopback port whose connections are forwarded to the guest's SSH port at its NAT address. The
//! address comes from the DHCP lease file by the guest's MAC; a connection that arrives before the guest has a lease
//! waits for it, and the lease file is read again each time the OS reports a change to its directory. The wait has no
//! bound of its own: devvm's readiness wait, which holds the connection, is its failure bound.

use std::io;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::leases::guest_address;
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
    pub fn start(leases: &Path, mac: MacAddress, guest_port: u16) -> io::Result<Relay> {
        let lease = Arc::new(LeaseWatch {
            file: leases.to_owned(),
            mac,
            lookup: Mutex::new(Lookup::Waiting),
            changed: Condvar::new(),
        });
        let directory = leases
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the lease file has no directory"))?;
        let on_change = lease.clone();
        let mut watcher = notify::recommended_watcher(move |_| on_change.read()).map_err(io::Error::other)?;
        watcher
            .watch(directory, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;
        // After the watch is in place, so a change between this read and the first event is not lost.
        lease.read();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        std::thread::spawn(move || {
            for client in listener.incoming() {
                match client {
                    Ok(client) => {
                        let lease = lease.clone();
                        std::thread::spawn(move || serve(client, &lease, guest_port));
                    }
                    Err(e) => eprintln!("relay: accept failed: {e}"),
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
        Err(_) => return,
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
    let _ = io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

enum Lookup {
    Waiting,
    Found(Ipv4Addr),
    Failed(String),
}

/// The guest's lease, as of the last read of the lease file.
struct LeaseWatch {
    file: PathBuf,
    mac: MacAddress,
    lookup: Mutex<Lookup>,
    changed: Condvar,
}

impl LeaseWatch {
    /// Reads the lease file and wakes the connections waiting for a lease. The read is under the lock, so the last
    /// lookup stored is from the last read.
    fn read(&self) {
        let mut lookup = self.lookup.lock().unwrap();
        *lookup = match std::fs::read_to_string(&self.file) {
            Ok(text) => guest_address(&text, self.mac).map_or(Lookup::Waiting, Lookup::Found),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Lookup::Waiting,
            Err(e) => Lookup::Failed(format!("cannot read {}: {e}", self.file.display())),
        };
        self.changed.notify_all();
    }

    fn wait(&self) -> Result<Ipv4Addr, String> {
        let mut lookup = self.lookup.lock().unwrap();
        loop {
            match &*lookup {
                Lookup::Found(address) => return Ok(*address),
                Lookup::Failed(why) => return Err(why.clone()),
                Lookup::Waiting => lookup = self.changed.wait(lookup).unwrap(),
            }
        }
    }
}
