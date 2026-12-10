use std::str::FromStr;

use crate::mac::MacAddress;

#[skuld::test]
fn a_mac_derived_from_a_machine_id_is_locally_administered_unicast() {
    for id in [&b""[..], b"\x00", b"machine-id", &[0xff; 64]] {
        let first = MacAddress::from_machine_id(id).octets()[0];
        assert_eq!(first & 0b11, 0b10, "{id:?} gives first octet {first:#04x}");
    }
}

#[skuld::test]
fn one_machine_id_gives_one_mac_and_another_id_another() {
    let a = MacAddress::from_machine_id(b"first");
    assert_eq!(MacAddress::from_machine_id(b"first"), a);
    assert_ne!(MacAddress::from_machine_id(b"second"), a);
}

#[skuld::test]
fn a_mac_displays_with_two_lowercase_digits_per_octet() {
    let mac = MacAddress::from_str("2:B:0:ee:7:81").unwrap();
    assert_eq!(mac.to_string(), "02:0b:00:ee:07:81");
}

#[skuld::test]
fn a_mac_parses_with_or_without_leading_zeros() {
    let octets = [0xd2, 0x02, 0x30, 0x0e, 0x07, 0x81];
    for text in ["d2:2:30:e:7:81", "d2:02:30:0e:07:81", "D2:02:30:0E:07:81"] {
        assert_eq!(MacAddress::from_str(text).unwrap().octets(), octets, "{text}");
    }
}

#[skuld::test]
fn a_mac_that_is_not_six_hex_octets_is_refused() {
    for text in [
        "",
        "d2:2:30:e:7",
        "d2:2:30:e:7:81:1",
        "d2:2:30:e:7:",
        "d2:123:30:e:7:81",
        "g2:2:30:e:7:81",
        "d2-2-30-e-7-81",
        "+2:2:30:e:7:81",
    ] {
        assert!(MacAddress::from_str(text).is_err(), "{text}");
    }
}
