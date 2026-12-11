//! devvm's half of the helper's control protocol: one JSON object per line, devvm sending requests and reading events.
//! `devvm-vz-helper`'s `protocol.rs` is the contract; devvm keeps its own types because it is published and the helper
//! is not, and `control_tests.rs` holds the two to one wire form.

use serde::{Deserialize, Serialize};

use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "control_tests.rs"]
mod control_tests;

/// Virtualization.framework's `VZErrorVirtualMachineLimitExceeded`: the host runs as many macOS VMs as it allows.
const VZ_VM_LIMIT_EXCEEDED: i64 = 6;

/// The text of [`VZ_VM_LIMIT_EXCEEDED`].
pub(crate) const TWO_VM_LIMIT: &str = "macOS allows two running macOS VMs; stop one of them";

/// What devvm asks the helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Request {
    /// Start the VM. Answered by `relay` (when the helper runs with `--relay`) and then `running`, or by `error`.
    Start,
    /// End the VM and the helper. Answered by `stopped`.
    Kill,
}

impl Request {
    /// The request as one line of the protocol.
    pub(crate) fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a request serializes");
        line.push('\n');
        line
    }
}

/// What the helper tells devvm.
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
