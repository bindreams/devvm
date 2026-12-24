//! Why a VM operation failed.

use devvm_vz_helper::args::Disk;
use devvm_vz_helper::ns_error;
use devvm_vz_helper::protocol::{
    Event, NsError, VZ_ERROR_DOMAIN, VZ_INVALID_CONFIGURATION, VZ_VM_LIMIT_EXCEEDED, extra_disks_note,
};
use objc2_foundation::NSError;
use objc2_virtualization::VZErrorCode;

#[derive(Debug)]
pub(super) enum Failure {
    /// An `NSError` from Virtualization.framework or Foundation: its [`ns_error::chain`], and its text with any notes.
    Ns { message: String, errors: Vec<NsError> },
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
        let errors = ns_error::chain(error);
        Failure::Ns {
            message: errors[0].text.clone(),
            errors,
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
            Failure::Ns { errors, .. } => extra_disks_note(&errors[0].domain, errors[0].code, disks),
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
            Failure::Ns { message, errors } => Failure::Ns {
                message: format!("{message}; {note}"),
                errors,
            },
            Failure::Helper(message) => Failure::Helper(format!("{message}; {note}")),
        }
    }

    pub(super) fn event(&self) -> Event {
        match self {
            Failure::Ns { message, errors } => Event::Error {
                message: message.clone(),
                errors: errors.clone(),
            },
            Failure::Helper(message) => Event::Error {
                message: message.clone(),
                errors: Vec::new(),
            },
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Ns { message, errors } => {
                write!(f, "{message} ({} {})", errors[0].domain, errors[0].code)?;
                for NsError { domain, code, text } in &errors[1..] {
                    write!(f, "; {domain} {code}: {text}")?;
                }
                Ok(())
            }
            Failure::Helper(message) => f.write_str(message),
        }
    }
}
