//! The control socket's wire protocol: one JSON object per line. devvm connects and sends [`Request`]s; the helper
//! answers with [`Event`]s.
//!
//! The helper serves one connection at a time, until the client closes its sending side. Each request's answers go
//! only to the connection that sent it, and nowhere once that connection has ended. The other events, `progress` and
//! the helper's last event, go to the connection being served. Lines are carried out in the order they came, and a line
//! that is not a request is answered with an `error`; so answers keep that order, except that `start` and `attach_usb`
//! report their success once the VM has done what they ask.
//!
//! The helper holds at most [`CONNECTION_BOUND`] bytes for a connection, and reads from it only while it holds less. It
//! closes the connection, possibly within a line, when an event does not fit, or when one request line fills the bound.
//!
//! The helper creates the socket at `--control`, which must not exist, and removes it before its last event. It exits
//! once that event is written to the connection being served, or that connection has ended: a client that stops
//! reading with its socket full holds the helper until then, so devvm reads each connection to its end. Every `error`
//! also goes to stderr, and so does a last event that no connection takes. After a helper is killed by a signal, devvm
//! removes the socket, and the files an install made in the bundle.
//!
//! A helper in `run` mode whose bundle or configuration cannot run answers the first request, whatever it asks, with an
//! `error` that says why, and ends with status 1.
//!
//! The helper writes the line of its last event to the file `--ending` too, before it sends it: devvm reads there how a
//! helper ended whose exit status and connection it does not have. The file must not exist, and appears whole or not at
//! all; devvm removes the one of the directory's last helper once that helper and its VM have ended, and before it
//! starts the next. A helper that a `kill` request or a signal ends writes none, so a VM that was ended by force never
//! looks like one whose guest shut down; one that cannot write the file logs why.
//!
//! devvm runs only the helper of its own version. An older one, which `vz_helper.path` may name, refuses `--ending` as
//! an unknown argument and exits before it listens: the VM does not start, and devvm's error quotes the refusal.
//!
//! `kill` answers `stopped` and ends the helper (status 0) in every other state but an install in progress, where it
//! removes the files the install made, answers `error` and ends the helper with status 1. Either end ends the VM: it
//! runs in a process of Virtualization.framework's that ends with the helper, and may outlive the helper's last event
//! and the helper itself. Until it has exited it counts toward the host's limit of two macOS VMs.
//!
//! The helper holds `--serial-log` with an exclusive lock (`flock`) from before its VM is made until it exits, and hands
//! that open file to the VM's process, which holds the lock until it exits. However the helper ends (`stopped`,
//! `installed`, `error` or a signal), a blocking `flock` on the serial log returns once both processes have exited;
//! devvm takes one before it counts a VM as ended. A helper whose serial log another process holds locked waits until
//! it is free.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::args::Disk;

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod protocol_tests;

/// The most bytes the helper holds for one connection: the request line it is reading, the requests it has read and not
/// yet carried out, and the events not yet sent.
pub const CONNECTION_BOUND: usize = 1 << 20;

/// The value of Virtualization.framework's `VZErrorDomain`.
pub const VZ_ERROR_DOMAIN: &str = "VZErrorDomain";

/// Virtualization.framework's `VZErrorInvalidVirtualMachineConfiguration`: it refused the VM's configuration.
pub const VZ_INVALID_CONFIGURATION: i64 = 2;

/// Virtualization.framework's `VZErrorVirtualMachineLimitExceeded`: the host runs as many macOS VMs as it allows.
pub const VZ_VM_LIMIT_EXCEEDED: i64 = 6;

/// What a failure of `domain` and `code` adds for a VM with the extra `disks`: their paths, when the framework refused
/// the configuration, since its message names no disk and another running VM may hold one. `None` otherwise.
pub fn extra_disks_note(domain: &str, code: i64, disks: &[Disk]) -> Option<String> {
    if domain != VZ_ERROR_DOMAIN || code != VZ_INVALID_CONFIGURATION || disks.is_empty() {
        return None;
    }
    let paths: Vec<_> = disks.iter().map(|disk| disk.path.display().to_string()).collect();
    Some(format!(
        "a disk may be attached to another running VM: {}",
        paths.join(", ")
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provision: Option<Provision>,
    },
    Kill,
    State,
    AttachUsb {
        disk: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provision {
    pub user: String,
    pub password: Password,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Password(String);

impl Password {
    pub fn new(text: String) -> Password {
        Password(text)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(..)")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Relay {
        port: u16,
    },
    Running,
    Stopped,
    UsbAttached,
    Progress {
        fraction: Fraction,
    },
    Installed,
    /// A request failed, or the VM did. `errors` are Apple's: the `NSError` whose text begins `message`, and then every
    /// one beneath it. A failure of the helper's own has none.
    Error {
        message: String,
        errors: Vec<NsError>,
    },
    State {
        state: VmState,
        relay: Option<u16>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NsError {
    pub domain: String,
    pub code: i64,
    pub text: String,
}

/// `message` with `errors`, both as [`Event::Error`] has them, for a log: `message [domain code; domain code: text; …]`.
/// devvm writes them alike.
pub fn with_errors(message: &str, errors: &[NsError]) -> String {
    let [first, beneath @ ..] = errors else {
        return message.to_owned();
    };
    let mut described = format!("{message} [{} {}", first.domain, first.code);
    for NsError { domain, code, text } in beneath {
        described += &format!("; {domain} {code}: {text}");
    }
    described.push(']');
    described
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Created,
    Starting,
    Running,
    Installing,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Fraction(f64);

impl Fraction {
    pub fn new(value: f64) -> Option<Fraction> {
        (0.0..=1.0).contains(&value).then_some(Fraction(value))
    }
    pub fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Fraction {
    type Error = String;
    fn try_from(value: f64) -> Result<Fraction, String> {
        Fraction::new(value).ok_or_else(|| format!("{value} is not between 0 and 1"))
    }
}

impl From<Fraction> for f64 {
    fn from(fraction: Fraction) -> f64 {
        fraction.0
    }
}

impl Event {
    /// The event as one line of the protocol.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("an event serializes");
        line.push('\n');
        line
    }
}
