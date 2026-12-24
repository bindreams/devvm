//! devvm's half of the helper's protocol against the helper's own (`devvm_vz_helper::protocol`, the contract), and what
//! devvm makes of an `error` event.

use devvm_vz_helper::protocol as helper;

use secrecy::SecretString;

use super::{
    Event, NsError, Provision, Request, TWO_VM_LIMIT, VZ_ERROR_DOMAIN, VZ_VM_LIMIT_EXCEEDED, installed, started,
    usb_attached, with_errors,
};
use crate::ErrorKind;

#[skuld::test]
fn every_request_devvm_sends_is_the_line_the_helper_reads() {
    let cases = [
        (
            Request::Start { provision: None },
            helper::Request::Start { provision: None },
        ),
        (
            Request::Start {
                provision: Some(Provision {
                    user: "user".to_owned(),
                    password: SecretString::from("pw"),
                }),
            },
            helper::Request::Start {
                provision: Some(helper::Provision {
                    user: "user".to_owned(),
                    password: helper::Password::new("pw".to_owned()),
                }),
            },
        ),
        (Request::Kill, helper::Request::Kill),
        (
            Request::AttachUsb {
                disk: "/v/staging bundle/disk.img".to_owned(),
            },
            helper::Request::AttachUsb {
                disk: "/v/staging bundle/disk.img".into(),
            },
        ),
    ];
    for (ours, theirs) in cases {
        let line = ours.to_line();
        assert!(
            line.ends_with('\n') && !line[..line.len() - 1].contains('\n'),
            "{line:?}"
        );
        let read: helper::Request = serde_json::from_str(&line).unwrap();
        assert_eq!(read, theirs, "{line:?}");
    }
}

#[skuld::test]
fn a_start_request_shows_no_password_in_its_debug_output() {
    let request = Request::Start {
        provision: Some(Provision {
            user: "user".to_owned(),
            password: SecretString::from("BUILD-ONLY-PASSWORD"),
        }),
    };
    let shown = format!("{request:?}");
    assert!(!shown.contains("BUILD-ONLY-PASSWORD"), "{shown}");
}

#[skuld::test]
fn every_event_the_helper_sends_is_read_by_devvm() {
    let cases = [
        (helper::Event::Relay { port: 50022 }, Event::Relay { port: 50022 }),
        (helper::Event::Running, Event::Running),
        (helper::Event::Stopped, Event::Stopped),
        (helper::Event::UsbAttached, Event::UsbAttached),
        (
            helper::Event::Progress {
                fraction: helper::Fraction::new(0.5).unwrap(),
            },
            Event::Progress { fraction: 0.5 },
        ),
        (helper::Event::Installed, Event::Installed),
        (
            helper::Event::Error {
                message: "failed to start".to_owned(),
                errors: vec![
                    helper::NsError {
                        domain: "VZErrorDomain".to_owned(),
                        code: 1,
                        text: "failed to start".to_owned(),
                    },
                    helper::NsError {
                        domain: "NSOSStatusErrorDomain".to_owned(),
                        code: -25308,
                        text: "no key".to_owned(),
                    },
                ],
            },
            Event::Error {
                message: "failed to start".to_owned(),
                errors: vec![
                    ns_error("VZErrorDomain", 1, "failed to start"),
                    ns_error("NSOSStatusErrorDomain", -25308, "no key"),
                ],
            },
        ),
        (
            helper::Event::Error {
                message: "no bundle".to_owned(),
                errors: vec![],
            },
            helper_failure("no bundle"),
        ),
        (
            helper::Event::State {
                state: helper::VmState::Running,
                relay: Some(50022),
            },
            Event::State {
                state: "running".to_owned(),
                relay: Some(50022),
            },
        ),
        (
            helper::Event::State {
                state: helper::VmState::Created,
                relay: None,
            },
            Event::State {
                state: "created".to_owned(),
                relay: None,
            },
        ),
        (
            helper::Event::State {
                state: helper::VmState::Starting,
                relay: None,
            },
            Event::State {
                state: "starting".to_owned(),
                relay: None,
            },
        ),
        (
            helper::Event::State {
                state: helper::VmState::Installing,
                relay: None,
            },
            Event::State {
                state: "installing".to_owned(),
                relay: None,
            },
        ),
    ];
    for (theirs, ours) in cases {
        let line = theirs.to_line();
        assert_eq!(Event::parse(&line).unwrap(), ours, "{line:?}");
    }
}

#[skuld::test]
fn a_line_that_is_no_event_is_an_internal_error_quoting_it() {
    let error = Event::parse("{\"event\":\"teleported\"}\n").unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    assert!(error.message().contains("teleported"), "{error}");
}

