//! devvm's half of the helper's protocol against the helper's own (`devvm_vz_helper::protocol`, the contract), and what
//! devvm makes of an `error` event.

use devvm_vz_helper::protocol as helper;

use super::{Event, Request, error_of};
use crate::ErrorKind;

#[skuld::test]
fn every_request_devvm_sends_is_the_line_the_helper_reads() {
    let cases = [
        (Request::Start, helper::Request::Start { provision: None }),
        (Request::Kill, helper::Request::Kill),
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
                vz_code: Some(6),
                message: "too many".to_owned(),
            },
            Event::Error {
                vz_code: Some(6),
                message: "too many".to_owned(),
            },
        ),
        (
            helper::Event::Error {
                vz_code: None,
                message: "no bundle".to_owned(),
            },
            Event::Error {
                vz_code: None,
                message: "no bundle".to_owned(),
            },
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

#[skuld::test]
fn the_vm_limit_is_unavailable_with_the_two_vm_message_and_any_other_failure_is_the_helpers_message() {
    let cases = [
        (
            Some(6),
            "VZ says no",
            ErrorKind::Unavailable,
            "macOS allows two running macOS VMs; stop one of them",
        ),
        (Some(2), "the VM is invalid", ErrorKind::Io, "the VM is invalid"),
        (None, "cannot read hw.json", ErrorKind::Io, "cannot read hw.json"),
    ];
    for (vz_code, message, kind, says) in cases {
        let error = error_of(vz_code, message);
        assert_eq!(error.kind(), kind, "{error}");
        assert!(error.message().contains(says), "{vz_code:?}: {error}");
    }
}
