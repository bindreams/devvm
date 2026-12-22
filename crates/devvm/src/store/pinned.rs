//! Programs devvm runs from a release zip it pins by sha256: found in the cache, or downloaded, extracted and
//! published once.
//!
//! On disk, under the program's cache directory:
//!
//! - `<version>-<12 hex of the zip sha256>/`: a published install. It is published whole, by one rename of a finished
//!   extraction directory, and holds a list of its files; one that has lost a file since is repaired in place ([`files`]);
//! - `.extract-<random>/`: an extraction in progress; only a killed extraction leaves one behind;
//! - `.extract.lock`: one OS lock around extraction and publication.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::host::Host;
use crate::progress::{Progress, Total};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::lock::{FileLock, Mode};
use crate::{Error, ErrorKind, Result, Sha256};

mod files;

#[cfg(test)]
#[path = "pinned_tests.rs"]
mod pinned_tests;

/// One release zip: what a manifest pins for one target.
pub(crate) struct PinnedZip<'a> {
    /// The program, as messages name it (`QEMU`).
    pub program: &'a str,
    pub version: &'a str,
    pub url: &'a str,
    pub sha256: Sha256,
}

impl PinnedZip<'_> {
    /// `<root>/<version>-<12 hex of the zip sha256>`.
    fn published(&self, root: &Path) -> PathBuf {
        root.join(format!("{}-{}", self.version, &self.sha256.to_string()[..12]))
    }

    fn artifact(&self) -> Artifact {
        Artifact {
            url: self.url.to_owned(),
            hash: self.sha256.into(),
        }
    }
}

#[derive(Deserialize)]
struct Manifest<T> {
    #[serde(default = "BTreeMap::new")]
    targets: BTreeMap<String, T>,
}

/// The table for `triple` in the manifest `text`, which devvm embeds as `file`; `None` when it has none. Empty text
/// is a manifest with no tables.
pub(crate) fn manifest_table<T: DeserializeOwned>(text: &str, file: &str, triple: &str) -> Result<Option<T>> {
    let mut manifest: Manifest<T> = toml::from_str(text)
        .map_err(|e| Error::new(ErrorKind::Internal, format!("the embedded {file} is invalid: {e}")))?;
    Ok(manifest.targets.remove(triple))
}

/// The install of `zip` under `root`: its published directory, downloaded through `fetcher` and extracted first when
/// it is not there or lacks a file. `check` is handed the finished extraction before anything of it is published; what
/// it refuses is never published.
pub(crate) fn install(
    host: &dyn Host,
    fetcher: &Fetcher,
    progress: &dyn Progress,
    root: &Path,
    zip: &PinnedZip,
    check: &dyn Fn(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let published = zip.published(root);
    if files::is_complete(&published)? {
        return Ok(published);
    }
    let file = fetcher.fetch(&zip.artifact())?;

    std::fs::create_dir_all(root)
        .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", root.display()), e))?;
    let mut lock = FileLock::open(&root.join(".extract.lock"))?;
    lock.lock(
        Mode::Exclusive,
        &format!("another devvm process to extract {}", zip.program),
        &mut |m| progress.message(m),
    )?;
    // No extraction runs without the lock, so every `.extract-*` directory is a killed extraction's leftover.
    remove_stale_extractions(root)?;
    if files::is_complete(&published)? {
        return Ok(published);
    }

    let task = progress.task(format!("extracting {} {}", zip.program, zip.version), Total::Unknown);
    let staging = tempfile::Builder::new()
        .prefix(".extract-")
        .tempdir_in(root)
        .map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("cannot create a directory in {}", root.display()),
                e,
            )
        })?;
    let files = extract(host, &file, staging.path())?;
    check(staging.path())?;
    files::write_list(staging.path(), &files)?;
    if published.is_dir() {
        files::repair(host, staging.path(), &published, &files)?;
    } else {
        std::fs::rename(staging.path(), &published).map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("cannot publish {} as {}", zip.program, published.display()),
                e,
            )
        })?;
    }
    task.finish();
    Ok(published)
}

fn remove_stale_extractions(root: &Path) -> Result<()> {
    let read =
        std::fs::read_dir(root).map_err(|e| Error::io(ErrorKind::Io, format!("cannot list {}", root.display()), e))?;
    for entry in read {
        let entry = entry.map_err(|e| Error::io(ErrorKind::Io, format!("cannot list {}", root.display()), e))?;
        if entry.file_name().to_string_lossy().starts_with(".extract-") {
            std::fs::remove_dir_all(entry.path()).map_err(|e| {
                Error::io(
                    ErrorKind::Io,
                    format!("cannot remove the abandoned extraction {}", entry.path().display()),
                    e,
                )
            })?;
        }
    }
    Ok(())
}

/// Unpacks `zip` into `dest`, each file with the permission bits its entry records (`0644` when it records none) less the
/// umask, and returns their paths in `dest`. An entry that would land outside `dest`, a symbolic link, and two entries of one name are refused; an entry
/// landing on a file already extracted (a name differing only in case, on a case-insensitive volume) fails.
fn extract(host: &dyn Host, zip: &Path, dest: &Path) -> Result<Vec<PathBuf>> {
    let store = |what: String, source: &dyn std::fmt::Display| {
        Error::new(
            ErrorKind::Store,
            format!("cannot extract {}: {what}: {source}", zip.display()),
        )
    };
    let file =
        std::fs::File::open(zip).map_err(|e| Error::io(ErrorKind::Io, format!("cannot open {}", zip.display()), e))?;
    let mut archive =
        zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| store("not a zip archive".to_owned(), &e))?;
    // The archive lists one entry per name, so a second of a name would otherwise be dropped unseen.
    if archive.has_duplicate_names() {
        return Err(Error::new(
            ErrorKind::Store,
            format!("{} holds two entries of one name", zip.display()),
        ));
    }
    let mut files = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| store(format!("entry {index}"), &e))?;
        let name = String::from_utf8_lossy(entry.name_raw()).into_owned();
        let Some(relative) = entry.enclosed_name() else {
            return Err(Error::new(
                ErrorKind::Store,
                format!(
                    "{} holds the entry {name:?}, which is outside the extraction directory",
                    zip.display()
                ),
            ));
        };
        if entry.is_symlink() {
            return Err(Error::new(
                ErrorKind::Store,
                format!("{} holds the symbolic link {name:?}", zip.display()),
            ));
        }
        let target = dest.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", target.display()), e))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", parent.display()), e))?;
        }
        let mode = entry.unix_mode().map_or(0o644, |mode| mode & 0o777);
        let mut out = host
            .create_new_with_mode(&target, mode)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", target.display()), e))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("cannot extract {name:?} to {}", target.display()),
                e,
            )
        })?;
        files.push(relative);
    }
    Ok(files)
}
