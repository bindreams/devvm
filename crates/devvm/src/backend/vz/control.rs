//! devvm's half of the helper's control protocol: one JSON object per line, devvm sending requests and reading events.
//! `devvm-vz-helper`'s `protocol.rs` is the contract; devvm keeps its own types because it is published and the helper
//! is not, and `control_tests.rs` holds the two to one wire form.

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use super::backend::PROGRAM;
use crate::backend::FileClaim;
use crate::backend::qemu::qmp::{QmpEndpoint, connect_control, is_closed, is_whole_line};
use crate::host::{Host, Link, ProcessWatch};
use crate::progress::Progress;
use crate::store::lock::FileLock;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "control_tests.rs"]
mod control_tests;

/// Virtualization.framework's `VZErrorVirtualMachineLimitExceeded`: the host runs as many macOS VMs as it allows. The
/// helper's protocol names the same value (held to it by a test).
const VZ_VM_LIMIT_EXCEEDED: i64 = 6;

/// The text of [`VZ_VM_LIMIT_EXCEEDED`].
pub(crate) const TWO_VM_LIMIT: &str = "macOS allows two running macOS VMs; stop one of them";

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Request {
    /// Start the VM: run it, answered by `relay` (when the helper runs with `--relay`) and then `running`, or by
    /// `error`; or install it, answered by `progress` events and then `installed`, or by `error`.
    Start {
        #[serde(skip_serializing_if = "Option::is_none")]
        provision: Option<Provision>,
    },
    /// End the VM and the helper. Answered by `stopped`.
    Kill,
    /// Plug the raw image at `disk` into the running VM as a USB mass storage device. Answered by `usb_attached` once
    /// the VM has it, or by `error`.
    AttachUsb { disk: String },
}

/// The account a freshly installed macOS guest is given at its first start, with Remote Login on.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Provision {
    pub user: String,
    #[serde(serialize_with = "expose")]
    pub password: SecretString,
}

fn expose<S: serde::Serializer>(password: &SecretString, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(password.expose_secret())
}

impl Request {
    pub(crate) fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a request serializes");
        line.push('\n');
        line
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event {
    /// The loopback port that reaches the guest's SSH port.
    Relay {
        port: u16,
    },
    Running,
    Stopped,
    UsbAttached,
    Progress {
        fraction: f64,
    },
    Installed,
    /// A request failed; `vz_code` is the code of Virtualization.framework's own errors.
    Error {
        vz_code: Option<i64>,
        message: String,
    },
    State {
        state: String,
        relay: Option<u16>,
    },
}

impl Event {
    /// The event a whole `line` holds; `Internal`, quoting the line, when it holds none.
    pub(crate) fn parse(line: &str) -> Result<Event> {
        serde_json::from_str(line).map_err(|e| {
            Error::new(
                ErrorKind::Internal,
                format!(
                    "the VZ helper sent a line that is not an event ({e}): {}",
                    line.trim_end()
                ),
            )
        })
    }
}

/// The error an `error` event stands for: the two-VM limit is `Unavailable` with [`TWO_VM_LIMIT`]; any other failure is
/// `Io` with the helper's message.
pub(crate) fn error_of(vz_code: Option<i64>, message: &str) -> Error {
    if vz_code == Some(VZ_VM_LIMIT_EXCEEDED) {
        return Error::new(ErrorKind::Unavailable, format!("{TWO_VM_LIMIT} ({message})"));
    }
    Error::new(ErrorKind::Io, format!("the VZ helper failed: {message}"))
}

/// A connection to a helper's control socket, which holds the lock of its sessions for its life.
pub(crate) struct Session {
    reader: BufReader<Box<dyn Link>>,
    endpoint: QmpEndpoint,
    _lock: FileLock,
}

impl Session {
    /// Connects as [`connect_control`] does: waiting for the helper to listen for as long as `process` runs.
    pub(crate) fn connect(
        host: &dyn Host,
        endpoint: &QmpEndpoint,
        claim: &FileClaim,
        process: &Arc<dyn ProcessWatch>,
        progress: &dyn Progress,
    ) -> Result<Session> {
        let (link, lock) = connect_control(host, endpoint, claim, process, progress, PROGRAM, None)?;
        Ok(Session {
            reader: BufReader::new(link),
            endpoint: endpoint.clone(),
            _lock: lock,
        })
    }

