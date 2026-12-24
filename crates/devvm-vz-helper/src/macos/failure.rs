//! Why a VM operation failed.

use devvm_vz_helper::args::Disk;
use devvm_vz_helper::ns_error;
use devvm_vz_helper::protocol::{
    Event, NsError, VZ_ERROR_DOMAIN, VZ_INVALID_CONFIGURATION, VZ_VM_LIMIT_EXCEEDED, extra_disks_note, with_errors,
};
use objc2_foundation::NSError;
use objc2_virtualization::VZErrorCode;

#[derive(Debug)]
pub(super) enum Failure {
    /// An `NSError` from Virtualization.framework or Foundation: its [`ns_error::chain`], and the helper's notes on it.
    Ns {
        first: NsError,
        beneath: Vec<NsError>,
        notes: Vec<String>,
    },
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
        let (first, beneath) = ns_error::chain(error);
        Failure::Ns {
            first,
            beneath,
            notes: Vec::new(),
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
            Failure::Ns { first, .. } => extra_disks_note(&first.domain, first.code, disks),
            Failure::Helper(_) => None,
        };
        match note {
            Some(note) => self.noted(&note),
            None => self,
        }
    }

    /// The failure, with `note` added to its message.
    pub(super) fn noted(mut self, note: &str) -> Failure {
        match &mut self {
            Failure::Ns { notes, .. } => notes.push(note.to_owned()),
            Failure::Helper(message) => *message = format!("{message}; {note}"),
        }
        self
    }

    pub(super) fn event(&self) -> Event {
        match self {
            Failure::Ns { first, beneath, notes } => Event::Error {
                message: std::iter::once(&first.text)
                    .chain(notes)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("; "),
                errors: std::iter::once(first).chain(beneath).cloned().collect(),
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
        match self.event() {
            Event::Error { message, errors } => f.write_str(&with_errors(&message, &errors)),
            _ => unreachable!("a failure's event is an error"),
        }
    }
}
