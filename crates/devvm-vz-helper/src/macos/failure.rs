//! Why a VM operation failed.

use devvm_vz_helper::args::Disk;
use devvm_vz_helper::protocol::{
    Event, VZ_ERROR_DOMAIN, VZ_INVALID_CONFIGURATION, VZ_VM_LIMIT_EXCEEDED, extra_disks_note,
};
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
        debug_assert_eq!(VZErrorCode::VirtualMachineLimitExceeded.0 as i64, VZ_VM_LIMIT_EXCEEDED);
        Failure::Ns {
            domain: error.domain().to_string(),
            code: error.code() as i64,
            message: error.localizedDescription().to_string(),
        }
    }

    /// The failure, with the paths of the VM's extra `disks` when the framework refused its configuration
    /// ([`extra_disks_note`]).
    pub(super) fn noting_extra_disks(self, disks: &[Disk]) -> Failure {
        debug_assert_eq!(
            VZErrorCode::InvalidVirtualMachineConfiguration.0 as i64,
            VZ_INVALID_CONFIGURATION
        );
        let note = match &self {
            Failure::Ns { domain, code, .. } => extra_disks_note(domain, *code, disks),
            Failure::Helper(_) => None,
        };
        match note {
            Some(note) => self.noted(&note),
            None => self,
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
