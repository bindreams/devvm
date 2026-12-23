//! What differs between host operating systems, behind one trait. The implementation is chosen here and only here, by
//! the `cfg`s on the module declarations, on [`Current`], on `platform` and on [`set_modified`] below; no code under
//! `host/` selects one.
//! (`backend/qemu/uds.rs` only names the AF_UNIX stream type each OS has.)

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cosca::identity::ProcessId;

use crate::exit::ExitWidth;
use crate::{Arch, Result};

#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;

mod entry;
mod file_id;
mod hold;
#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub(crate) mod names;
#[cfg_attr(
    any(unix, windows),
    allow(
        dead_code,
        reason = "the host on neither Unix nor Windows; the tests use it everywhere"
    )
)]
mod other;
mod posix;
#[cfg(unix)]
pub(crate) mod unix;
#[cfg(all(unix, not(target_os = "macos")))]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
pub(crate) mod watch;
#[cfg(windows)]
pub(crate) mod windows;

pub(crate) use entry::{
    Entry, failed, is_a_link, is_absent, look_failed, nearest_existing_dir, refused_as_link,
    symlink_metadata_if_present,
};
pub(crate) use file_id::{Comparison, FileId};
#[cfg_attr(
    not(windows),
    allow(
        unused_imports,
        reason = "only the Windows host renames a claim file away; the tests use it everywhere"
    )
)]
pub(crate) use hold::{DELETING_DRAW_BYTES, deleting_name};
pub(crate) use hold::{HeldFile, Hold, HoldOutcome, claim_of_deleting_name, claim_of_new_name, new_name};
pub(crate) use watch::{Link, ProcessWatch};

/// How [`Host::make_private`] found its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MakePrivateOutcome {
    /// The file was not the user's alone, and now is.
    Changed,
    /// The file was the user's alone already, and was not written to.
    Unchanged,
}

/// How [`Host::make_private`] failed. Each variant says what is known of the file's protection.
#[derive(Debug)]
pub(crate) enum MakePrivateError {
    /// The protection could not be looked at, or the name is a link or not a regular file: whether the file is private
    /// is not known.
    Check(std::io::Error),
    /// The file is not private, and could not be made so.
    Change(std::io::Error),
}

impl fmt::Display for MakePrivateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MakePrivateError::Check(_) => "cannot check the protection of the file",
            MakePrivateError::Change(_) => "cannot make the file private",
        })
    }
}

impl std::error::Error for MakePrivateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let (MakePrivateError::Check(source) | MakePrivateError::Change(source)) = self;
        Some(source)
    }
}

/// How [`Host::change_dir_mode`] failed. Nothing was changed.
#[derive(Debug)]
pub(crate) enum ChangeDirModeError {
    /// The directory could not be opened to change it: a link, not a directory, gone, or (`PermissionDenied`) one its
    /// owner cannot read.
    Open(std::io::Error),
    /// The directory was opened and its mode could not be set.
    Change(std::io::Error),
}

#[cfg(not(any(unix, windows)))]
use other::OtherHost as Current;
#[cfg(test)]
pub(crate) use other::OtherHost;
#[cfg(unix)]
use unix::UnixHost as Current;
#[cfg(windows)]
use windows::WindowsHost as Current;

#[cfg(not(any(unix, windows)))]
pub(crate) use other::set_modified;
#[cfg(unix)]
pub(crate) use unix::set_modified;
#[cfg(windows)]
pub(crate) use windows::set_modified;

/// How a hypervisor is reached on this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Accel {
    Whpx,
    Kvm,
    Hvf,
    /// QEMU's software emulation; works everywhere, slowly.
    Tcg,
}

impl Accel {
    /// How QEMU's `-accel` and `devvm doctor` name it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Accel::Whpx => "whpx",
            Accel::Kvm => "kvm",
            Accel::Hvf => "hvf",
            Accel::Tcg => "tcg",
        }
    }
}

/// The host cannot run VMs; `missing` names the piece that is absent.
#[derive(Debug)]
pub struct Unavailable {
    pub missing: String,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.missing)
    }
}

impl std::error::Error for Unavailable {}

