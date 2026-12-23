//! A hold on a file: a liveness mark. A process the hold is given to (a duplicate of the open file in it) keeps the hold
//! after the holder has closed its own copy, and the OS ends it when the last holder is gone, killed or not.
//!
//! A hold is exclusive ([`Hold`], the mark of a launch) or shared (a bare [`HeldFile`], the mark of a user of an
//! installed build): any number of shared holds go together, and none goes with an exclusive one.
//!
//! Windows: the file is open with a share mode that refuses the other holds: 0 for an exclusive one, reading alone for a
//! shared one. (A `LockFileEx` lock does not do: it belongs to the handle that took it, not to the file, and a duplicate
//! handle does not carry it. Measured.) Elsewhere: a `flock`, which belongs to the open file and so to every duplicate
//! of it.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use cosca::identity::ProcessId;

use super::FileId;
use crate::random;

// The private names of a claim file ===================================================================================
// Each has its builder and its parser side by side, so the sweep of the runtime directory reads back what a launch or
// a delete wrote.

/// The suffix of the name a claim file has while it is made (`<claim file>.new`), where the host cannot create a file
/// and hold it in one step: off Windows, the file is made and locked under this name and then linked to the claim
/// file's. A launch that dies in between leaves the name; the sweep deletes it.
const NEW_SUFFIX: &str = ".new";

/// The name the claim file `claim` has while it is made.
pub(crate) fn new_name(claim: &Path) -> PathBuf {
    let mut name = claim.as_os_str().to_owned();
    name.push(NEW_SUFFIX);
    PathBuf::from(name)
}

/// The claim file's name, if `name` is its name while it is made: the inverse of [`new_name`].
pub(crate) fn claim_of_new_name(name: &str) -> Option<&str> {
    name.strip_suffix(NEW_SUFFIX)
}

/// The suffix of the name a claim file is given just before it is deleted (`<claim file>.<16 hex>.del`, the digits
/// drawn for that delete), where the host can only free a name by renaming the file away: Windows, where a deleted
/// file keeps its name until its last handle closes (with POSIX semantics, where the file system has them, until the
/// file object closes). A deleter that dies in between leaves the name; the sweep deletes it.
const DELETING_SUFFIX: &str = ".del";

/// The bytes the digits of a deleting name are the hex of.
pub(crate) const DELETING_DRAW_BYTES: usize = 8;

/// The deleting name of the claim file `claim`, for the digits `draw` is the hex of.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "only the Windows host renames a claim file away; the tests use it everywhere"
    )
)]
pub(crate) fn deleting_name(claim: &Path, draw: [u8; DELETING_DRAW_BYTES]) -> PathBuf {
    let mut name = claim.as_os_str().to_owned();
    name.push(format!(".{}{DELETING_SUFFIX}", hex::encode(draw)));
    PathBuf::from(name)
}

/// The claim file's name, if `name` is its deleting name: the inverse of [`deleting_name`].
pub(crate) fn claim_of_deleting_name(name: &str) -> Option<&str> {
    let (claim, digits) = name.strip_suffix(DELETING_SUFFIX)?.rsplit_once('.')?;
    random::is_hex(digits, DELETING_DRAW_BYTES).then_some(claim)
}

// The hold ============================================================================================================

/// A held file, whichever kind of hold is on it: what can be given to a process. Dropping it ends this process's part
/// of the hold.
pub(crate) trait HeldFile: Send + Sync + fmt::Debug {
    /// The held file. A duplicate of it keeps the hold, so it goes to another process only through
    /// [`HeldFile::pass_to_spawn`] and [`HeldFile::share_with`].
    fn file(&self) -> &File;

    /// The first half of giving the hold to a process, before `cmd` spawns it; [`HeldFile::share_with`] is the second,
    /// once it exists. The process then keeps the hold after this one is dropped, until it exits, and no other process
    /// gets it. Off Windows the held file goes to the child as `descriptor`, which the caller picks and nothing else of
    /// `cmd` has, and stays close-on-exec here. Windows does nothing: a handle made inheritable for a child's spawn is
    /// inherited by any process spawned meanwhile by a spawn outside cosca's lock (std's, as devvm's sidecar tools and
    /// ssh are).
    fn pass_to_spawn(&self, cmd: &mut cosca::Command, descriptor: i32) -> io::Result<()>;

    /// The second half of giving the hold to `process`, which [`HeldFile::pass_to_spawn`] spawned. Windows puts a
    /// duplicate of the held file in it, not inheritable; elsewhere the process has it already and nothing is done. The
    /// caller holds `process` open, so its identity cannot be taken by another.
    fn share_with(&self, process: ProcessId) -> io::Result<()>;
}

/// An exclusive hold on a file. Only this kind can delete the file: a shared one would take it from the other holders.
pub(crate) trait Hold: HeldFile {
    /// The identity of the held file, read from the open file and not from a name: a name can be given to another file
    /// while the hold is kept.
    fn id(&self) -> io::Result<FileId>;

    /// Deletes the held file; the hold ends with it. The name is free when this returns, whoever else has the open
    /// file. The file is gone for good only once nobody else holds a duplicate.
    fn delete(self: Box<Self>) -> io::Result<()>;
}

/// How a try to take a hold went: an exclusive one, or with `HoldOutcome<dyn HeldFile>` a shared one. Nothing waits.
#[derive(Debug)]
pub(crate) enum HoldOutcome<H: ?Sized = dyn Hold> {
    Taken(Box<H>),
    /// Somebody else holds the file in a way that refuses this hold.
    Busy,
    /// There is no such file.
    Absent,
}

#[cfg(test)]
#[path = "hold_tests.rs"]
mod hold_tests;
