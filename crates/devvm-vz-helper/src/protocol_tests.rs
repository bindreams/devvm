use std::path::PathBuf;

use crate::args::Disk;
use crate::protocol::{
    Event, Fraction, NsError, Password, Provision, Request, VZ_ERROR_DOMAIN, VZ_INVALID_CONFIGURATION, VmState,
    extra_disks_note, with_errors,
};

fn provision() -> Provision {
    Provision {
        user: "user".to_owned(),
        password: Password::new("pw".to_owned()),
    }
}

#[skuld::test]
fn protocol_round_trips_every_request_and_event() {
    let requests = [
        (r#"{"op":"start"}"#, Request::Start { provision: None }),
        (
            r#"{"op":"start","provision":{"user":"user","password":"pw"}}"#,
            Request::Start {
                provision: Some(provision()),
            },
        ),
        (r#"{"op":"kill"}"#, Request::Kill),
        (r#"{"op":"state"}"#, Request::State),
        (
            r#"{"op":"attach_usb","disk":"/v/staging.img"}"#,
            Request::AttachUsb {
                disk: PathBuf::from("/v/staging.img"),
            },
        ),
    ];
    for (line, request) in requests {
        assert_eq!(serde_json::from_str::<Request>(line).unwrap(), request, "{line}");
        assert_eq!(serde_json::to_string(&request).unwrap(), line);
    }

    let events = [
        (r#"{"event":"relay","port":50022}"#, Event::Relay { port: 50022 }),
        (r#"{"event":"running"}"#, Event::Running),
        (r#"{"event":"stopped"}"#, Event::Stopped),
        (r#"{"event":"usb_attached"}"#, Event::UsbAttached),
        (
            r#"{"event":"progress","fraction":0.25}"#,
            Event::Progress {
                fraction: Fraction::new(0.25).unwrap(),
            },
        ),
        (r#"{"event":"installed"}"#, Event::Installed),
        (
            r#"{"event":"error","message":"limit; a note","errors":[{"domain":"VZErrorDomain","code":6,"text":"limit"}]}"#,
            Event::Error {
                message: "limit; a note".to_owned(),
                errors: vec![NsError {
                    domain: "VZErrorDomain".to_owned(),
                    code: 6,
                    text: "limit".to_owned(),
                }],
            },
        ),
        (
            r#"{"event":"error","message":"no such file","errors":[]}"#,
            Event::Error {
                message: "no such file".to_owned(),
                errors: vec![],
            },
        ),
        (
            r#"{"event":"state","state":"created","relay":null}"#,
            Event::State {
                state: VmState::Created,
                relay: None,
            },
        ),
        (
            r#"{"event":"state","state":"running","relay":50022}"#,
            Event::State {
                state: VmState::Running,
                relay: Some(50022),
            },
        ),
    ];
    for (line, event) in events {
        assert_eq!(serde_json::from_str::<Event>(line).unwrap(), event, "{line}");
        assert_eq!(event.to_line(), format!("{line}\n"));
    }
}

#[skuld::test]
fn a_request_with_an_unknown_op_or_field_is_refused() {
    for line in [
        r#"{"op":"reboot"}"#,
        r#"{"op":"stop"}"#,
        r#"{"op":"start","provison":{"user":"user","password":"pw"}}"#,
        r#"{"op":"start","provision":{"user":"user","password":"pw","admin":true}}"#,
        r#"{"op":"attach_usb"}"#,
        r#"{"disk":"/v/staging.img"}"#,
    ] {
        assert!(serde_json::from_str::<Request>(line).is_err(), "{line}");
    }
}

#[skuld::test]
fn a_fraction_outside_zero_to_one_is_refused() {
    for value in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
        assert!(Fraction::new(value).is_none(), "{value}");
    }
    assert!(serde_json::from_str::<Event>(r#"{"event":"progress","fraction":1.5}"#).is_err());
    assert_eq!(Fraction::new(0.0).unwrap().get(), 0.0);
    assert_eq!(Fraction::new(1.0).unwrap().get(), 1.0);
}

#[skuld::test]
fn the_password_is_not_in_debug_output() {
    let request = Request::Start {
        provision: Some(Provision {
            user: "user".to_owned(),
            password: Password::new("hunter2".to_owned()),
        }),
    };
    let debug = format!("{request:?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("user"), "{debug}");
}

#[skuld::test]
fn a_refused_configuration_of_a_vm_with_extra_disks_is_noted_with_their_paths_and_nothing_else_is() {
    let disks = [
        Disk {
            path: PathBuf::from("/vms/a.img"),
            read_only: false,
        },
        Disk {
            path: PathBuf::from("/vms/b.img"),
            read_only: true,
        },
    ];
    let cases: [(&str, i64, &[Disk], Option<&str>); 4] = [
        (
            VZ_ERROR_DOMAIN,
            VZ_INVALID_CONFIGURATION,
            &disks,
            Some("a disk may be attached to another running VM: /vms/a.img, /vms/b.img"),
        ),
        (VZ_ERROR_DOMAIN, 6, &disks, None),
        ("NSCocoaErrorDomain", VZ_INVALID_CONFIGURATION, &disks, None),
        (VZ_ERROR_DOMAIN, VZ_INVALID_CONFIGURATION, &[], None),
    ];
    for (domain, code, disks, note) in cases {
        assert_eq!(
            extra_disks_note(domain, code, disks).as_deref(),
            note,
            "{domain} {code} with {} disks",
            disks.len()
        );
    }
}

#[skuld::test]
fn an_error_is_logged_with_every_error_beneath_it() {
    let error = |domain: &str, code, text: &str| NsError {
        domain: domain.to_owned(),
        code,
        text: text.to_owned(),
    };
    let vm = error("VZErrorDomain", 1, "Internal error.");
    let disk = error("NSPOSIXErrorDomain", 28, "No space left on device");

    assert_eq!(with_errors("the relay ended", &[]), "the relay ended");
    assert_eq!(
        with_errors("Internal error.", &[vm, disk]),
        "Internal error. [VZErrorDomain 1; NSPOSIXErrorDomain 28: No space left on device]"
    );
}
