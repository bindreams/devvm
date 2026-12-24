use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSLocalizedDescriptionKey, NSLocalizedFailureErrorKey,
    NSLocalizedFailureReasonErrorKey, NSLocalizedRecoverySuggestionErrorKey, NSMultipleUnderlyingErrorsKey, NSNumber,
    NSString, NSUnderlyingErrorKey, ns_string,
};

use crate::ns_error::chain;
use crate::protocol::NsError;

fn error(domain: &str, code: isize, info: &[(&NSString, &AnyObject)]) -> Retained<NSError> {
    let (keys, values): (Vec<_>, Vec<_>) = info.iter().copied().unzip();
    let info = NSDictionary::from_slices(&keys, &values);
    // SAFETY: each caller gives a key the type of value it documents.
    unsafe { NSError::errorWithDomain_code_userInfo(&NSString::from_str(domain), code, Some(&info)) }
}

fn entry(domain: &str, code: i64, text: &str) -> NsError {
    NsError {
        domain: domain.to_owned(),
        code,
        text: text.to_owned(),
    }
}

/// The two errors beneath the first are those a Mac with a locked login keychain logged, key for key.
#[skuld::test]
fn a_chain_is_the_error_and_every_error_beneath_it_with_all_their_text() {
    let enclave = error(
        "NSOSStatusErrorDomain",
        -25308,
        &[(
            ns_string!("NSDebugDescription"),
            ns_string!("<sepk:*>: unable to generate key"),
        )],
    );
    let key = error(
        "NSOSStatusErrorDomain",
        -25308,
        &[
            (ns_string!("NSDescription"), ns_string!("Failed to generate keypair")),
            // SAFETY: an immutable constant of the framework.
            (unsafe { NSUnderlyingErrorKey }, &enclave),
        ],
    );
    // SAFETY: immutable constants of the framework.
    let (failure, reason, underlying) = unsafe {
        (
            NSLocalizedFailureErrorKey,
            NSLocalizedFailureReasonErrorKey,
            NSUnderlyingErrorKey,
        )
    };
    let start = error(
        "VZErrorDomain",
        1,
        &[
            (failure, ns_string!("Internal Virtualization error.")),
            (reason, ns_string!("The virtual machine failed to start.")),
            (underlying, &key),
        ],
    );

    assert_eq!(
        chain(&start),
        (
            entry(
                "VZErrorDomain",
                1,
                "Internal Virtualization error. The virtual machine failed to start."
            ),
            vec![
                entry(
                    "NSOSStatusErrorDomain",
                    -25308,
                    "The operation couldn\u{2019}t be completed. (OSStatus error -25308 - Failed to generate keypair)"
                ),
                entry(
                    "NSOSStatusErrorDomain",
                    -25308,
                    "The operation couldn\u{2019}t be completed. (OSStatus error -25308.) <sepk:*>: unable to generate key"
                ),
            ]
        )
    );
}

#[skuld::test]
fn what_the_description_leaves_out_is_in_the_text() {
    // SAFETY: immutable constants of the framework.
    let (description, failure, reason, suggestion) = unsafe {
        (
            NSLocalizedDescriptionKey,
            NSLocalizedFailureErrorKey,
            NSLocalizedFailureReasonErrorKey,
            NSLocalizedRecoverySuggestionErrorKey,
        )
    };
    let refused = error(
        "VZErrorDomain",
        2,
        &[
            (description, ns_string!("Invalid configuration.")),
            (failure, ns_string!("The VM cannot be made.")),
            (reason, ns_string!("The disk is bad.")),
            (suggestion, ns_string!("Use another disk.")),
            (ns_string!("NSDebugDescription"), &NSNumber::new_i32(42)),
        ],
    );

    assert_eq!(
        chain(&refused),
        (
            entry(
                "VZErrorDomain",
                2,
                "Invalid configuration. The VM cannot be made. The disk is bad. Use another disk. 42"
            ),
            vec![]
        )
    );
}

#[skuld::test]
fn of_several_errors_beneath_one_each_is_followed_by_its_own() {
    // SAFETY: immutable constants of the framework.
    let (description, underlying, several) = unsafe {
        (
            NSLocalizedDescriptionKey,
            NSUnderlyingErrorKey,
            NSMultipleUnderlyingErrorsKey,
        )
    };
    let deep = error("deep", 1, &[(description, ns_string!("d"))]);
    let first = error("first", 1, &[(description, ns_string!("f")), (underlying, &deep)]);
    let second = error("second", 1, &[(description, ns_string!("s"))]);
    let both = NSArray::from_slice(&[&*first, &*second]);
    let top = error("top", 1, &[(description, ns_string!("t")), (several, &both)]);

    assert_eq!(
        chain(&top),
        (
            entry("top", 1, "t"),
            vec![entry("first", 1, "f"), entry("deep", 1, "d"), entry("second", 1, "s")]
        )
    );
}
