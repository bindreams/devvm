//! What makes a published install complete: a list of every file of its zip, kept in the install, and all of them there.
//! What can take a file away is somebody else (an antivirus, a disk cleaner, a person): an install is published whole.

use std::path::{Path, PathBuf};

use crate::host::{Host, is_absent, look_failed};
use crate::{Error, ErrorKind, Result};

/// The list, beside the zip's own files: a JSON array of their paths, relative to the install.
pub(super) const LIST: &str = ".files.json";

/// Writes the list of `files` into the finished extraction `dir`. A zip that brings a file of the list's name is refused.
pub(super) fn write_list(dir: &Path, files: &[PathBuf]) -> Result<()> {
    let path = dir.join(LIST);
    let failed = |e| Error::io(ErrorKind::Io, format!("cannot write {}", path.display()), e);
    let file = std::fs::File::create_new(&path).map_err(failed)?;
    serde_json::to_writer(&file, files).map_err(|e| failed(e.into()))
}

/// The list of the install `dir`; `None` when it has none that can be read as one.
fn read_list(dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let path = dir.join(LIST);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if is_absent(&e) => Ok(None),
        Err(e) => Err(Error::io(ErrorKind::Io, format!("cannot read {}", path.display()), e)),
    }
}

/// Whether the install `dir` has its list and every file on it. No directory there, or one without a list, is not
/// complete.
pub(super) fn is_complete(dir: &Path) -> Result<bool> {
    match read_list(dir)? {
        Some(files) => Ok(missing(dir, &files)?.is_empty()),
        None => Ok(false),
    }
}

/// Those of `files` that are not files in `dir`. A failed look is an error, never "missing".
fn missing<'a>(dir: &Path, files: &'a [PathBuf]) -> Result<Vec<&'a Path>> {
    let mut missing = Vec::new();
    for file in files {
        let path = dir.join(file);
        match std::fs::metadata(&path) {
            Ok(found) if found.is_file() => {}
            Ok(_) => missing.push(file.as_path()),
            Err(e) if is_absent(&e) => missing.push(file.as_path()),
            Err(e) => {
                let look = look_failed(&path, e);
                return Err(Error::new(ErrorKind::Io, look.to_string()).with_source(look));
            }
        }
    }
    Ok(missing)
}

/// Makes the install `published` complete from `staging`, a checked extraction of the same zip with its list, whose
/// files are `files`: the missing ones are moved in, and those that are there are not touched, so a program that runs
/// from the install keeps running. The list goes last: an install whose repair was cut short is not complete.
///
/// The caller holds the extraction lock.
pub(super) fn repair(host: &dyn Host, staging: &Path, published: &Path, files: &[PathBuf]) -> Result<()> {
    for file in missing(published, files)? {
        let target = published.join(file);
        let put_back = || {
            std::fs::create_dir_all(target.parent().expect("a file of an install is in it"))?;
            std::fs::rename(staging.join(file), &target)
        };
        put_back().map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("{} is missing and cannot be put back", target.display()),
                e,
            )
        })?;
    }
    if read_list(published)?.is_none() {
        let list = published.join(LIST);
        host.replace_file(&staging.join(LIST), &list)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot write {}", list.display()), e))?;
    }
    match missing(published, files)?.first() {
        None => Ok(()),
        Some(file) => Err(Error::new(
            ErrorKind::Store,
            format!(
                "{} was missing, and is gone again after it was put back: another program removes it",
                published.join(file).display()
            ),
        )),
    }
}