/// The Windows directories, as the OS reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SystemDirs {
    pub root: PathBuf,
    pub system32: PathBuf,
}

pub(crate) trait Host: Send + Sync {
    /// The accelerator for guests of `arch`, or what is missing.
    fn accelerator(&self, arch: Arch) -> std::result::Result<Accel, Unavailable>;

    /// Whether a running guest of `arch` can be reset inside its VM process (a QMP `system_reset`). The error says what
    /// the host lacks; nothing is sent to a VM to find out.
    fn guest_reset(&self, arch: Arch) -> std::result::Result<(), Unavailable>;

    /// The longest AF_UNIX socket path this OS binds, in bytes: `sun_path` without its terminating NUL.
    fn socket_path_max(&self) -> usize;

    /// Where this user's runtime state (the QMP sockets) goes when `XDG_RUNTIME_DIR` is not usable, resolved from the
    /// OS and `var` (the environment) and created by nobody. Windows: `<ProgramData>\devvm-run-<16 hex of SHA-256 of
    /// the user's SID>`, from the known folder and the process token, never from the environment. Elsewhere:
    /// `<TMPDIR or /tmp>/devvm-run-<euid>`. An error names the OS call that failed.
    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf>;

    /// Watches the process `id` names. On Windows its exit ends a read of that process's control socket through the
    /// watch's `link` even when the OS never ends the stream (Windows can lose the end of an AF_UNIX stream); elsewhere
    /// the link is the bare stream and a read ends when the peer closes it, and the exit is seen by `has_exited` and
    /// `pause`. A process that has exited already is a watch that reports it. An error means the OS would not let the
    /// process be watched.
    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>>;

    /// The ANSI code page of this process (`GetACP`); `None` off Windows.
    fn ansi_code_page(&self) -> Option<u32>;

    /// Starts the contained `cmd` apart from devvm's terminal, so no console control event or terminal signal reaches
    /// the VM: Windows gives it no console, macOS a session of its own (`setsid`, through cosca's `Session`
    /// containment). It never breaks the process away from an enclosing job.
    ///
    /// Returns the containment the spawned process must report, where detaching can leave it weaker than `cmd` asked;
    /// [`check_containment`](crate::contain::check_containment) refuses a VM contained more weakly.
    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>>;

    /// How many bits of a guest exit code this host's processes can pass on.
    fn exit_width(&self) -> ExitWidth;

    /// Prepares a short non-interactive tool (`qemu-img`, `git`, `ssh -G`) to run without a console window.
    fn quiet(&self, cmd: &mut std::process::Command);

    /// What follows `prefix` in the environment variable `name`, if `name` starts with it as this host compares
    /// names; the rest is lossy UTF-8. `prefix` is ASCII. Windows compares with `CompareStringOrdinal` (ignore case, OS
    /// uppercase table: U+017F is no `S`); elsewhere bytes must be equal.
    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String>;

    /// The Windows and System32 directories from the OS (never from the environment); `None` off Windows.
    fn system_dirs(&self) -> Option<SystemDirs>;

    /// Creates `path` with `bytes`, synced, and returns the file open for writing after them; fails with `AlreadyExists`
    /// instead of replacing a file. A caller that writes on goes through the returned file, not through `path` again:
    /// the name may have been replaced by then. On a volume that keeps
    /// permissions, only the current user can read it, from the moment it exists: Unix creates it with mode `0600`,
    /// Windows with a protected DACL granting only the user, so a directory ACL that lets others read does not reach it.
    /// A volume without permissions (FAT32, exFAT) cannot restrict it. On Windows the file names no owner, so a network
    /// share that refuses a named owner still accepts it.
    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File>;

    /// Restricts the existing file `path` the way [`write_private`](Host::write_private) restricts a new one: the
    /// current user alone can read it, whatever it had before (a Unix mode with a group or other bit becomes `0600`; on
    /// Windows a protected DACL granting only the user, which replaces an inherited one). The contents are not touched.
    /// No file is `NotFound`, in [`Check`](MakePrivateError::Check).
    ///
    /// A link at `path` is not followed and not restricted: it is `InvalidInput`, "is a link", in `Check`. The file is
    /// opened once, and the check and the change are made on that one file. On Unix, a FIFO (which is not waited on) or a
    /// directory is `InvalidInput`, "not a regular file", in `Check`; what cannot be opened (a socket, a file the user
    /// cannot read) fails with the open's own error in `Check`. A key devvm cannot read is refused before this point
    /// anyway.
    ///
    /// A file that is restricted already is not written to; on Unix that is any mode without group or other bits (`0400`
    /// too).
    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError>;