fn ns_error(domain: &str, code: i64, text: &str) -> NsError {
    NsError {
        domain: domain.to_owned(),
        code,
        text: text.to_owned(),
    }
}

/// A VZ call that failed with `code` and nothing beneath it.
fn vz_failure(code: i64, message: &str) -> Event {
    Event::Error {
        message: message.to_owned(),
        errors: vec![ns_error("VZErrorDomain", code, message)],
    }
}

fn helper_failure(message: &str) -> Event {
    Event::Error {
        message: message.to_owned(),
        errors: vec![],
    }
}

/// A VM whose key macOS could not make: the errors a Mac with a locked login keychain logged, beneath a VZ error.
fn locked_keychain() -> Event {
    let message = "Internal Virtualization error. The virtual machine failed to start.";
    Event::Error {
        message: message.to_owned(),
        errors: vec![
            ns_error("VZErrorDomain", 1, message),
            ns_error("NSOSStatusErrorDomain", -25308, "Failed to generate keypair"),
            ns_error("NSOSStatusErrorDomain", -25308, "unable to generate key"),
        ],
    }
}

#[skuld::test]
fn devvm_and_the_helpers_log_write_errors_alike() {
    let chain = [
        ("VZErrorDomain", 1, "failed to start"),
        ("NSOSStatusErrorDomain", -25308, "no key"),
        ("NSPOSIXErrorDomain", 28, "no space"),
    ];
    for count in 0..=chain.len() {
        let read: Vec<_> = chain[..count]
            .iter()
            .map(|(domain, code, text)| ns_error(domain, *code, text))
            .collect();
        let sent: Vec<_> = chain[..count]
            .iter()
            .map(|(domain, code, text)| helper::NsError {
                domain: (*domain).to_owned(),
                code: *code,
                text: (*text).to_owned(),
            })
            .collect();
        let message = "failed to start; a note";
        assert_eq!(with_errors(message, &read), helper::with_errors(message, &sent));
    }
}

#[skuld::test]
fn a_failure_says_its_cause_and_remedy_where_devvm_knows_them_and_all_of_apples_text_otherwise() {
    let cases = [
        (
            vz_failure(6, "VZ says no"),
            ErrorKind::Unavailable,
            "macOS allows two running macOS VMs; stop one of them (VZ says no [VZErrorDomain 6])",
        ),
        (
            locked_keychain(),
            ErrorKind::Unavailable,
            "macOS cannot use your login keychain because it is locked; log in at the Mac's screen, or run `security \
             unlock-keychain login.keychain` over SSH (Internal Virtualization error. The virtual machine failed to \
             start. [VZErrorDomain 1; NSOSStatusErrorDomain -25308: Failed to generate keypair; NSOSStatusErrorDomain \
             -25308: unable to generate key])",
        ),
        (
            Event::Error {
                message: "no key".to_owned(),
                errors: vec![ns_error("NSOSStatusErrorDomain", -25308, "no key")],
            },
            ErrorKind::Unavailable,
            "macOS cannot use your login keychain because it is locked; log in at the Mac's screen, or run `security \
             unlock-keychain login.keychain` over SSH (no key [NSOSStatusErrorDomain -25308])",
        ),
        (
            Event::Error {
                message: "failed to start; a note".to_owned(),
                errors: vec![
                    ns_error("VZErrorDomain", 1, "failed to start"),
                    ns_error("NSPOSIXErrorDomain", 28, "No space left on device"),
                ],
            },
            ErrorKind::Io,
            "the VZ helper failed: failed to start; a note [VZErrorDomain 1; NSPOSIXErrorDomain 28: No space left on \
             device]; see https://github.com/bindreams/devvm#macos-guests",
        ),
        // The two codes, in domains where they mean something else.
        (
            Event::Error {
                message: "other".to_owned(),
                errors: vec![
                    ns_error("NSCocoaErrorDomain", 6, "other"),
                    ns_error("com.example", -25308, "another"),
                ],
            },
            ErrorKind::Io,
            "the VZ helper failed: other [NSCocoaErrorDomain 6; com.example -25308: another]; see \
             https://github.com/bindreams/devvm#macos-guests",
        ),
        (
            helper_failure("cannot read hw.json"),
            ErrorKind::Io,
            "the VZ helper failed: cannot read hw.json",
        ),
    ];
    for (event, kind, says) in cases {
        let error = started(&mut reading(vec![event])).expect_err("no start");
        assert_eq!(error.kind(), kind, "{error}");
        assert_eq!(error.message(), says);
    }
}

