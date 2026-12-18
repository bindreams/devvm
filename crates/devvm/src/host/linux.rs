//! What Linux and the other Unix systems but macOS do in their own way. devvm runs no VMs on them: the accelerator
//! refuses the host, so nothing reaches the rest.

use std::path::Path;

use super::posix::not_supported;
use super::{Accel, Unavailable, cannot_clone};
use crate::Arch;

#[cfg(test)]
#[path = "linux_tests.rs"]
mod linux_tests;

pub(super) fn accelerator(_arch: Arch) -> Result<Accel, Unavailable> {
    Err(not_supported())
}

/// A plain spawn already outlives its parent; the host is refused earlier by `accelerator`.
pub(super) fn detach(_cmd: &mut cosca::Command) -> Option<cosca::Containment> {
    None
}

pub(super) fn clone_file(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(cannot_clone())
}

pub(super) fn macos_version() -> std::io::Result<Option<(u32, u32)>> {
    Ok(None)
}

pub(super) fn runs_macos_guests() -> bool {
    false
}