    /// The Unix mode of what `metadata` describes; `None` on Windows, whose files have no permission bits.
    fn unix_mode(&self, metadata: &std::fs::Metadata) -> Option<u32>;

    /// Creates the file `path`, open for writing, with the permission bits `mode` less the process umask, which the
    /// kernel applies. A file that is there already is `AlreadyExists`. On Windows `mode` is ignored and the file gets
    /// the ACL its directory hands down.
    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File>;

    /// Makes the directory `path`, whose parent exists, with the permission bits `mode` less the process umask. On
    /// Windows `mode` is ignored and the directory gets the ACL its parent hands down.
    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()>;

    /// Sets the mode of the directory `path` to what `mode` makes of the one it has, which no umask touches, and returns
    /// the mode it had. A directory that has that mode already is only looked at; any other is opened once, following
    /// no symlink, and the change is made on what was opened. `Open` errors: a symlink is `InvalidInput` ("is a link"),
    /// any other non-directory `NotADirectory`, a directory its owner cannot read `PermissionDenied`. Windows keeps no
    /// mode: `None`, and nothing is opened.
    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError>;

    /// Sets the modification time of the file or directory `path` to `seconds` since 1970 ([`set_modified`] takes any
    /// date). It needs no write access to the contents, so a file that is read-only to its owner takes it.
    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()>;

    /// Why `name`, a file name taken from a guest, cannot be one file name in a directory on this host (a Windows
    /// host refuses `a\b`, `C:\z`, device names and more); `None` when it can.
    fn file_name_problem(&self, name: &str) -> Option<String>;

    /// Whether this host reads some segment of `rel` (`/`-separated, a path git lists) as other than a file name, so
    /// the path is no file git tracks here (a Windows host reads `name:stream` and `d:x` that way). Decided from the
    /// text alone, before the file system is asked anything.
    fn cannot_hold_path(&self, rel: &str) -> bool;

    /// Moves the file or symlink `from` over `to`, replacing what is there even when it is read-only (Windows refuses
    /// to rename over a read-only file). A directory at `to` is an error.
    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// Moves the directory `from` to `to`, which nobody has: an existing `to`, even an empty directory, is
    /// `AlreadyExists` and nothing changes. Unlike a rename, it is a publish: of several that race for one name,
    /// exactly one wins. Where the file system has a rename that refuses to replace (Windows, Linux, macOS), `to` is
    /// there in full or not at all; where it has none (NFS, some FUSE mounts, old kernels) `to` is claimed first, and
    /// a kill between the claim and the move leaves it empty.
    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// Flushes the entries of `dir` to disk, so a file or directory made in it survives a crash. Does nothing on
    /// Windows, where the file system journals them.
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()>;

    /// What the symlink at `path` points to, spelled with `/` as SFTP and Unix guests do; fails with `InvalidData` when
    /// the target is not valid Unicode.
    fn read_link(&self, path: &Path) -> std::io::Result<String>;

    /// Whether this host makes a symlink to a directory and a symlink to a file differently (Windows does), so
    /// [`Host::make_symlink`] needs to be told which the target is. A copy looks at the target of a guest link only
    /// when this is `true`.
    fn symlinks_have_kinds(&self) -> bool;

    /// Creates the symlink `link` pointing to `target`, a `/`-separated text taken from a guest. `to_dir` says whether
    /// the target is a directory, which a host with [`Host::symlinks_have_kinds`] needs to know; any other host
    /// ignores it. Fails with `PermissionDenied`, naming the cause, where
    /// this host cannot make symlinks (Windows without Developer Mode or an elevated token).
    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()>;

