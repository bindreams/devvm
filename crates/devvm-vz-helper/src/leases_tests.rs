use std::net::Ipv4Addr;
use std::str::FromStr;

use crate::leases::{guest_address, last_end};
use crate::mac::MacAddress;

const LEASES: &str = "{
\tname=AppleViMachine1
\tip_address=192.168.64.4
\thw_address=1,56:76:68:14:98:37
\tidentifier=1,56:76:68:14:98:37
\tlease=0x6b13c710
}
{
\tname=usersVilMachine
\tip_address=192.168.64.2
\thw_address=1,d2:d2:30:ee:7:81
\tidentifier=1,d2:d2:30:ee:7:81
\tlease=0x6b13c6ec
}
";

fn mac(text: &str) -> MacAddress {
    MacAddress::from_str(text).unwrap()
}

#[skuld::test]
fn lease_macs_without_leading_zeros_match() {
    assert_eq!(
        guest_address(LEASES, mac("d2:d2:30:ee:07:81"), 0),
        Some(Ipv4Addr::new(192, 168, 64, 2))
    );
}

#[skuld::test]
fn the_lease_of_another_mac_is_not_taken() {
    assert_eq!(guest_address(LEASES, mac("d2:d2:30:ee:07:82"), 0), None);
}

#[skuld::test]
fn of_two_leases_for_one_mac_the_one_that_ends_later_is_taken() {
    let text = "{\n\tip_address=192.168.64.9\n\thw_address=1,2:0:0:0:0:1\n\tlease=0x6b13c800\n}\n\
                {\n\tip_address=192.168.64.5\n\thw_address=1,2:0:0:0:0:1\n\tlease=0x6b13c700\n}\n";
    assert_eq!(
        guest_address(text, mac("02:00:00:00:00:01"), 0),
        Some(Ipv4Addr::new(192, 168, 64, 9))
    );
}

#[skuld::test]
fn an_empty_or_malformed_file_has_no_lease() {
    let target = mac("02:00:00:00:00:01");
    for text in [
        "",
        "{\n",
        "{\n\tip_address=192.168.64.9\n}\n",
        "{\n\thw_address=1,2:0:0:0:0:1\n}\n",
        "{\n\tip_address=not-an-ip\n\thw_address=1,2:0:0:0:0:1\n}\n",
        "{\n\tip_address=192.168.64.9\n\thw_address=2:0:0:0:0:1\n\tlease=0x6b13c800\n}\n",
        "{\n\tip_address=192.168.64.9\n\thw_address=1,2:0:0:0:0:1\n}\n",
        "{\n\tip_address=192.168.64.9\n\thw_address=1,2:0:0:0:0:1\n\tlease=soon\n}\n",
    ] {
        assert_eq!(guest_address(text, target, 0), None, "{text:?}");
    }
}

/// `after` is the time the lease must end after: the clock's now, or the end of a lease the guest had before its VM
/// started.
#[skuld::test]
fn a_lease_that_ends_at_or_before_the_given_time_is_not_taken() {
    let target = mac("d2:d2:30:ee:07:81");
    let cases = [
        (0x6b13c6eb, Some(Ipv4Addr::new(192, 168, 64, 2))),
        (0x6b13c6ec, None),
        (0x6b13c6ed, None),
    ];
    for (after, address) in cases {
        assert_eq!(guest_address(LEASES, target, after), address, "after {after:#x}");
    }
}

#[skuld::test]
fn of_two_leases_for_one_mac_an_expired_one_is_not_taken_over_the_other() {
    let text = "{
	ip_address=192.168.64.9
	hw_address=1,2:0:0:0:0:1
	lease=0x6b13c800
}
                {
	ip_address=192.168.64.5
	hw_address=1,2:0:0:0:0:1
	lease=0x6b13c700
}
";
    assert_eq!(
        guest_address(text, mac("02:00:00:00:00:01"), 0x6b13c7ff),
        Some(Ipv4Addr::new(192, 168, 64, 9))
    );
    assert_eq!(guest_address(text, mac("02:00:00:00:00:01"), 0x6b13c800), None);
}

#[skuld::test]
fn the_last_end_is_that_of_the_macs_lease_that_ends_last() {
    let text = "{
	ip_address=192.168.64.9
	hw_address=1,2:0:0:0:0:1
	lease=0x6b13c700
}
                {
	ip_address=192.168.64.5
	hw_address=1,2:0:0:0:0:1
	lease=0x6b13c800
}
                {
	ip_address=192.168.64.6
	hw_address=1,2:0:0:0:0:2
	lease=0x6b13c900
}
";
    assert_eq!(last_end(text, mac("02:00:00:00:00:01")), Some(0x6b13c800));
    assert_eq!(last_end(text, mac("02:00:00:00:00:03")), None);
}
