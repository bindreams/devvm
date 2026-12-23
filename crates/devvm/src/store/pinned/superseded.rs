//! Removing the builds of a cache that no program needs any more.

use std::path::{Path, PathBuf};

use super::{EXTRACTION, clients, is_build_name, lock_file};
use crate::host::{Hold, HoldOutcome, Host, remove_tree};
use crate::progress::Progress;
use crate::store::quarantine::quarantine_path;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "superseded_tests.rs"]
mod superseded_tests;

#[cfg(all(test, not(target_os = "macos")))]
#[path = "superseded_non_unicode_tests.rs"]
mod superseded_non_unicode_tests;

/// A build nobody uses, and the hold that keeps it so. `None` when the build has no lock file: a devvm that would use it
/// makes one, which takes the extraction lock.
struct Unused {
    path: PathBuf,
    name: String,
    _hold: Option<Box<dyn Hold>>,
}

/// Removes every build in `root` that nobody uses and no client names, but `current`, the build just published. The
/// caller holds the extraction lock. A failure is a warning: the next cleanup tries again.
///
/// The holds come before the clients are read. A devvm registers while it holds its build, so either its hold is met
/// here and the build is skipped, or its client file is read.
pub(super) fn remove(host: &dyn Host, progress: &dyn Progress, root: &Path, current: &Path) {
    let removed = unused(host, progress, root, current).and_then(|unused| {
        let needed = clients::needed(progress, root)?;
        for build in unused.iter().filter(|build| !needed.contains(&build.name)) {
            if let Err(e) = remove_build(root, build) {
                progress.warn(e.message());
            }
        }
        Ok(())
    });
    if let Err(e) = removed {
        progress.warn(&format!("old builds stay in {}: {}", root.display(), e.message()));
    }
}

fn unused(host: &dyn Host, progress: &dyn Progress, root: &Path, current: &Path) -> Result<Vec<Unused>> {
    let listing = |e| Error::io(ErrorKind::Io, format!("cannot list {}", root.display()), e);
    let mut unused = Vec::new();
    for entry in std::fs::read_dir(root).map_err(listing)? {
        let entry = entry.map_err(listing)?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // A link is not a build, whatever it leads to.
        if path == current || !is_build_name(&name) || !entry.file_type().map_err(listing)?.is_dir() {
            continue;
        }
        let hold = match host.hold_existing(&lock_file(&path)) {
            Ok(HoldOutcome::Taken(hold)) => Some(hold),
            Ok(HoldOutcome::Absent) => None,
            Ok(HoldOutcome::Busy) => {
                progress.debug(&format!("{} is in use and stays", path.display()));
                continue;
            }
            Err(e) => {
                progress.warn(&format!(
                    "{} stays: cannot tell whether it is in use: {e}",
                    path.display()
                ));
                continue;
            }
        };
        unused.push(Unused {
            path,
            name,
            _hold: hold,
        });
    }
    Ok(unused)
}

/// Moves `build` to an extraction's name, which nobody looks for and the next extraction sweeps, and deletes it there: a
/// delete that is cut short leaves no half of a build under the build's name.
fn remove_build(root: &Path, build: &Unused) -> Result<()> {
    let aside = quarantine_path(root, EXTRACTION)?;
    std::fs::rename(&build.path, &aside).map_err(|e| {
        Error::io(
            ErrorKind::Io,
            format!("cannot move {} aside to remove it", build.path.display()),
            e,
        )
    })?;
    remove_tree(&aside).map_err(|e| Error::io(ErrorKind::Io, format!("cannot remove {}", aside.display()), e))
}