    /// Makes `dir`, one level, for this user alone from the moment it exists (Unix: mode `0700`; Windows: owner the
    /// user and a protected DACL with the user's one entry), or accepts a directory that exists and is the user's.
    /// Anything else at `dir` is refused: a file, a link or junction, and a directory of another account
    /// (`PermissionDenied`, `<dir> is owned by <account>, not by you`). The owner is the whole check: a directory the
    /// user owns with a looser mode or DACL is accepted, since that is the user's own setting. A missing parent is
    /// `NotFound`.
    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()>;

    /// The check [`Host::create_runtime_dir`] applies to a directory that exists, with nothing made: `Ok` for a
    /// directory that is the user's and is no link, and the same refusals for anything else. A directory that is not
    /// there is `NotFound`.
    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()>;

    /// The identity of the file `path` names, not of what a link there points to. It needs no access to the contents,
    /// so it reads the identity of a file that is held (see [`Hold`]).
    fn file_id(&self, path: &Path) -> std::io::Result<FileId>;

    /// The identity of the open file `file`, whatever its name leads to now. While `file` stays open
    /// the id cannot be given to another file (ext4 reuses an inode only after the last close). On Windows it fails
    /// with `InvalidInput` on a volume without file ids (exFAT, FAT32); a build without file ids fails `Unsupported`.
    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId>;

    /// Whether the volume of the open file `file` has POSIX unlink and rename, which devvm's lock files rely on (NTFS
    /// and ReFS have it; exFAT, FAT32 and SMB do not). Hosts other than Windows have it everywhere.
    fn volume_has_posix_unlink_rename(&self, file: &File) -> std::io::Result<bool>;

    /// Creates `path`, which must not exist (`AlreadyExists`), private to the user, and holds it. The name never
    /// exists without the hold: off Windows the file is made and locked as `<path>.new` and then linked to `path`
    /// (a launch killed in between leaves the `.new` file; a file there is `AlreadyExists` too). A file system that
    /// does not allow hard links is an error that names the directory and `XDG_RUNTIME_DIR`.
    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>>;

    /// Opens the lock file `path` for reading and writing with the default sharing (other opens, deletes and renames
    /// are allowed), making it if `create`. A link at `path` is `InvalidInput`, "is a link": it is not opened through,
    /// so a lock is never taken on what a link leads to. A host whose open cannot refuse a link (`OtherHost`) looks at
    /// the name first, so a link made between the look and the open is followed there.
    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File>;

    /// Opens the file `path` for reading and keeps it as it is for as long as the handle lives: nobody can open it for
    /// writing, delete it, rename it or rename another file onto its name, while any number of readers still can
    /// (Windows: share mode `FILE_SHARE_READ` only). A link at `path` is followed. A file that another program has
    /// open for writing, or locked against readers, is `ResourceBusy`, "open for writing". A host that cannot deny
    /// those (everything but Windows) opens it as `File::open` does.
    ///
    /// A build holds its Windows ISO this way from the moment it keys the layer until the guest's disk has its own
    /// read-only handle: QEMU opens the ISO read-only with the default sharing, which this mode allows.
    fn open_held_read(&self, path: &Path) -> std::io::Result<File>;

    /// The path of `file`, opened by [`Host::open_held_read`] at `opened_by`, with no link in it: a program that opens
    /// the file by name opens this file, where `opened_by` can be pointed elsewhere by re-making a junction or a
    /// symlink in it. Windows reads it from the handle (`GetFinalPathNameByHandle`), which fails on a volume that has
    /// no DOS path. Elsewhere it is the canonical path of `opened_by`, refused unless it leads to `file` still;
    /// `Unsupported` where a build cannot tell files apart.
    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf>;

    /// Holds the existing file `path` if nobody else does. It never waits and never creates the file, and a link at
    /// `path` is `InvalidInput`, "is a link": it is not opened through.
    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome>;

    /// Holds the file `path` shared, making it if it is missing (its directory exists); `None` while somebody holds it
    /// exclusively. Any number of shared holds go together, and while one lasts [`Host::hold_existing`] is `Busy`. It
    /// never waits, and a link at `path` is refused as `hold_existing` refuses it.
    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>>;

