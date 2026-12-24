use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSError, NSLocalizedDescriptionKey, NSString, NSUnderlyingErrorKey};

use crate::args::Disk;
use crate::failure::Failure;
use crate::protocol::{Event, NsError};

fn error(domain: &str, code: isize, text: &str, beneath: Option<&NSError>) -> Retained<NSError> {
    let text = NSString::from_str(text);
    // SAFETY: immutable constants of the framework.
    let (description, underlying) = unsafe { (NSLocalizedDescriptionKey, NSUnderlyingErrorKey) };
    let mut info: Vec<(&NSString, &AnyObject)> = vec![(description, &text)];
    info.extend(beneath.map(|beneath| (underlying, beneath as &AnyObject)));
    let (keys, values): (Vec<_>, Vec<_>) = info.into_iter().unzip();
    // SAFETY: each key has the type of value it documents.
    unsafe {
        NSError::errorWithDomain_code_userInfo(
            &NSString::from_str(domain),
            code,
            Some(&NSDictionary::from_slices(&keys, &values)),
        )
    }
}

fn entry(domain: &str, code: i64, text: &str) -> NsError {
    NsError {
        domain: domain.to_owned(),
        code,
        text: text.to_owned(),
    }
}

/// A locked keychain's error, once as the framework's own and once beneath another.
#[skuld::test]
fn the_event_of_a_failure_has_its_text_and_every_error_of_apples() {
    let keychain = error("NSOSStatusErrorDomain", -25308, "no key", None);
    let start = error("VZErrorDomain", 1, "failed to start", Some(&keychain));

    assert_eq!(
        Failure::ns(&keychain).event(),
        Event::Error {
            message: "no key".to_owned(),
            errors: vec![entry("NSOSStatusErrorDomain", -25308, "no key")],
        }
    );
    assert_eq!(
        Failure::ns(&start).event(),
        Event::Error {
            message: "failed to start".to_owned(),
            errors: vec![
                entry("VZErrorDomain", 1, "failed to start"),
                entry("NSOSStatusErrorDomain", -25308, "no key"),
            ],
        }
    );
}

#[skuld::test]
fn notes_are_in_the_message_and_leave_apples_errors_as_they_are() {
    let refused = error("VZErrorDomain", 2, "invalid", None);
    let disk = Disk {
        path: PathBuf::from("/vm/shared.img"),
        read_only: false,
    };

    assert_eq!(
        Failure::ns(&refused)
            .noting_extra_disks(&[disk])
            .noted("cannot remove hw.json")
            .event(),
        Event::Error {
            message: "invalid; a disk may be attached to another running VM: /vm/shared.img; cannot remove hw.json"
                .to_owned(),
            errors: vec![entry("VZErrorDomain", 2, "invalid")],
        }
    );
}
