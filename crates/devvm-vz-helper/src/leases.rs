//! macOS's DHCP server's lease file, `/var/db/dhcpd_leases`, where a NAT guest's address is found by its MAC. Each
//! lease is a block of `key=value` lines between a `{` line and a `}` line. The keys read are `ip_address`, `hw_address`
//! (`1,<mac>`, 1 being Ethernet) and `lease`, its end in hex seconds. The others are skipped: `name` is the host name the
//! guest gave, braces included, which bootpd writes on one line.

use std::net::Ipv4Addr;
use std::str::FromStr;

use crate::mac::MacAddress;

#[cfg(test)]
#[path = "leases_tests.rs"]
mod leases_tests;

/// The lease file macOS's DHCP server writes for NAT guests.
pub const LEASES: &str = "/var/db/dhcpd_leases";

/// The address of the lease for `mac` in the lease file `text` that ends last, if it ends after `after` (seconds since
/// the epoch, the file's clock).
pub fn guest_address(text: &str, mac: MacAddress, after: u64) -> Option<Ipv4Addr> {
    last(text, mac)
        .filter(|lease| lease.ends > after)
        .map(|lease| lease.address)
}

/// When the lease for `mac` in the lease file `text` that ends last ends; `None` if the file has no lease for it.
pub fn last_end(text: &str, mac: MacAddress) -> Option<u64> {
    last(text, mac).map(|lease| lease.ends)
}

fn last(text: &str, mac: MacAddress) -> Option<Lease> {
    leases(text)
        .into_iter()
        .filter(|lease| lease.mac == mac)
        .max_by_key(|lease| lease.ends)
}

/// The leases of the lease file `text`, from its blocks that have an address, an Ethernet MAC and an end.
fn leases(text: &str) -> Vec<Lease> {
    let mut leases = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.lines().map(str::trim) {
        match line {
            "{" => block = Some(Vec::new()),
            "}" => leases.extend(block.take().and_then(|lines| Lease::parse(&lines))),
            line => block.iter_mut().for_each(|lines| lines.push(line)),
        }
    }
    leases
}

struct Lease {
    address: Ipv4Addr,
    mac: MacAddress,
    /// Seconds since the epoch.
    ends: u64,
}

impl Lease {
    /// A lease from the trimmed lines of one block; `None` if it lacks an address, an Ethernet MAC or an end.
    fn parse(lines: &[&str]) -> Option<Lease> {
        let mut address = None;
        let mut mac = None;
        let mut ends = None;
        for line in lines {
            match line.split_once('=') {
                Some(("ip_address", value)) => address = Ipv4Addr::from_str(value).ok(),
                Some(("hw_address", value)) => {
                    mac = value
                        .strip_prefix("1,")
                        .and_then(|text| MacAddress::from_str(text).ok());
                }
                Some(("lease", value)) => {
                    ends = value
                        .strip_prefix("0x")
                        .and_then(|hex| u64::from_str_radix(hex, 16).ok());
                }
                _ => {}
            }
        }
        Some(Lease {
            address: address?,
            mac: mac?,
            ends: ends?,
        })
    }
}