    /// [`Host::hold_shared`] of a file that is there: a missing one is `Absent` and is not made.
    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>>;

    /// Removes `path`, a leftover claim file under its deleting name ([`deleting_name`]): its name may stay until the
    /// last handle to the file closes. `Ok` also when someone is deleting it right now (Windows: it is held, or its
    /// deletion is pending), which is theirs to finish. Any other failure, `NotFound` included, is returned.
    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()>;

    /// The bytes free to this user in `dir`, or in its nearest ancestor that exists when `dir` is not made yet. A
    /// failed look at an ancestor is the error, never "no space"; so is a file there, which no directory can be made
    /// below (`NotADirectory`). A host that cannot tell fails `Unsupported`.
    fn free_space(&self, dir: &Path) -> std::io::Result<u64>;

    /// Makes `to`, which must not exist (`AlreadyExists`), a copy of the file `from` that shares its blocks until
    /// either is written: APFS `clonefile`. A link at `from` is cloned as a link. A failure names both paths, and says
    /// so when they are on two volumes (`CrossesDevices`) or the volume has no clones; every host but macOS fails
    /// `Unsupported`.
    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// The major and minor version of macOS this host runs (`kern.osproductversion`); `None` on other hosts. A failed
    /// read, or text that is no version, is an error naming it.
    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>>;

    /// Whether this host has Virtualization.framework's macOS guests: a Mac with Apple silicon. Says nothing about the
    /// version of macOS they need.
    fn runs_macos_guests(&self) -> bool;

    /// Looks at `rel` (`/`-separated, a path git lists) below the directory `root`, by name, without following a link
    /// at the last name: its kind comes from `symlink_metadata`, and a regular file is opened for reading and
    /// confirmed to be one from the open handle. A path that is gone, or is below a file, or has a name the host
    /// cannot hold, is [`Entry::Absent`]. A link above the last name is not looked for; the caller checks the
    /// directories. Fails with `Unsupported` where a host has no such look.
    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry>;
}

/// [`Host::clone_file`] of a host without file clones: every host but macOS.
fn cannot_clone() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, "this host cannot clone files")
}

/// Creates `path` with `options` and writes `bytes`, which are on disk when it returns; the file is returned, open for
/// appending: a write lands at the end, wherever the file was cut. A file whose write failed is removed, so a
/// half-written secret is never left behind.
fn create_new_with(mut options: OpenOptions, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
    fill_new(options.append(true).create_new(true).open(path)?, path, bytes)
}

/// Writes `bytes` to `file`, open for writing and just created at `path`, and syncs them; the file is removed when that
/// fails, as in [`create_new_with`].
fn fill_new(mut file: File, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        return Err(after_failed_write(path, e, || std::fs::remove_file(path)));
    }
    Ok(file)
}

