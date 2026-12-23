//! What makes a published install whole: a list of every file of its zip, kept in the install, and all of them there.
//! What can take a file away is somebody else (an antivirus, a disk cleaner, a person): an install is published whole.
//!
//! Contents are not checked: a file that is there but damaged is not noticed.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::host::{Host, is_absent, look_failed};
use crate::progress::Progress;
use crate::{Error, ErrorKind, Result};

/// The list, beside the zip's own files: a JSON array of their paths, relative to the install.
pub(super) const LIST: &str = ".files.json";

/// What a look at an install finds. Its text says it as a sentence.
#[derive(Debug)]
pub(crate) enum BuildState {
    /// Every listed file is there.
    Whole,
    /// The listed files, one or more, that are not there or cannot be looked at.
    Lacks(Vec<LackedFile>),
    /// Which files it should have is not known: it has no list, or one that cannot be read, as the error says.
    Unlisted(Error),
}

/// A file that is wanted and not known to be there. Its text says which and why.
#[derive(Debug)]
pub(crate) struct LackedFile {
    pub(crate) file: PathBuf,
    pub(crate) lack: Lack,
}

#[derive(Debug)]
pub(crate) enum Lack {
    /// Nothing is there, or something that is no file.
    Missing,
    /// The look failed, which says nothing about the file.
    Unseen(std::io::Error),
}

impl BuildState {
    /// Whether all that it lacks are files that cannot be looked at, which [`repair`] leaves alone.
    pub(super) fn is_beyond_repair(&self) -> bool {
        matches!(self, BuildState::Lacks(files) if files.iter().all(|file| matches!(file.lack, Lack::Unseen(_))))
    }
}

impl fmt::Display for BuildState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildState::Whole => f.write_str("no file is missing"),
            BuildState::Lacks(files) => f.write_str(&sentence(files)),
            BuildState::Unlisted(cause) => {
                write!(f, "nothing tells which of its files are missing: {}", cause.message())
            }
        }
    }
}

impl fmt::Display for LackedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.lack {
            Lack::Missing => write!(f, "{} is missing", self.file.display()),
            Lack::Unseen(cause) => write!(f, "cannot look at {}: {cause}", self.file.display()),
        }
    }
}

fn sentence(files: &[LackedFile]) -> String {
    let files: Vec<String> = files.iter().map(LackedFile::to_string).collect();
    files.join(", ")
}

/// What keeps `path` from being known as a file that is there; `None` when it is one.
pub(crate) fn lack(path: &Path) -> Option<Lack> {
    match std::fs::metadata(path) {
        Ok(found) if found.is_file() => None,
        Ok(_) => Some(Lack::Missing),
        Err(e) if is_absent(&e) => Some(Lack::Missing),
        Err(e) => Some(Lack::Unseen(e)),
    }
}

/// Those of `files` that are not known to be in `dir`.
fn lacked(dir: &Path, files: Vec<PathBuf>) -> Vec<LackedFile> {
    let lacked = |file: PathBuf| lack(&dir.join(&file)).map(|lack| LackedFile { file, lack });
    files.into_iter().filter_map(lacked).collect()
}

/// The state of the install `dir`. No directory there is one without a list.
pub(super) fn state(dir: &Path) -> BuildState {
    match read_list(dir).map(|files| lacked(dir, files)) {
        Ok(files) if files.is_empty() => BuildState::Whole,
        Ok(files) => BuildState::Lacks(files),
        Err(cause) => BuildState::Unlisted(cause),
    }
}

/// Writes the list of `files` into the finished extraction `dir`. A zip that brings a file of the list's name is refused.
pub(super) fn write_list(dir: &Path, files: &[PathBuf]) -> Result<()> {
    let path = dir.join(LIST);
    let failed = |e| Error::io(ErrorKind::Io, format!("cannot write {LIST}"), e);
    let file = std::fs::File::create_new(&path).map_err(failed)?;
    serde_json::to_writer(&file, files).map_err(|e| failed(e.into()))
}

/// The list of the install `dir`, whose name an error leaves to the caller.
fn read_list(dir: &Path) -> Result<Vec<PathBuf>> {
    let bytes = std::fs::read(dir.join(LIST)).map_err(|e| match is_absent(&e) {
        true => Error::new(ErrorKind::Store, format!("{LIST} is missing")),
        false => Error::io(ErrorKind::Io, format!("cannot read {LIST}"), e),
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::new(ErrorKind::Store, format!("{LIST} is not a list of files: {e}")).with_source(e))
}

/// Whether an install is at `dir`, whole or not. A failed look is an error, never "no".
pub(super) fn is_published(dir: &Path) -> Result<bool> {
    match std::fs::metadata(dir) {
        Ok(found) => Ok(found.is_dir()),
        Err(e) if is_absent(&e) => Ok(false),
        Err(e) => {
            let look = look_failed(dir, e);
            Err(Error::new(ErrorKind::Io, look.to_string()).with_source(look))
        }
    }
}

/// Makes the install `published` whole from `staging`, a checked extraction of the same zip with
/// its list, whose files are `files`: the missing ones are moved in, and those that are there are not touched, so a
/// program that runs from the install keeps running. Nor is one that cannot be looked at, which may be there. The list
/// goes first, so an install whose repair fails says what it lacks. A warning says what the install lacked.
///
/// A file that fails does not keep the others from being tried; the error is the first one's and names the rest.
///
/// The caller holds the extraction lock and says in which install a file that an error names is.
pub(super) fn repair(
    host: &dyn Host,
    progress: &dyn Progress,
    staging: &Path,
    published: &Path,
    files: Vec<PathBuf>,
) -> Result<()> {
    let mut found = Vec::new();
    let mut failures = Vec::new();
    let unlisted = match read_list(published) {
        Ok(listed) if listed == files => None,
        Ok(_) => Some(format!("{LIST} is not the list of its files")),
        Err(cause) => Some(cause.message().to_owned()),
    };
    let lacked = lacked(published, files);
    if let Some(cause) = unlisted {
        found.push(cause);
        if let Err(e) = host.replace_file(&staging.join(LIST), &published.join(LIST)) {
            failures.push(Error::io(ErrorKind::Io, format!("cannot write {LIST}"), e));
        }
    }
    if !lacked.is_empty() {
        found.push(sentence(&lacked));
    }
    if !found.is_empty() {
        progress.warn(&format!("repairing {}: {}", published.display(), found.join(", ")));
    }
    for LackedFile { file, lack } in lacked {
        let put_back = match lack {
            Lack::Missing => put_back(staging, published, &file),
            Lack::Unseen(e) => Err(Error::io(
                ErrorKind::Io,
                format!("cannot look at {}", file.display()),
                e,
            )),
        };
        failures.extend(put_back.err());
    }
    let first = failures
        .into_iter()
        .reduce(|first, next| first.with_step_naming(&next, str::to_owned));
    if let Some(e) = first {
        return Err(e);
    }
    match self::state(published) {
        BuildState::Whole => Ok(()),
        state => Err(Error::new(
            ErrorKind::Store,
            format!("right after its repair, {state}: another program changes it"),
        )),
    }
}

fn put_back(staging: &Path, published: &Path, file: &Path) -> Result<()> {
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
}
