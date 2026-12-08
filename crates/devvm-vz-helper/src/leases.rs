//! macOS's DHCP server's lease file, `/var/db/dhcpd_leases`, where a NAT guest's address is found by its MAC. Each
//! lease is a `{ ... }` block of `key=value` lines: `ip_address`, `hw_address` (`1,<mac>`, 1 being Ethernet) and
//! `lease`, its end in hex seconds.

use std::net::Ipv4Addr;
use std::str::FromStr;

use crate::mac::MacAddress;

#[cfg(test)]
#[path = "leases_tests.rs"]
mod leases_tests;

/// The lease file macOS's DHCP server writes for NAT guests.
pub const LEASES: &str = "/var/db/dhcpd_leases";

/// The address of the lease for `mac` in the lease file `text`, the one that ends last if there are several.
pub fn guest_address(text: &str, mac: MacAddress) -> Option<Ipv4Addr> {
    text.split('{')
        .filter_map(|block| Lease::parse(block.split('}').next().unwrap_or_default()))
        .filter(|lease| lease.mac == mac)
        .max_by_key(|lease| lease.ends)
        .map(|lease| lease.address)
}

struct Lease {
    address: Ipv4Addr,
    mac: MacAddress,
    ends: u64,
}

impl Lease {
    /// A lease from the lines of one block; `None` if it lacks an address or an Ethernet MAC.
    fn parse(block: &str) -> Option<Lease> {
        let mut address = None;
        let mut mac = None;
        let mut ends = 0;
        for line in block.lines() {
            match line.trim().split_once('=') {
                Some(("ip_address", value)) => address = Ipv4Addr::from_str(value).ok(),
                Some(("hw_address", value)) => {
                    mac = value
                        .strip_prefix("1,")
                        .and_then(|text| MacAddress::from_str(text).ok());
                }
                Some(("lease", value)) => {
                    ends = value
                        .strip_prefix("0x")
                        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                        .unwrap_or(0);
                }
                _ => {}
            }
        }
        Some(Lease {
            address: address?,
            mac: mac?,
            ends,
        })
    }
}
