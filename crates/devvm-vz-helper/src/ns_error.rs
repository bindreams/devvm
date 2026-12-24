//! What an `NSError` says.

use objc2::msg_send;
use objc2::rc::Retained;
use objc2_foundation::{NSError, NSLocalizedFailureErrorKey, NSString, ns_string};

use crate::protocol::NsError;

#[cfg(test)]
#[path = "ns_error_tests.rs"]
mod ns_error_tests;

/// `error`, and every error beneath it, each followed by its own.
pub fn chain(error: &NSError) -> (NsError, Vec<NsError>) {
    let first = NsError {
        domain: error.domain().to_string(),
        code: error.code() as i64,
        text: text(error),
    };
    let mut beneath = Vec::new();
    for error in error.underlyingErrors() {
        let (error, its_own) = chain(&error);
        beneath.push(error);
        beneath.extend(its_own);
    }
    (first, beneath)
}

/// The description, with what it leaves out of the failure, the reason, the recovery suggestion and the debug
/// description. Security.framework can name what failed only in the latter.
fn text(error: &NSError) -> String {
    let info = error.userInfo();
    let described = |key: &NSString| {
        info.objectForKey(key).map(|value| {
            // SAFETY: every object has `description`, a string; a string's is itself.
            let description: Retained<NSString> = unsafe { msg_send![&*value, description] };
            description
        })
    };
    // SAFETY: an immutable constant of the framework.
    let failure = described(unsafe { NSLocalizedFailureErrorKey });
    let debug = described(ns_string!("NSDebugDescription"));
    let mut text = error.localizedDescription().to_string();
    for more in [
        failure,
        error.localizedFailureReason(),
        error.localizedRecoverySuggestion(),
        debug,
    ]
    .into_iter()
    .flatten()
    {
        let more = more.to_string();
        if !text.contains(&more) {
            text.push(' ');
            text.push_str(&more);
        }
    }
    text
}
