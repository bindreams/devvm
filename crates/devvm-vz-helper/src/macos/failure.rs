//! Why a VM operation failed.

use devvm_vz_helper::protocol::{Event, VZ_ERROR_DOMAIN};
use objc2_foundation::NSError;
use objc2_virtualization::VZErrorCode;

#[derive(Debug)]
pub(super) enum Failure {
    /// An `NSError` from Virtualization.framework or Foundation.
    Ns { domain: String, code: i64, message: String },
    /// One of the helper's own.
    Helper(String),
}

impl Failure {
    pub(super) fn ns(error: &NSError) -> Failure {
        // SAFETY: an immutable `NSString` constant of the framework.
        debug_assert_eq!(
            unsafe { objc2_virtualization::VZErrorDomain }.to_string(),
            VZ_ERROR_DOMAIN
        );
        Failure::Ns {
            domain: error.domain().to_string(),
            code: error.code() as i64,
            message: error.localizedDescription().to_string(),
        }
    }

    /// The failure, with `note` added to its message.
    pub(super) fn noted(self, note: &str) -> Failure {
        match self {
            Failure::Ns { domain, code, message } => Failure::Ns {
                domain,
                code,
                message: format!("{message}; {note}"),
            },
            Failure::Helper(message) => Failure::Helper(format!("{message}; {note}")),
        }
    }

    pub(super) fn event(&self) -> Event {
        match self {
            Failure::Ns { domain, code, message } => Event::from_error(domain, *code, message.clone()),
            Failure::Helper(message) => Event::Error {
                vz_code: None,
                message: message.clone(),
            },
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Ns { domain, code, message } => write!(f, "{message} ({domain} {code})"),
            Failure::Helper(message) => f.write_str(message),
        }
    }
}

/// Whether `error` is Virtualization.framework's error `code`.
pub(super) fn is_vz_error(error: &NSError, code: VZErrorCode) -> bool {
    error.domain().to_string() == VZ_ERROR_DOMAIN && error.code() == code.0
}
