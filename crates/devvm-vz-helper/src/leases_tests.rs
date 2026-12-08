use std::net::Ipv4Addr;
use std::str::FromStr;

use crate::leases::guest_address;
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
        guest_address(LEASES, mac("d2:d2:30:ee:07:81")),
        Some(Ipv4Addr::new(192, 168, 64, 2))
    );
}

#[skuld::test]
fn the_lease_of_another_mac_is_not_taken() {
    assert_eq!(guest_address(LEASES, mac("d2:d2:30:ee:07:82")), None);
}

#[skuld::test]
fn of_two_leases_for_one_mac_the_one_that_ends_later_is_taken() {
    let text = "{\n\tip_address=192.168.64.9\n\thw_address=1,2:0:0:0:0:1\n\tlease=0x6b13c800\n}\n\
                {\n\tip_address=192.168.64.5\n\thw_address=1,2:0:0:0:0:1\n\tlease=0x6b13c700\n}\n";
    assert_eq!(
        guest_address(text, mac("02:00:00:00:00:01")),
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
        "{\n\tip_address=192.168.64.9\n\thw_address=2:0:0:0:0:1\n}\n",
    ] {
        assert_eq!(guest_address(text, target), None, "{text:?}");
    }
}
