//! What an `NSError` says.

use objc2_foundation::{NSError, NSString, ns_string};

use crate::protocol::NsError;

#[cfg(test)]
#[path = "ns_error_tests.rs"]
mod ns_error_tests;

/// `error`, and then every error beneath it, each followed by its own.
pub fn chain(error: &NSError) -> Vec<NsError> {
    let own = NsError {
        domain: error.domain().to_string(),
        code: error.code() as i64,
        text: text(error),
    };
    let beneath = error.underlyingErrors().into_iter().flat_map(|error| chain(&error));
    std::iter::once(own).chain(beneath).collect()
}

/// The description, with the reason and the debug description where it leaves them out: Security.framework names what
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
