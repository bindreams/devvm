//! What an `NSError` says.

use objc2_foundation::{NSError, NSString, ns_string};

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

/// The description, with the reason and the debug description where it leaves them out. Security.framework can name what
/// failed only in the latter.
fn text(error: &NSError) -> String {
    let mut text = error.localizedDescription().to_string();
    let reason = error.localizedFailureReason();
    let debug = error
        .userInfo()
        .objectForKey(ns_string!("NSDebugDescription"))
        .and_then(|value| value.downcast::<NSString>().ok());
    for more in [reason, debug].into_iter().flatten() {
        let more = more.to_string();
        if !text.contains(&more) {
            text.push(' ');
            text.push_str(&more);
        }
    }
    text
}
