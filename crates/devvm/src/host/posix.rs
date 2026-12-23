//! What every Unix host (macOS, Linux) shares. A host type supplies only what differs ([`UnixOs`]), and is a [`Host`]
//! through the blanket impl below.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use cosca::identity::ProcessId;

use super::names::{posix_problem, unix_run_dir};
use super::{
    Accel, ChangeDirModeError, Entry, FileId, HeldFile, Hold, HoldOutcome, Host, Link, MakePrivateError,
    MakePrivateOutcome, ProcessWatch, SystemDirs, Unavailable, after_failed_write, create_new_with, look_failed,
    nearest_existing_dir,
};
use crate::backend::qemu::uds::UnixStream;
use crate::exit::ExitWidth;
use crate::{Arch, Result};

mod hold;
mod watch;

/// What a Unix host does in its own way: file modes and symlinks, and the VM pieces that differ between macOS and the
/// other Unix systems.
pub(super) trait UnixOs: Send + Sync {
    /// [`Host::accelerator`].
    fn accelerator(&self, arch: Arch) -> std::result::Result<Accel, Unavailable>;

    /// [`Host::detach`].
    fn detach(&self, cmd: &mut cosca::Command) -> Option<cosca::Containment>;

    /// [`Host::clone_file`].
    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// [`Host::macos_version`].
    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>>;

    /// [`Host::runs_macos_guests`].
    fn runs_macos_guests(&self) -> bool;

    /// Options that create a file readable and writable by its owner only, from the first moment it exists.
    fn private_options(&self) -> OpenOptions;

    /// [`Host::make_private`]: a mode with no group or other bits is left as it is; any other becomes
    /// `0600`, what `private_options` creates a file with.
    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError>;

    /// Options that open a file for reading and writing, and refuse a symlink at its name instead of opening what it
    /// leads to where the system can.
    fn hold_options(&self) -> OpenOptions;

    /// [`Host::socket_path_max`].
    fn socket_path_max(&self) -> usize;

    /// The effective user id; the runtime directory is per user.
    fn euid(&self) -> u32;

    /// A builder that makes a directory for the owner alone (mode `0700`) from the first moment it exists.
    fn private_dir(&self) -> DirBuilder;

    /// Who owns the object `metadata` describes, if it is not the user running this process.
    fn other_owner(&self, metadata: &Metadata) -> Option<String>;

    /// Whether `error` from `link(2)` says that the file system has no hard links, as opposed to refusing this link.
    fn lacks_hard_links(&self, error: &std::io::Error) -> bool;

    /// The identity of the object `metadata` describes, if this host has one.
    fn identity(&self, metadata: &Metadata) -> Option<FileId>;

    fn unix_mode(&self, metadata: &Metadata) -> Option<u32>;

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File>;

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()>;

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError>;

    fn read_link(&self, path: &Path) -> std::io::Result<String>;

    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()>;

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()>;

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry>;

    /// A reader and writer of `stream`, a connection to another process, that can be given a deadline.
    fn link(stream: UnixStream) -> std::io::Result<Box<dyn Link>>
    where
        Self: Sized;

    /// The bytes free to this user on the volume of `existing`, a path that is there.
    fn free_bytes(&self, existing: &Path) -> std::io::Result<u64>;

    /// [`Host::publish_dir`]. A host with a rename that refuses to replace does it in one step; one without can only
    /// call [`claim_then_rename`].
    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()>;
}

/// The accelerator of a Unix host that runs no VMs: none, naming the OS.
pub(super) fn not_supported() -> Unavailable {
    Unavailable {
        missing: format!(
            "{} hosts are not supported in this version of devvm",
            std::env::consts::OS
        ),
    }
}

/// Claims `to` with `create_dir`, which fails for anything that exists, and renames `from` over the claim: a rename of
/// a directory replaces an empty one. Of several that race for one name exactly one wins, but a kill between the two
/// steps leaves `to` empty. For a host with no rename that refuses to replace.
pub(super) fn claim_then_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    // The claim is empty, since only this call has it.
    std::fs::rename(from, to).map_err(|e| after_failed_write(to, e, || std::fs::remove_dir(to)))
}

/// A directory at `dir` that is the user's and is no link: `AlreadyExists` for anything else that has the name, and
/// `PermissionDenied` naming the owner for another account's directory. A failed look-up (a parent that cannot be
/// searched) keeps its kind and names the directory.
fn accept_existing(host: &dyn UnixOs, dir: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(dir).map_err(|e| look_failed(dir, e))?;
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is a link, not a directory", dir.display()),
        ));
    }
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is not a directory", dir.display()),
        ));
    }
    match host.other_owner(&metadata) {
        None => Ok(()),
        Some(owner) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is owned by {owner}, not by you", dir.display()),
        )),
    }
}

