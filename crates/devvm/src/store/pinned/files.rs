//! What makes a published install complete: a list of every file of its zip, kept in the install, and all of them there.
//! What can take a file away is somebody else (an antivirus, a disk cleaner, a person): an install is published whole.
//!
//! Complete means that every listed file is there. Contents are not checked: a file that is there but damaged is not
//! noticed.

use std::path::{Path, PathBuf};

use crate::host::{Host, is_absent, look_failed};
use crate::{Error, ErrorKind, Result};

/// The list, beside the zip's own files: a JSON array of their paths, relative to the install.
pub(super) const LIST: &str = ".files.json";

/// Writes the list of `files` into the finished extraction `dir`. A zip that brings a file of the list's name is refused.
pub(super) fn write_list(dir: &Path, files: &[PathBuf]) -> Result<()> {
    let path = dir.join(LIST);
    let failed = |e| Error::io(ErrorKind::Io, format!("cannot write {LIST}"), e);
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
    Ok(missing_from(dir)?.is_some_and(|missing| missing.is_empty()))
}

/// The files on the list of the install `dir` that are not there; `None` when it has no list that can be read as one.
pub(super) fn missing_from(dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let Some(files) = read_list(dir)? else {
        return Ok(None);
    };
    let missing = missing(dir, &files)?;
    Ok(Some(missing.into_iter().map(Path::to_owned).collect()))
}

/// An error naming the first of `files` that is not in `dir`, an extraction that had them all.
pub(super) fn all_there(dir: &Path, files: &[PathBuf]) -> Result<()> {
    match missing(dir, files)?.first() {
        None => Ok(()),
        Some(file) => Err(Error::new(
            ErrorKind::Store,
            format!(
                "{} is gone from its extraction: another program removes it",
                file.display()
            ),
        )),
    }
}

/// Whether an install is at `dir`, complete or not. A failed look is an error, never "no".
pub(super) fn is_published(dir: &Path) -> Result<bool> {
    match std::fs::metadata(dir) {
        Ok(found) => Ok(found.is_dir()),
        Err(e) if is_absent(&e) => Ok(false),
        Err(e) => Err(failed_look(dir, e)),
    }
}

fn failed_look(path: &Path, e: std::io::Error) -> Error {
    let look = look_failed(path, e);
    Error::new(ErrorKind::Io, look.to_string()).with_source(look)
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
            Err(e) => return Err(failed_look(&path, e)),
        }
    }
    Ok(missing)
}

/// Makes the install `published` complete from `staging`, an extraction of the same zip with its list, whose
/// files are `files`: the missing ones are moved in, and those that are there are not touched, so a program that runs
/// from the install keeps running. The list goes first, so an install whose repair fails says what it lacks.
/// A file that cannot be moved in does not keep the others from it; the error is the first one's.
///
/// The caller holds the extraction lock and says in which install a file that an error names is.
pub(super) fn repair(host: &dyn Host, staging: &Path, published: &Path, files: &[PathBuf]) -> Result<()> {
    let put_back = |file: &Path| {
        let target = published.join(file);
        std::fs::create_dir_all(target.parent().expect("a file of an install is in it"))
            .and_then(|()| std::fs::rename(staging.join(file), &target))
            .map_err(|e| {
                Error::io(
                    ErrorKind::Io,
                    format!("{} is missing and cannot be put back", file.display()),
                    e,
                )
            })
    };
    let listed = read_list(published).and_then(|list| match list {
        Some(_) => Ok(()),
        None => host
            .replace_file(&staging.join(LIST), &published.join(LIST))
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot write {LIST}"), e)),
    });
    let mut failed = listed.err();
    for file in missing(published, files)? {
        if let Err(e) = put_back(file) {
            failed.get_or_insert(e);
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    match missing(published, files)?.first() {
        None => Ok(()),
        Some(file) => Err(Error::new(
            ErrorKind::Store,
            format!(
                "{} was missing, and is gone again after it was put back: another program removes it",
                file.display()
            ),
        )),
    }
}