/// The answers `events` lists, one per read, then the end of the connection.
fn reading(events: Vec<Event>) -> impl FnMut() -> crate::Result<Option<Event>> {
    let mut events = events.into_iter();
    move || Ok(events.next())
}

#[skuld::test]
fn a_start_ends_at_running_with_the_relay_port_the_helper_sent_before_it() {
    let cases = [
        (vec![Event::Relay { port: 50022 }, Event::Running], Some(50022)),
        (vec![Event::Running], None),
    ];
    for (events, relay) in cases {
        assert_eq!(started(&mut reading(events.clone())).unwrap(), relay, "{events:?}");
    }
}

#[skuld::test]
fn a_start_that_does_not_reach_running_fails_as_what_ended_it() {
    let cases = [
        (
            vec![Event::Relay { port: 1 }, vz_failure(6, "limit")],
            ErrorKind::Unavailable,
            TWO_VM_LIMIT,
        ),
        (vec![helper_failure("no hw.json")], ErrorKind::Io, "no hw.json"),
        (vec![locked_keychain()], ErrorKind::Unavailable, "login keychain"),
        (vec![], ErrorKind::ConnectionLost, "before the VM ran"),
        (
            vec![Event::Relay { port: 1 }],
            ErrorKind::ConnectionLost,
            "before the VM ran",
        ),
        (vec![Event::Stopped], ErrorKind::Internal, "Stopped"),
    ];
    for (events, kind, says) in cases {
        let error = started(&mut reading(events.clone())).expect_err("no start");
        assert_eq!(error.kind(), kind, "{events:?}: {error}");
        assert!(error.message().contains(says), "{events:?}: {error}");
    }
}

#[skuld::test]
fn an_install_ends_at_installed_and_reports_every_fraction_before_it() {
    let events = vec![
        Event::Progress { fraction: 0.25 },
        Event::Progress { fraction: 1.0 },
        Event::Installed,
    ];
    let mut fractions = Vec::new();

    installed(&mut reading(events), &mut |fraction| fractions.push(fraction)).unwrap();

    assert_eq!(fractions, [0.25, 1.0]);
}

#[skuld::test]
fn an_install_that_does_not_reach_installed_fails_as_what_ended_it() {
    let cases = [
        (
            vec![
                Event::Progress { fraction: 0.5 },
                helper_failure("the restore image is damaged"),
            ],
            ErrorKind::Io,
            "the restore image is damaged",
        ),
        (vec![locked_keychain()], ErrorKind::Unavailable, "login keychain"),
        (vec![vz_failure(6, "limit")], ErrorKind::Unavailable, TWO_VM_LIMIT),
        (
            vec![Event::Progress { fraction: 0.5 }],
            ErrorKind::ConnectionLost,
            "before the install finished",
        ),
        (vec![Event::Running], ErrorKind::Internal, "Running"),
    ];
    for (events, kind, says) in cases {
        let error = installed(&mut reading(events.clone()), &mut |_| {}).expect_err("no install");
        assert_eq!(error.kind(), kind, "{events:?}: {error}");
        assert!(error.message().contains(says), "{events:?}: {error}");
    }
}

#[skuld::test]
fn an_attach_ends_at_usb_attached() {
    usb_attached(&mut reading(vec![Event::UsbAttached])).unwrap();
}

#[skuld::test]
fn an_attach_that_does_not_reach_usb_attached_fails_as_what_ended_it() {
    let cases = [
        (
            vec![vz_failure(1, "the disk image cannot be opened")],
            ErrorKind::Io,
            "the disk image cannot be opened",
        ),
        (vec![], ErrorKind::ConnectionLost, "before the disk was attached"),
        // The guest shut down meanwhile: the helper's last event goes to the connection it serves.
        (
            vec![Event::Stopped],
            ErrorKind::ConnectionLost,
            "the VM stopped before the disk was attached",
        ),
        (vec![Event::Running], ErrorKind::Internal, "Running"),
    ];
    for (events, kind, says) in cases {
        let error = usb_attached(&mut reading(events.clone())).expect_err("no attach");
        assert_eq!(error.kind(), kind, "{events:?}: {error}");
        assert!(error.message().contains(says), "{events:?}: {error}");
    }
}

#[skuld::test]
fn devvm_reads_the_vm_limit_by_the_domain_and_the_code_the_helper_names() {
    assert_eq!(VZ_ERROR_DOMAIN, helper::VZ_ERROR_DOMAIN);
    assert_eq!(VZ_VM_LIMIT_EXCEEDED, helper::VZ_VM_LIMIT_EXCEEDED);
}