impl<M: UnixOs> Host for M {
    fn accelerator(&self, arch: Arch) -> std::result::Result<Accel, Unavailable> {
        UnixOs::accelerator(self, arch)
    }

    fn guest_reset(&self, _arch: Arch) -> std::result::Result<(), Unavailable> {
        Ok(())
    }

    fn socket_path_max(&self) -> usize {
        UnixOs::socket_path_max(self)
    }

    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        Ok(unix_run_dir(var("TMPDIR"), UnixOs::euid(self)))
    }

    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>> {
        Ok(Arc::new(watch::UnixWatch::new(id, M::link)?))
    }

    fn ansi_code_page(&self) -> Option<u32> {
        None
    }

    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>> {
        Ok(UnixOs::detach(self, cmd))
    }

    fn exit_width(&self) -> ExitWidth {
        ExitWidth::LowByte
    }

    fn quiet(&self, _cmd: &mut std::process::Command) {}

    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String> {
        debug_assert!(prefix.is_ascii());
        name.to_string_lossy().strip_prefix(prefix).map(str::to_owned)
    }

    fn system_dirs(&self) -> Option<SystemDirs> {
        None
    }

    /// Mode `0600` is set when the file is created, so there is no moment with wider permissions.
    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
        create_new_with(self.private_options(), path, bytes)
    }

    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError> {
        UnixOs::make_private(self, path)
    }

    fn unix_mode(&self, metadata: &Metadata) -> Option<u32> {
        UnixOs::unix_mode(self, metadata)
    }

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File> {
        UnixOs::create_new_with_mode(self, path, mode)
    }

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        UnixOs::create_dir_with_mode(self, path, mode)
    }

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        UnixOs::change_dir_mode(self, path, mode)
    }

    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        super::set_modified(path, UNIX_EPOCH + Duration::from_secs(u64::from(seconds)))
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        posix_problem(name)
    }

    fn cannot_hold_path(&self, _rel: &str) -> bool {
        false
    }

    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        UnixOs::publish_dir(self, from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        UnixOs::sync_dir(self, dir)
    }

    fn read_link(&self, path: &Path) -> std::io::Result<String> {
        UnixOs::read_link(self, path)
    }

    fn symlinks_have_kinds(&self) -> bool {
        false
    }

    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
        UnixOs::make_symlink(self, target, link, to_dir)
    }

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry> {
        UnixOs::open_entry(self, root, rel)
    }

    fn free_space(&self, dir: &Path) -> std::io::Result<u64> {
        self.free_bytes(nearest_existing_dir(dir)?)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        UnixOs::clone_file(self, from, to)
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        UnixOs::macos_version(self)
    }

    fn runs_macos_guests(&self) -> bool {
        UnixOs::runs_macos_guests(self)
    }

    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        match self.private_dir().create(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => accept_existing(self, dir),
            other => other,
        }
    }

    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        accept_existing(self, dir)
    }

    fn file_id(&self, path: &Path) -> std::io::Result<FileId> {
        let metadata = std::fs::symlink_metadata(path)?;
        self.identity(&metadata)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Unsupported, "this build cannot tell files apart"))
    }

    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId> {
        self.identity(&file.metadata()?)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Unsupported, "this build cannot tell files apart"))
    }

    fn volume_has_posix_unlink_rename(&self, _file: &File) -> std::io::Result<bool> {
        Ok(true)
    }

    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>> {
        hold::new(self, path)
    }

    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File> {
        hold::open_refusing_links(self, path, create)
    }

    fn open_held_read(&self, path: &Path) -> std::io::Result<File> {
        File::open(path)
    }

    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf> {
        let canonical = std::fs::canonicalize(opened_by)?;
        let unsupported = |e: &std::io::Error| e.kind() == std::io::ErrorKind::Unsupported;
        match (self.file_id_of_open(file), self.file_id(&canonical)) {
            (Ok(open), Ok(named)) if open != named => Err(std::io::Error::other(format!(
                "{} leads to another file than the one that was opened",
                opened_by.display()
            ))),
            (Err(e), _) | (_, Err(e)) if !unsupported(&e) => Err(e),
            // Equal, or a build that cannot tell files apart, where the name is all there is.
            _ => Ok(canonical),
        }
    }

    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome> {
        hold::existing(self, path)
    }

    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
        hold::shared(self, path)
    }

    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
        hold::shared_existing(self, path)
    }

    /// A delete is one `unlink` here, so nobody is ever half way through one.
    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }
}
