//! How a helper ended, from the file it writes its last event to (`devvm_vz_helper::protocol`): the one source for a
//! helper that this process launched and for one that it found by its record, whose exit status the OS does not tell it.

use std::path::{Path, PathBuf};

use super::control::{Event, error_of};
use crate::host::is_absent;
use crate::progress::Progress;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "ending_tests.rs"]
mod ending_tests;

/// The file of the helper whose VM writes `serial_log`, in the same directory.
pub(super) fn ending_file(serial_log: &Path) -> PathBuf {
    serial_log.with_file_name("vz-ending.json")
}

/// Deletes `file`, which an earlier helper of its directory left. Contract: that helper has exited.
pub(super) fn forget(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if !is_absent(&e) => Err(Error::io(ErrorKind::Io, format!("cannot delete {}", file.display()), e)),
        _ => Ok(()),
    }
}

/// How the helper that `file` is for ended, once it has exited; the inner error is what its VM, or its install, failed
/// with. `None` when the file does not say: it is not there, holds no last event, or cannot be read, which is warned of.
pub(super) fn read(file: &Path, progress: &dyn Progress) -> Option<Result<()>> {
    let line = match std::fs::read_to_string(file) {
        Ok(line) => line,
        Err(e) => {
            if !is_absent(&e) {
                progress.warn(&format!("cannot read {}: {e}", file.display()));
            }
            return None;
        }
    };
    match Event::parse(&line).ok()? {
        Event::Stopped | Event::Installed => Some(Ok(())),
        Event::Error { message, errors } => {
            let error = error_of(&message, &errors);
            let kind = error.kind();
            Some(Err(error.with_context(kind, "the VM ended with an error")))
        }
        Event::Relay { .. } | Event::Running | Event::UsbAttached | Event::Progress { .. } | Event::State { .. } => {
            None
        }
    }
}
