//! The directory a build keeps its `copy` snapshots in, and the sweep of those of builds that died.
//!
//! A build names itself by `<hex>` and takes the lock `build-<hex>.lock` (`Locks::acquire_build_new_with`) before it
//! makes `<state>/builds/<hex>`, so a sweep that sees the directory sees the lock file of a live build, or of none (a
//! builder that died or finished unlinked it after the directory).
//!
//! A build that runs a machine of its own (a base build) records it in the directory ([`record_machine`]), and the sweep
//! of a dead build ends that machine before it removes the directory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::Engine;
use crate::backend::{EndError, MACOS_PROCESS_END_BOUND, MachineRecord, end_machine};
use crate::host::{Host, remove_tree, symlink_metadata_if_present};
use crate::instance::locks::Probe;
use crate::instance::record::{guest_parse, write_file};
use crate::store::lock::FileLock;
use crate::{Error, ErrorKind, GuestKind, Result, random};

#[cfg(test)]
#[path = "build_dir_tests.rs"]
mod build_dir_tests;

/// One build's directory, with the lock that names it held for as long as this lives. Dropping it (the build returned,
/// failed or unwound) ends the machine the build recorded, as [`sweep`] does, then removes the directory and the lock
/// file, still holding the lock. A machine that may still run, or whose process macOS has not ended within
/// [`MACOS_PROCESS_END_BOUND`], keeps both, with a warning, as in [`sweep`]; a removal that fails keeps the lock file,
/// with a warning, and the next [`sweep`] retries. A build that is killed leaves both.
pub(super) struct BuildDir<'a> {
    engine: &'a Engine,
    hex: String,
    path: PathBuf,
    _lock: FileLock,
}

impl<'a> BuildDir<'a> {
    pub(super) fn create(engine: &'a Engine) -> Result<BuildDir<'a>> {
        BuildDir::create_with(engine, &mut || {}, &mut || {})
    }

    /// `create`, with the seams of `Locks::acquire_build_new_with`.
    pub(super) fn create_with(
        engine: &'a Engine,
        between: &mut dyn FnMut(),
        before_look: &mut dyn FnMut(),
    ) -> Result<BuildDir<'a>> {
        let hex = hex::encode(random::bytes::<16>());
        let lock = engine
            .registry()
            .locks()
            .acquire_build_new_with(&hex, between, before_look)?;
        let build = BuildDir {
            engine,
            path: engine.dirs.builds().join(&hex),
            hex,
            _lock: lock,
        };
        // From here the guard removes the lock file, whether or not the directory is made.
        std::fs::create_dir_all(&build.path).map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("cannot create the build directory {}", build.path.display()),
                e,
            )
        })?;
        Ok(build)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BuildDir<'_> {
    fn drop(&mut self) {
        let progress = self.engine.progress();
        let deadline = Instant::now() + MACOS_PROCESS_END_BOUND;
        if !end_recorded_machine(self.engine, &self.hex, deadline) {
            return;
        }
        if let Err(e) = remove_tree(&self.path) {
            progress.warn(&format!("cannot remove {}: {e}", self.path.display()));
            return;
        }
        if let Err(e) = self.engine.registry().locks().remove_build(&self.hex) {
            progress.warn(e.message());
        }
    }
}

