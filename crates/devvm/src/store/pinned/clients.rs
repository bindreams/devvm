//! The programs that use a cache of pinned builds, and the build each one needs: one file per program in `.clients/`,
//! named by a hash of the program's path. A cleanup keeps every build one of them names.
//!
//! `.clients/.lock` is held to read, write or remove any of the files. Nobody waits for another lock,
//! or looks at a program that may be on a slow drive, while holding it.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::host::{Host, is_absent, remove_if_present, remove_tree, sweep};
use crate::instance::record::{is_write_file_temporary, write_file};
use crate::progress::Progress;
use crate::store::lock::{FileLock, Mode};
use crate::{Error, ErrorKind, Result};

const DIR: &str = ".clients";
const SUFFIX: &str = ".json";

/// What one client file says.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
struct Client {
    /// The program's path. An `OsString`, whose serialized form keeps a path that is not Unicode.
    program: OsString,
    /// The name of the build's directory.
    build: String,
}

/// The name of the client file of `program`.
fn file_name(program: &Path) -> String {
    let digest = Sha256::digest(program.as_os_str().as_encoded_bytes());
    format!("{}{SUFFIX}", hex::encode(digest))
}

fn lock(dir: &Path, progress: &dyn Progress) -> Result<FileLock> {
    let mut lock = FileLock::open(&dir.join(".lock"))?;
    lock.lock(
        Mode::Exclusive,
        "another devvm process to finish with the list of programs that use devvm",
        &mut |m| progress.message(m),
    )?;
    Ok(lock)
}

/// Records that `program` needs `build`, a directory in `root`, instead of whatever it needed before. The caller holds
/// the build, so no cleanup removes it meanwhile.
pub(super) fn register(
    host: &dyn Host,
    progress: &dyn Progress,
    root: &Path,
    program: &Path,
    build: &str,
) -> Result<()> {
    let client = Client {
        program: program.into(),
        build: build.to_owned(),
    };
    let dir = root.join(DIR);
    let name = file_name(program);
    // Without the lock, the record found here could be one that a cleanup is about to remove.
    let _lock = lock(&dir, progress)?;
    // One that cannot be read is written again.
    let recorded = std::fs::read(dir.join(&name))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if recorded.as_ref() == Some(&client) {
        return Ok(());
    }
    let text = serde_json::to_string(&client).map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))?;
    write_file(host, &dir, &name, &text)
}

/// The names of the builds that the programs using `root` need. The file of a program that is not there any more is
/// removed. A file that cannot be read is an error: which build its program needs is not known.
///
/// A look at a program can take long (one on a network drive), so the lock is not held for it. Only a program that was
/// just found to be gone is looked at again under the lock, as it may have been installed and recorded since.
pub(super) fn needed(progress: &dyn Progress, root: &Path) -> Result<HashSet<String>> {
    let dir = root.join(DIR);
    let (gone, there): (Vec<_>, Vec<_>) = recorded(progress, &dir)?
        .into_iter()
        .partition(|(_, client)| is_gone(Path::new(&client.program)));
    let mut needed: HashSet<String> = there.into_iter().map(|(_, client)| client.build).collect();
    if gone.is_empty() {
        return Ok(needed);
    }
    let _lock = lock(&dir, progress)?;
    for (path, client) in gone {
        if !is_gone(Path::new(&client.program)) {
            needed.insert(read(&path)?.build);
        } else if let Err(e) = remove_if_present(&path) {
            progress.warn(&format!("cannot remove {}: {e}", path.display()));
        }
    }
    Ok(needed)
}

/// Every client file in `dir`, with what it says.
fn recorded(progress: &dyn Progress, dir: &Path) -> Result<Vec<(PathBuf, Client)>> {
    let _lock = lock(dir, progress)?;
    // A write under way holds the lock, so a temporary file is a killed writer's.
    for warning in sweep(dir, &is_write_file_temporary, &remove_tree)? {
        progress.warn(&warning);
    }
    let listing = |e| Error::io(ErrorKind::Io, format!("cannot list {}", dir.display()), e);
    let mut recorded = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(listing)? {
        let path = entry.map_err(listing)?.path();
        if path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(SUFFIX))
        {
            let client = read(&path)?;
            recorded.push((path, client));
        }
    }
    Ok(recorded)
}

fn read(path: &PathBuf) -> Result<Client> {
    let failed = |e| Error::io(ErrorKind::Io, format!("cannot read {}", path.display()), e);
    let bytes = std::fs::read(path).map_err(failed)?;
    serde_json::from_slice(&bytes).map_err(|e| failed(e.into()))
}

/// Whether `program` is known not to exist: a failed look says nothing, and the program keeps its build.
fn is_gone(program: &Path) -> bool {
    matches!(std::fs::metadata(program), Err(e) if is_absent(&e))
}
