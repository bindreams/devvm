//! The guest's MAC address: derived from the VM's machine identifier, so each instance has its own and keeps it.

use std::str::FromStr;

use sha2::{Digest, Sha256};

#[cfg(test)]
#[path = "mac_tests.rs"]
mod mac_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddress([u8; 6]);

impl MacAddress {
    /// The first six bytes of the SHA-256 of `id`, made a locally administered unicast address.
    pub fn from_machine_id(id: &[u8]) -> MacAddress {
        let digest = Sha256::digest(id);
        let mut octets = [0; 6];
        octets.copy_from_slice(&digest[..6]);
        octets[0] = (octets[0] & !0b01) | 0b10;
        MacAddress(octets)
    }

    pub fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl std::fmt::Display for MacAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// Six colon-separated octets of one or two hex digits each: macOS's lease file drops leading zeros.
impl FromStr for MacAddress {
    type Err = String;

    fn from_str(text: &str) -> Result<MacAddress, String> {
        let invalid = || format!("{text:?} is not a MAC address");
        let mut octets = [0; 6];
        let mut parts = text.split(':');
        for octet in &mut octets {
            let part = parts.next().ok_or_else(invalid)?;
            if !(1..=2).contains(&part.len()) || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *octet = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
        }
        match parts.next() {
            Some(_) => Err(invalid()),
            None => Ok(MacAddress(octets)),
        }
    }
}