/// Removes the directory and the lock file of every build that is no longer running: the lock is free, or its file is
/// not there. The machine such a build recorded is killed first and its files outside the directory deleted; a
/// directory whose machine may still run stays. A build whose lock is held is skipped, and so is a name that is not a
/// build's. A problem is a warning on the progress channel that the next sweep retries (a machine that no devvm command
/// can end names the step by hand instead), and nothing the sweep could not look at is deleted. A directory
/// with no lock file is removed under `dead.lock`, which it only tries, so another deleter's tree is left to the next
/// sweep. It makes nothing but that `dead.lock` (and the locks directory), whenever a build it found has no lock file:
/// a directory with none, or a build that finished and unlinked its lock after the sweep listed it. `deadline` ends its
/// waits for macOS's processes for VMs that have ended; after it, each build gets one look.
pub(super) fn sweep(engine: &Engine, deadline: Instant) {
    let locks = engine.registry().locks();
    let progress = engine.progress();
    let mut builds = BTreeSet::new();
    match locks.build_locks() {
        Ok(found) => builds.extend(found),
        Err(e) => progress.warn(e.message()),
    }
    list_directories(engine, &mut builds);
    for hex in builds {
        match locks.try_build(&hex) {
            Ok(Probe::Held) => {}
            Ok(Probe::Free(_lock)) => {
                if end_recorded_machine(engine, &hex, deadline)
                    && remove_directory(engine, &hex)
                    && let Err(e) = locks.remove_build(&hex)
                {
                    progress.warn(e.message());
                }
            }
            // No lock file to serialize on. Two sweeps may end one machine: the kill goes by its identity, and the
            // second finds it gone. Two that remove one tree make each other fail on Windows, so the one that does not get
            // `dead.lock` leaves it to the next sweep. Its holder must not wait, so the machine is ended before.
            Ok(Probe::Gone) => {
                let dir = engine.dirs.builds().join(&hex);
                let recorded = match read_machine(&dir) {
                    Ok(recorded) => recorded,
                    // Another sweep may be deleting the file, which only `dead.lock` rules out.
                    Err(_) => match locks.deleting(|| read_machine(&dir)) {
                        Ok(Some(Ok(recorded))) => recorded,
                        Ok(Some(Err(why))) => {
                            warn_by_hand(engine, &hex, "check", &why);
                            continue;
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            progress.warn(&format!("cannot check the VM of build {hex}: {}", e.message()));
                            continue;
                        }
                    },
                };
                if !recorded.is_none_or(|recorded| end_build_machine(engine, &hex, &recorded, deadline)) {
                    continue;
                }
                match locks.deleting(|| remove_directory(engine, &hex)) {
                    Ok(_) => {}
                    Err(e) => progress.warn(&format!("cannot delete build {hex}: {}", e.message())),
                }
            }
            Err(e) => progress.warn(&format!("cannot look at the lock of build {hex}: {}", e.message())),
        }
    }
}

/// Adds the name of every directory of `<state>/builds` that is named like a build's.
fn list_directories(engine: &Engine, into: &mut BTreeSet<String>) {
    let progress = engine.progress();
    let builds = engine.dirs.builds();
    match symlink_metadata_if_present(&builds) {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(e) => {
            progress.warn(&format!("cannot look at {}: {e}", builds.display()));
            return;
        }
    }
    let entries = match std::fs::read_dir(&builds) {
        Ok(entries) => entries,
        Err(e) => {
            progress.warn(&format!("cannot list {}: {e}", builds.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                progress.warn(&format!("cannot list {}: {e}", builds.display()));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| random::is_hex(name, 16)) else {
            continue;
        };
        match is_directory(&entry.path()) {
            Ok(true) => {
                into.insert(name.to_owned());
            }
            Ok(false) => {}
            Err(e) => progress.warn(&format!("cannot tell what {} is: {e}", entry.path().display())),
        }
    }
}

/// Whether `path` is a directory, not a link to one.
fn is_directory(path: &Path) -> std::io::Result<bool> {
    Ok(symlink_metadata_if_present(path)?.is_some_and(|meta| meta.is_dir()))
}

/// Removes `<state>/builds/<hex>`; whether nothing is left of it. A failure is a warning.
fn remove_directory(engine: &Engine, hex: &str) -> bool {
    let path = engine.dirs.builds().join(hex);
    match remove_tree(&path) {
        Ok(()) => true,
        Err(e) => {
            engine
                .progress()
                .warn(&format!("cannot remove {}: {e}", path.display()));
            false
        }
    }
}

// The machine of a build ==============================================================================================

/// The file in a build's directory that names the machine the build runs.
const MACHINE_FILE: &str = "machine.json";

/// What [`MACHINE_FILE`] holds: the machine, and the guest kind that picks its backend.
pub(crate) struct BuildMachine {
    pub guest: GuestKind,
    pub machine: MachineRecord,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    guest: String,
    machine: MachineRecord,
}

/// Records `machine`, of a `guest` guest, as the machine of the build whose directory is `build`, replacing the one
/// recorded before. Call it before the machine first runs: a sweep after this process died then finds it.
pub(crate) fn record_machine(host: &dyn Host, build: &Path, guest: GuestKind, machine: &MachineRecord) -> Result<()> {
    let wire = Wire {
        guest: guest.as_str().to_owned(),
        machine: machine.clone(),
    };
    let text = serde_json::to_string_pretty(&wire).map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))?;
    write_file(host, build, MACHINE_FILE, &text)
}

