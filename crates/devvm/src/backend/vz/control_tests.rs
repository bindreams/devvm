//! devvm's half of the helper's protocol against the helper's own (`devvm_vz_helper::protocol`, the contract), and what
//! devvm makes of an `error` event.

use devvm_vz_helper::protocol as helper;

use super::{Event, Request, TWO_VM_LIMIT, VZ_VM_LIMIT_EXCEEDED, error_of, started};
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
            vec![
                Event::Relay { port: 1 },
                Event::Error {
                    vz_code: Some(6),
                    message: "limit".to_owned(),
                },
            ],
            ErrorKind::Unavailable,
            TWO_VM_LIMIT,
        ),
        (
            vec![Event::Error {
                vz_code: None,
                message: "no hw.json".to_owned(),
            }],
            ErrorKind::Io,
            "no hw.json",
        ),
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
fn devvm_reads_the_vm_limit_by_the_code_the_helper_names() {
    assert_eq!(VZ_VM_LIMIT_EXCEEDED, helper::VZ_VM_LIMIT_EXCEEDED);
}