    /// Sends `request`. A helper that has closed the connection is `ConnectionLost`.
    pub(crate) fn send(&mut self, request: &Request) -> Result<()> {
        let link = self.reader.get_mut();
        link.write_all(request.to_line().as_bytes())
            .and_then(|()| link.flush())
            .map_err(|e| {
                let kind = if is_closed(&e) {
                    ErrorKind::ConnectionLost
                } else {
                    ErrorKind::Io
                };
                Error::io(
                    kind,
                    format!(
                        "cannot send {request:?} to the {PROGRAM}'s socket {}",
                        self.endpoint.path().display()
                    ),
                    e,
                )
            })
    }

    /// The next event, or `None` once the helper has closed the connection: a last line without its newline is a
    /// connection lost mid-write, not an event.
    pub(crate) fn next(&mut self) -> Result<Option<Event>> {
        let mut line = String::new();
        let read = match self.reader.read_line(&mut line) {
            Ok(read) => read,
            Err(e) if is_closed(&e) => 0,
            Err(e) => {
                return Err(Error::io(
                    ErrorKind::Io,
                    format!(
                        "cannot read from the {PROGRAM}'s socket {}",
                        self.endpoint.path().display()
                    ),
                    e,
                ));
            }
        };
        if !is_whole_line(read, &line) {
            return Ok(None);
        }
        Event::parse(&line).map(Some)
    }
}

/// The relay port of a start whose events `next` reads, `None` when the helper runs no relay: the helper answers
/// `start` with `relay` (when it relays) and then `running`, or with `error`. A connection that ends first is
/// `ConnectionLost`.
pub(crate) fn started(next: &mut dyn FnMut() -> Result<Option<Event>>) -> Result<Option<u16>> {
    let mut relay = None;
    loop {
        match next()? {
            Some(Event::Relay { port }) => relay = Some(port),
            Some(Event::Running) => return Ok(relay),
            Some(Event::Error { vz_code, message }) => return Err(error_of(vz_code, &message)),
            Some(other) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("the {PROGRAM} answered start with {other:?}"),
                ));
            }
            None => {
                return Err(Error::new(
                    ErrorKind::ConnectionLost,
                    format!("the {PROGRAM} closed its control socket before the VM ran"),
                ));
            }
        }
    }
}

/// Reads the answer to an `attach_usb` that was sent: `usb_attached`, or `error`. A VM that stops first, or a connection
/// that ends first, is `ConnectionLost`: the helper exits or has exited.
pub(crate) fn usb_attached(next: &mut dyn FnMut() -> Result<Option<Event>>) -> Result<()> {
    match next()? {
        Some(Event::UsbAttached) => Ok(()),
        Some(Event::Error { vz_code, message }) => Err(error_of(vz_code, &message)),
        Some(Event::Stopped) => Err(Error::new(
            ErrorKind::ConnectionLost,
            "the VM stopped before the disk was attached",
        )),
        Some(other) => Err(Error::new(
            ErrorKind::Internal,
            format!("the {PROGRAM} answered attach_usb with {other:?}"),
        )),
        None => Err(Error::new(
            ErrorKind::ConnectionLost,
            format!("the {PROGRAM} closed its control socket before the disk was attached"),
        )),
    }
}

/// Reads the events of an install whose start was sent, until it has finished: `progress` goes to `report`, and the
/// helper answers `installed` or `error`. A connection that ends first is `ConnectionLost`.
pub(crate) fn installed(next: &mut dyn FnMut() -> Result<Option<Event>>, report: &mut dyn FnMut(f64)) -> Result<()> {
    loop {
        match next()? {
            Some(Event::Progress { fraction }) => report(fraction),
            Some(Event::Installed) => return Ok(()),
            Some(Event::Error { vz_code, message }) => return Err(error_of(vz_code, &message)),
            Some(other) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("the {PROGRAM} answered an install with {other:?}"),
                ));
            }
            None => {
                return Err(Error::new(
                    ErrorKind::ConnectionLost,
                    format!("the {PROGRAM} closed its control socket before the install finished"),
                ));
            }
        }
    }
}