/// The machine recorded in the build directory `build`; `None` when none is. The error says why the file cannot be
/// read.
pub(crate) fn read_machine(build: &Path) -> std::result::Result<Option<BuildMachine>, String> {
    let path = build.join(MACHINE_FILE);
    let unreadable = |why: &dyn std::fmt::Display| format!("cannot read {}: {why}", path.display());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable(&e)),
    };
    let wire: Wire = serde_json::from_str(&text).map_err(|e| unreadable(&e))?;
    let guest = guest_parse(&wire.guest).map_err(|why| unreadable(&why))?;
    Ok(Some(BuildMachine {
        guest,
        machine: wire.machine,
    }))
}

/// Ends the machine the build `hex` recorded, if any, as [`end_build_machine`] does; whether its directory may go. A
/// record that cannot be read keeps it, with a warning that names the step by hand. The caller holds the build's lock.
fn end_recorded_machine(engine: &Engine, hex: &str, deadline: Instant) -> bool {
    match read_machine(&engine.dirs.builds().join(hex)) {
        Ok(None) => true,
        Ok(Some(recorded)) => end_build_machine(engine, hex, &recorded, deadline),
        Err(why) => {
            warn_by_hand(engine, hex, "check", &why);
            false
        }
    }
}

/// Ends the machine that the build `hex` recorded ([`end_machine`]); whether the build's directory may go. A machine
/// that may still run keeps it, with a warning: one that a later devvm command may end is left to it, and one that no
/// devvm command can end (its process record cannot be checked, or no backend runs its guest) names the step by hand.
/// `deadline` is [`end_machine`]'s.
fn end_build_machine(engine: &Engine, hex: &str, recorded: &BuildMachine, deadline: Instant) -> bool {
    let progress = engine.progress();
    let left = |what: &str, why: &str| {
        progress.warn(&format!(
            "cannot {what} the VM of build {hex}: {why}; it is left for the next devvm command"
        ));
    };
    let backend = match engine.backends().for_guest(recorded.guest) {
        Ok(backend) => backend,
        Err(e) => {
            warn_by_hand(engine, hex, "stop", e.message());
            return false;
        }
    };
    let ended = end_machine(
        &**backend,
        &recorded.machine,
        engine.host(),
        Some(deadline),
        &mut |text| progress.warn(&format!("build {hex}: {text}")),
    );
    match &ended {
        Ok(()) => {}
        Err(EndError::Find(e)) if e.kind() == ErrorKind::ProcessRecord => {
            warn_by_hand(engine, hex, "check", e.message())
        }
        Err(EndError::Find(e)) => left("check", e.message()),
        Err(EndError::Kill(e)) => left("stop", e.message()),
        Err(EndError::Remains(e)) => left("clean up after", e.message()),
    }
    ended.is_ok()
}

/// Warns that no devvm command can end the machine of the build `hex`, with the step by hand.
fn warn_by_hand(engine: &Engine, hex: &str, what: &str, why: &str) {
    engine.progress().warn(&format!(
        "cannot {what} the VM of build {hex}: {why}; stop the VM by hand if it still runs, then delete {}",
        engine.dirs.builds().join(hex).display()
    ));
}
