//! A hold off Windows: a `flock`, which belongs to the open file and so to every duplicate of it.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use cosca::identity::ProcessId;

use super::UnixOs;
use crate::host::{
    FileId, HeldFile, Hold, HoldOutcome, after_failed_write, is_a_link, is_absent, new_name, refused_as_link,
    symlink_metadata_if_present,
};

/// An open file with a `flock` on it, exclusive or shared.
#[derive(Debug)]
struct FlockedFile(File);

/// The exclusive hold.
#[derive(Debug)]
struct FlockHold {
    held: FlockedFile,
    path: PathBuf,
    /// Read from the descriptor when the hold was taken; `None` for a host that cannot tell files apart.
    id: Option<FileId>,
}

impl FlockHold {
    fn of(file: File, path: &Path, host: &dyn UnixOs) -> std::io::Result<FlockHold> {
        let id = host.identity(&file.metadata()?);
        Ok(FlockHold {
            held: FlockedFile(file),
            path: path.to_owned(),
            id,
        })
    }
}

/// `error` from linking a claim file to its name, as the caller gets it: a file system that does not allow hard links
/// (`lacks_hard_links`, the host's verdict on `error`) is told so, with the way to another directory. Any other
/// failure (a name that exists, a permission that is missing, among them) is returned as it was.
fn link_error(error: std::io::Error, path: &Path, lacks_hard_links: bool) -> std::io::Error {
    if !lacks_hard_links {
        return error;
    }
    let dir = path.parent().unwrap_or(path);
    std::io::Error::new(
        error.kind(),
        format!(
            "{} does not allow hard links ({error}), which devvm needs there; set XDG_RUNTIME_DIR to use another \
             directory",
            dir.display()
        ),
    )
}

/// Creates and holds `path` (see `Host::hold_new`): made and locked as `<path>.new`, then hard-linked to `path`. A file
/// at either name is `AlreadyExists`, and the caller then draws another name: a `.new` that could not be removed is a
/// dead launch's leftover, which the sweep reclaims. Any other failure names the file it could not remove.
pub(super) fn new(host: &dyn UnixOs, path: &Path) -> std::io::Result<Box<dyn Hold>> {
    let private = new_name(path);
    let file = host
        .private_options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&private)?;
    let made = match file.try_lock() {
        Ok(()) => FlockHold::of(file, path, host).and_then(|hold| {
            std::fs::hard_link(&private, path).map(|()| hold).map_err(|e| {
                let lacks_hard_links = host.lacks_hard_links(&e);
                link_error(e, path, lacks_hard_links)
            })
        }),
        Err(TryLockError::WouldBlock) => Err(std::io::Error::other(format!(
            "{} was locked by another process as it was created",
            private.display()
        ))),
        Err(TryLockError::Error(e)) => Err(e),
    };
    // The private name goes whether or not the name was linked. A name that cannot be removed is a dead launch's
    // leftover, and the sweep reclaims it (`.new` is swept, and so is a free claim file).
    let unlinked = std::fs::remove_file(&private);
    match (made, unlinked) {
        (Ok(hold), Ok(())) => Ok(Box::new(hold)),
        (Ok(hold), Err(e)) => {
            drop(hold);
            let e = std::io::Error::new(e.kind(), format!("cannot remove {}: {e}", private.display()));
            Err(after_failed_write(path, e, || std::fs::remove_file(path)))
        }
        (Err(e), unlinked) => Err(after_failed_write(&private, e, || unlinked)),
    }
}

/// Opens the file at `path` for reading and writing with `UnixOs::hold_options`, making it if `create`. A link at
/// the name is `InvalidInput`, "is a link".
pub(super) fn open_refusing_links(host: &dyn UnixOs, path: &Path, create: bool) -> std::io::Result<File> {
    // Looked at first for a host whose options cannot refuse a link.
    if symlink_metadata_if_present(path)?.is_some_and(|meta| meta.is_symlink()) {
        return Err(is_a_link(path));
    }
    // The options refuse a link that appeared since the look.
    host.hold_options()
        .create(create)
        .open(path)
        .map_err(|e| refused_as_link(path, e))
}

/// Holds the file at `path` if nobody else does, through [`open_refusing_links`].
pub(super) fn existing(host: &dyn UnixOs, path: &Path) -> std::io::Result<HoldOutcome> {
    let file = match open_refusing_links(host, path, false) {
        Ok(file) => file,
        Err(e) if is_absent(&e) => return Ok(HoldOutcome::Absent),
        Err(e) => return Err(e),
    };
    match file.try_lock() {
        Ok(()) => Ok(HoldOutcome::Taken(Box::new(FlockHold::of(file, path, host)?))),
        Err(TryLockError::WouldBlock) => Ok(HoldOutcome::Busy),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Holds the file at `path` shared, making it if it is missing, through [`open_refusing_links`]; `None` while somebody
/// holds it exclusively.
pub(super) fn shared(host: &dyn UnixOs, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
    lock_shared(open_refusing_links(host, path, true)?)
}

/// Holds the file at `path` shared if it is there, through [`open_refusing_links`].
pub(super) fn shared_existing(host: &dyn UnixOs, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
    match open_refusing_links(host, path, false) {
        Ok(file) => Ok(lock_shared(file)?.map_or(HoldOutcome::Busy, HoldOutcome::Taken)),
        Err(e) if is_absent(&e) => Ok(HoldOutcome::Absent),
        Err(e) => Err(e),
    }
}

fn lock_shared(file: File) -> std::io::Result<Option<Box<dyn HeldFile>>> {
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(Box::new(FlockedFile(file)))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl HeldFile for FlockedFile {
    fn file(&self) -> &File {
        &self.0
    }

    /// A duplicate of the file: the lock belongs to the open file, so the duplicate keeps it. The program does not know
    /// it is there. The copy here is close-on-exec, as every file std opens is.
    fn pass_to_spawn(&self, cmd: &mut cosca::Command, descriptor: i32) -> std::io::Result<()> {
        let duplicate = self.0.try_clone()?;
        cmd.fd(descriptor, cosca::Stdio::from_file(duplicate))
            .map(drop)
            .map_err(std::io::Error::other)
    }

    /// Nothing: `pass_to_spawn` gave the process the hold.
    fn share_with(&self, _process: ProcessId) -> std::io::Result<()> {
        Ok(())
    }
}

impl HeldFile for FlockHold {
    fn file(&self) -> &File {
        self.held.file()
    }

    fn pass_to_spawn(&self, cmd: &mut cosca::Command, descriptor: i32) -> std::io::Result<()> {
        self.held.pass_to_spawn(cmd, descriptor)
    }

    fn share_with(&self, process: ProcessId) -> std::io::Result<()> {
        self.held.share_with(process)
    }
}

impl Hold for FlockHold {
    fn id(&self) -> std::io::Result<FileId> {
        self.id
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Unsupported, "this build cannot tell files apart"))
    }

    /// Unlinks the name while the lock is still held, so nobody holds a file that has another's name. A name that is
    /// already gone is fine: a sweep and a record's cleanup can race for one claim.
    fn delete(self: Box<Self>) -> std::io::Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(e) if is_absent(&e) => Ok(()),
            other => other,
        }
    }
}

#[cfg(test)]
#[path = "hold_tests.rs"]
mod hold_tests;
