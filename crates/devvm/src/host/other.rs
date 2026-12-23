//! A host with no mode bits to set, no symlinks to make and no VMs to run. It is the host on no supported platform; it
//! exists so that the tests of what every Unix host shares run everywhere.

use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::path::Path;
use std::time::SystemTime;

use super::posix::{UnixOs, claim_then_rename, not_supported};
use super::{
    Accel, ChangeDirModeError, Entry, FileId, Link, MakePrivateError, MakePrivateOutcome, Unavailable, cannot_clone,
    is_a_link,
};
use crate::Arch;
use crate::backend::qemu::uds::UnixStream;

pub(crate) struct OtherHost;

/// Sets the modification time of the file or directory `path` through a read-only handle: the one way `std` reaches a
/// directory. No supported platform selects this function and nothing tests it; the build only type-checks it.
pub(crate) fn set_modified(path: &Path, time: SystemTime) -> std::io::Result<()> {
    File::open(path)?.set_modified(time)
}

impl UnixOs for OtherHost {
    fn accelerator(&self, _arch: Arch) -> Result<Accel, Unavailable> {
        Err(not_supported())
    }

    /// Nothing to detach from: the host is refused earlier by `accelerator`.
    fn detach(&self, _cmd: &mut cosca::Command) -> Option<cosca::Containment> {
        None
    }

    fn clone_file(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        Err(cannot_clone())
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        Ok(None)
    }

    fn runs_macos_guests(&self) -> bool {
        false
    }

    fn link(_stream: UnixStream) -> std::io::Result<Box<dyn Link>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    fn private_options(&self) -> OpenOptions {
        OpenOptions::new()
    }

    /// There are no mode bits here; the file only has to be there, and not be a link.
    fn make_private(&self, path: &Path) -> Result<MakePrivateOutcome, MakePrivateError> {
        let meta = std::fs::symlink_metadata(path).map_err(MakePrivateError::Check)?;
        if meta.is_symlink() {
            return Err(MakePrivateError::Check(is_a_link(path)));
        }
        Ok(MakePrivateOutcome::Unchanged)
    }

    /// No file system here lacks hard links.
    fn lacks_hard_links(&self, _error: &std::io::Error) -> bool {
        false
    }

    fn hold_options(&self) -> OpenOptions {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        options
    }

    /// `sun_path` is 108 bytes, as on Windows, the platform whose limit this host copies.
    fn socket_path_max(&self) -> usize {
        107
    }

    /// There are no user ids here; every user is user 0.
    fn euid(&self) -> u32 {
        0
    }

    fn private_dir(&self) -> DirBuilder {
        DirBuilder::new()
    }

    fn other_owner(&self, _metadata: &Metadata) -> Option<String> {
        None
    }

    fn identity(&self, _metadata: &Metadata) -> Option<FileId> {
        None
    }

    fn free_bytes(&self, _existing: &Path) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this host cannot tell free space",
        ))
    }

    fn unix_mode(&self, _metadata: &Metadata) -> Option<u32> {
        None
    }

    fn create_new_with_mode(&self, path: &Path, _mode: u32) -> std::io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(path)
    }

    fn create_dir_with_mode(&self, path: &Path, _mode: u32) -> std::io::Result<()> {
        std::fs::create_dir(path)
    }

    fn change_dir_mode(
        &self,
        _path: &Path,
        _mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        Ok(None)
    }

    fn sync_dir(&self, _dir: &Path) -> std::io::Result<()> {
        Ok(())
    }

    /// A kill between the two steps leaves `to` empty; this host exists for tests only.
    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        claim_then_rename(from, to)
    }

    fn read_link(&self, _path: &Path) -> std::io::Result<String> {
        Err(std::io::Error::other("this build has no symlink support"))
    }

    fn make_symlink(&self, _target: &str, _link: &Path, _to_dir: bool) -> std::io::Result<()> {
        Err(std::io::Error::other("this build has no symlink support"))
    }

    fn open_entry(&self, _root: &Path, _rel: &str) -> std::io::Result<Entry> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this build cannot look at a path by name",
        ))
    }
}
