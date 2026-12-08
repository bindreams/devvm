//! The control socket's wire protocol: one JSON object per line. devvm connects and sends [`Request`]s; the helper
//! answers with [`Event`]s.
//!
//! The helper serves one connection at a time and drops one that does not take its events as fast as they come. It
//! creates the socket at `--control`, which must not exist, and removes it before its last event; a socket left by a
//! helper that was killed is devvm's to remove before the next launch.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod protocol_tests;

/// The value of Virtualization.framework's `VZErrorDomain`.
pub const VZ_ERROR_DOMAIN: &str = "VZErrorDomain";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provision: Option<Provision>,
    },
    Stop,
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
    Relay { port: u16 },
    Running,
    Stopped,
    UsbAttached,
    Progress { fraction: Fraction },
    Installed,
    Error { vz_code: Option<i64>, message: String },
    State { state: VmState, relay: Option<u16> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Created,
    Starting,
    Running,
    Stopping,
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
    /// The event of a failed VZ call, from its `NSError`: `vz_code` is the error's code when the error is
    /// Virtualization.framework's own.
    pub fn from_error(domain: &str, code: i64, message: String) -> Event {
        Event::Error {
            vz_code: (domain == VZ_ERROR_DOMAIN).then_some(code),
            message,
        }
    }

    /// The event as one line of the protocol.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("an event serializes");
        line.push('\n');
        line
    }
}