/// Removes the file `path`; one that is not there is as good as removed.
pub(crate) fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The bytes of the file `path` from byte `from` on: what a log grew by since a reader last looked. A `from` at or past
/// the end (the file is as long as the reader's mark, or was cut short) reads nothing. A file that is not there is the
/// error, which [`is_absent`] recognizes.
pub(crate) fn read_from(path: &Path, from: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `path` as the system spells it (its case, no links, no `..`), so that two spellings of one path compare equal; `path`
/// itself when that cannot be told, as for one that is not there.
pub(crate) fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Deletes whatever is at `path`, a name devvm owns, and succeeds when nothing is there: a link is deleted as a link and
/// never followed, a directory goes with everything under it, anything else is removed as a file.
///
/// Callers exclude other deleters and creators of the name.
pub(crate) fn remove_tree(path: &Path) -> std::io::Result<()> {
    match symlink_metadata_if_present(path).map_err(|e| look_failed(path, e))? {
        None => Ok(()),
        Some(meta) if meta.file_type().is_symlink() => remove_symlink(path),
        Some(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Some(_) => std::fs::remove_file(path),
    }
}

/// Removes the entries of `dir` that `is_leftover` accepts by name, each with `remove`: what a writer that died left
/// beside its files. The caller holds the lock every writer of `dir` takes, so none of them is in use. An entry that
/// cannot be read or removed (an antivirus holds it) is a warning naming it, not an error: it must not stop every
/// later write. A `dir` that cannot be listed at all is the error.
pub(crate) fn sweep(
    dir: &Path,
    is_leftover: &dyn Fn(&str) -> bool,
    remove: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<Vec<String>> {
    let listing = std::fs::read_dir(dir).map_err(|e| sweep_error("list", dir, e))?;
    Ok(sweep_listed(
        dir,
        listing.map(|entry| entry.map(|entry| entry.path())),
        is_leftover,
        remove,
    ))
}

/// [`sweep`] over the entries of `dir` as listed.
fn sweep_listed(
    dir: &Path,
    listing: impl IntoIterator<Item = std::io::Result<PathBuf>>,
    is_leftover: &dyn Fn(&str) -> bool,
    remove: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for entry in listing {
        match entry {
            Ok(path) => {
                let leftover = path
                    .file_name()
                    .is_some_and(|name| is_leftover(&name.to_string_lossy()));
                if leftover && let Err(e) = remove(&path) {
                    warnings.push(sweep_error("remove the leftover", &path, e).message().to_owned());
                }
            }
            Err(e) => warnings.push(sweep_error("read an entry of", dir, e).message().to_owned()),
        }
    }
    warnings
}

fn sweep_error(what: &str, path: &Path, source: std::io::Error) -> crate::Error {
    crate::Error::io(
        crate::ErrorKind::Io,
        format!("cannot {what} {}", path.display()),
        source,
    )
}

/// Removes the symlink `path`. A symlink to a directory is removed as a directory on Windows and as a file elsewhere;
/// a junction is removed as a directory.
pub(crate) fn remove_symlink(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
        .or_else(|as_file| std::fs::remove_dir(path).map_err(|as_dir| link_removal_failure(as_file, as_dir)))
}

/// The error of a symlink that could be removed neither as a file nor as a directory. The first failure is the cause on
/// every host but Windows, where it can be the second; both are said.
fn link_removal_failure(as_file: std::io::Error, as_dir: std::io::Error) -> std::io::Error {
    if as_file.to_string() == as_dir.to_string() {
        return as_file;
    }
    let text = format!("{as_file} (removing it as a directory link failed too: {as_dir})");
    std::io::Error::new(as_file.kind(), text)
}

/// The error of a write to `path` that failed with `error`, after `remove` took what the write left away. A leftover
/// that stays is named in the error: a retry would otherwise meet `AlreadyExists` with no explanation.
fn after_failed_write(
    path: &Path,
    error: std::io::Error,
    remove: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Error {
    match remove() {
        Ok(()) => error,
        Err(left) => std::io::Error::new(
            error.kind(),
            format!(
                "{error}; the leftover {} could not be removed either ({left})",
                path.display()
            ),
        ),
    }
}

/// The major and minor numbers of a macOS product version: `27.2.1` is `(27, 2)`, `27` is `(27, 0)`.
pub(crate) fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(minor) => minor.parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

/// The host this binary runs on.
pub(crate) fn current() -> &'static dyn Host {
    static CURRENT: Current = Current;
    &CURRENT
}

/// `Unavailable` unless `version`, as [`Host::macos_version`] returns it, is macOS `min` or later. The message is `need`,
/// the clause that says who needs which macOS, then what the host is; `mac` is what it calls a Mac.
pub(crate) fn require_macos(
    min: u32,
    need: &str,
    mac: &str,
    version: &std::io::Result<Option<(u32, u32)>>,
) -> crate::Result<(u32, u32)> {
    let lacks = match version {
        Ok(Some((major, minor))) if *major >= min => return Ok((*major, *minor)),
        Ok(Some((major, minor))) => format!("{mac} runs macOS {major}.{minor}"),
        Ok(None) => "this host is not macOS".to_owned(),
        Err(e) => format!("cannot tell {mac}'s version: {e}"),
    };
    Err(crate::Error::new(
        crate::ErrorKind::Unavailable,
        format!("{need}; {lacks}"),
    ))
}

/// How many bits of a guest exit code the host can pass on.
pub fn host_exit_width() -> ExitWidth {
    current().exit_width()
}
