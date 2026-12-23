//! Programs devvm runs from a release zip it pins by sha256: found in the cache, or downloaded, extracted and
//! published once.
//!
//! On disk, under the program's cache directory:
//!
//! - `<version>-<12 hex of the zip sha256>/`: a published install. It is published whole, by one rename of a finished
//!   extraction directory, and holds a list of its files; one that has lost a file since is repaired in place ([`files`]),
//!   or, when that fails, used as it is if it holds what a launch needs ([`Cache::install`]);
//! - `.extract-<random>/`: an extraction in progress, or a build on its way out; what a killed devvm leaves is swept by
//!   the next extraction;
//! - `.extract.lock`: one OS lock around extraction, publication, repair and cleanup.
//!
//! A cache whose superseded builds are removed ([`Superseded::Removed`]) has two things more:
//!
//! - `<build>.lock`: held shared by everyone who uses the build, a VM process included, and exclusively by a cleanup
//!   that removes it. It stays when the build goes: with it deleted, two processes could hold two files of one name;
//! - `.clients/`: which program needs which build ([`clients`]).
//!
//! # Lock order
//!
//! `.extract.lock`, a build's lock, `.clients/.lock`:
//!
//! - whoever finds a build under its shared hold may wait for `.clients/.lock`, whose holder waits for nothing;
//! - whoever waits for `.extract.lock` holds neither of the others;
//! - a cleanup has `.extract.lock` throughout and only tries for a build's lock;
//! - so a build's lock that is busy to a user who has `.extract.lock` is open in a program that is not devvm. The user
//!   waits for that program, which knows nothing of these locks.
//!
//! So nobody waits in a cycle. And no build is removed in use: a user takes its hold and only then looks whether the
//! build is whole, so either the cleanup finds the hold busy and leaves the build, or the user finds the cleanup's hold
//! busy, or the build gone, and waits for `.extract.lock` before it looks again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::host::{HeldFile, HoldOutcome, Host, remove_tree, sweep};
use crate::progress::{Progress, Total};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::lock::{FileLock, Mode};
use crate::{Error, ErrorKind, Result, Sha256, random};

mod clients;
mod files;
mod superseded;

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

/// How much of the zip's hash is in a build's name.
const BUILD_HASH_BYTES: usize = 6;

/// Whether `name` is one that [`PinnedZip::published`] gives a build, of whatever version.
fn is_build_name(name: &str) -> bool {
    name.rsplit_once('-')
        .is_some_and(|(version, hash)| !version.is_empty() && random::is_hex(hash, BUILD_HASH_BYTES))
}

/// `<build>.lock`: whoever uses the build at `published` holds it shared, and a cleanup that removes the build holds it
/// exclusively.
fn lock_file(published: &Path) -> PathBuf {
    let mut name = published.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// What the name of an extraction directory begins with, before a `-` and random characters. A build is moved to such a
/// name before it is deleted.
const EXTRACTION: &str = ".extract";
const EXTRACTION_PREFIX: &str = ".extract-";

/// Between two tries for a build's lock that another program has open: nothing tells when it is closed.
const HOLD_PAUSE: Duration = Duration::from_millis(200);

impl PinnedZip<'_> {
    /// `<root>/<version>-<12 hex of the zip sha256>`.
    fn published(&self, root: &Path) -> PathBuf {
        let hash = &self.sha256.to_string()[..2 * BUILD_HASH_BYTES];
        root.join(format!("{}-{hash}", self.version))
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

/// What becomes of the builds that a newly published one supersedes.
pub(crate) enum Superseded<'a> {
    /// They stay, and nothing says which build is in use.
    Kept,
    /// Those that no program needs are removed ([`superseded`]). An install is then held in use, and kept for `client`:
    /// the program this process runs, or why that is not known.
    Removed { client: &'a Result<PathBuf> },
}

/// An install that is ready to be used.
#[derive(Debug)]
pub(crate) struct Install {
    /// The published directory.
    pub root: PathBuf,
    /// Keeps the install from being removed for as long as it, or a process it was given to, lasts. `None` where nothing
    /// removes installs ([`Superseded::Kept`]).
    pub hold: Option<Arc<dyn HeldFile>>,
}

/// The cache directory of one program, and what an install needs to put a build there.
pub(crate) struct Cache<'a> {
    pub host: &'a dyn Host,
    pub fetcher: &'a Fetcher,
    pub progress: &'a dyn Progress,
    pub root: &'a Path,
    pub superseded: Superseded<'a>,
}

impl Cache<'_> {
    /// The install of `zip`: its published directory, downloaded and extracted first when it is not there or lacks a
    /// file. `check` is handed the finished extraction before anything of it is published. What it refuses is
    /// never published.
    ///
    /// An install that is there, whole and not being looked at by a cleanup is returned without waiting for anybody
    /// who extracts.
    ///
    /// An install that is there and cannot be made whole, for whatever reason, is asked about with `usable`, which is
    /// also given the files that are known to be missing: it is returned with a warning when it holds what a launch
    /// needs, and is otherwise an error naming what it lacks. The next call tries to make it whole again.
    pub(crate) fn install(
        &self,
        zip: &PinnedZip,
        check: &dyn Fn(&Path) -> Result<()>,
        usable: &dyn Fn(&Path, &[PathBuf]) -> Result<()>,
    ) -> Result<Install> {
        let published = zip.published(self.root);
        self.install_whole(zip, &published, check)
            .or_else(|reason| self.use_as_it_is(zip, &published, usable, reason))
    }

    /// The install at `published`, whole. Neither the extraction lock nor a hold outlasts a failure.
    fn install_whole(&self, zip: &PinnedZip, published: &Path, check: &dyn Fn(&Path) -> Result<()>) -> Result<Install> {
        if let Some(install) = self.find(published)? {
            return Ok(install);
        }
        // Without this look an install that a cleanup is looking at, and may keep, would be downloaded again.
        if let (install, true) = self.find_locked(published, &self.lock(zip)?)? {
            return Ok(install);
        }
        let file = self.fetcher.fetch(&zip.artifact())?;

        let lock = self.lock(zip)?;
        // No extraction runs without the lock, so every `.extract-*` directory is a leftover: of a killed extraction, or
        // of a build that could not be removed whole. Each is in nobody's way, so one that stays is only a warning.
        for warning in sweep(self.root, &|name| name.starts_with(EXTRACTION_PREFIX), &remove_tree)? {
            self.progress.warn(&warning);
        }
        let (install, whole) = self.find_locked(published, &lock)?;
        if whole {
            return Ok(install);
        }

        let task = self
            .progress
            .task(format!("extracting {} {}", zip.program, zip.version), Total::Unknown);
        let staging = tempfile::Builder::new()
            .prefix(EXTRACTION_PREFIX)
            .tempdir_in(self.root)
            .map_err(|e| {
                Error::io(
                    ErrorKind::Io,
                    format!("cannot create a directory in {}", self.root.display()),
                    e,
                )
            })?;
        let files = extract(self.host, &file, staging.path())?;
        self.publish(staging.path(), published, &files, check)?;
        task.finish();
        Ok(install)
    }

    /// Makes the extraction `staging`, which had `files`, the install at `published`, or gives the install that is there
    /// the files that it lacks. The caller holds the extraction lock.
    ///
    /// An extraction that `check` refuses changes nothing. One that has lost files to another program is not checked, as
    /// a tool that lost a library is not to be run; what it still has is good. An install made of it is there, and the
    /// error names what it lost.
    fn publish(
        &self,
        staging: &Path,
        published: &Path,
        files: &[PathBuf],
        check: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        let whole = files::all_there(staging, files);
        if whole.is_ok() {
            check(staging)?;
        }
        files::write_list(staging, files)?;
        if files::is_published(published)? {
            files::repair(self.host, staging, published, files)?;
            self.register(published);
            return Ok(());
        }
        std::fs::rename(staging, published)
            .map_err(|e| Error::io(ErrorKind::Io, "cannot rename the finished extraction", e))?;
        self.register(published);
        whole?;
        if let Superseded::Removed { .. } = self.superseded {
            superseded::remove(self.host, self.progress, self.root, published);
        }
        Ok(())
    }

    /// The install at `published`, which could not be made whole for `reason`, if there is one that `usable` accepts;
    /// otherwise `reason`. Without its hold an install could be removed in use, so it is then not used.
    fn use_as_it_is(
        &self,
        zip: &PinnedZip,
        published: &Path,
        usable: &dyn Fn(&Path, &[PathBuf]) -> Result<()>,
        reason: Error,
    ) -> Result<Install> {
        let failed = |reason: Error| {
            let kind = reason.kind();
            let what = format!(
                "cannot install {} {} as {}",
                zip.program,
                zip.version,
                published.display()
            );
            reason.with_context(kind, what)
        };
        // Under the lock nobody repairs the build while it is looked at.
        let found = self.lock(zip).and_then(|lock| {
            if !files::is_published(published)? {
                return Ok(None);
            }
            let install = self.hold_locked(published, &lock)?;
            // A list that is not there, or that cannot be read, does not say what is missing.
            let missing = files::missing_from(published).ok().flatten();
            // Another devvm may have made it whole meanwhile.
            let whole = missing.as_ref().is_some_and(Vec::is_empty);
            let missing = missing.unwrap_or_default();
            let lacks = (!whole).then(|| usable(published, &missing));
            Ok(Some((install, lacks, missing)))
        });
        let (install, lacks, missing) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return Err(failed(reason)),
            Err(e) => {
                self.progress.debug(&format!(
                    "{} cannot be used as it is: {}",
                    published.display(),
                    e.message()
                ));
                return Err(failed(reason));
            }
        };
        match lacks {
            None => {}
            Some(Err(lacks)) => {
                return Err(failed(reason).with_step_naming(&lacks, |lacks| {
                    format!("the build that is there cannot be used as it is ({lacks})")
                }));
            }
            Some(Ok(())) => {
                let without: Vec<String> = missing.iter().map(|file| file.display().to_string()).collect();
                let without = match without.is_empty() {
                    true => String::new(),
                    false => format!(", without {}", without.join(", ")),
                };
                self.progress.warn(&format!(
                    "{} cannot be made whole and is used as it is{without}: {}",
                    published.display(),
                    reason.message()
                ));
            }
        }
        self.register(published);
        Ok(install)
    }

    /// The lock around extraction, publication and cleanup.
    fn lock(&self, zip: &PinnedZip) -> Result<FileLock> {
        let mut lock = FileLock::open(&self.root.join(".extract.lock"))?;
        lock.lock(
            Mode::Exclusive,
            &format!("another devvm process to extract {}", zip.program),
            &mut |m| self.progress.message(m),
        )?;
        Ok(lock)
    }

    /// The install at `published`, if it is whole and no cleanup holds it. Never waits for an extraction.
    fn find(&self, published: &Path) -> Result<Option<Install>> {
        let hold = match self.superseded {
            Superseded::Kept => None,
            Superseded::Removed { .. } => match self.hold(published, false)? {
                HoldOutcome::Taken(hold) => Some(Arc::from(hold)),
                HoldOutcome::Busy | HoldOutcome::Absent => return Ok(None),
            },
        };
        if !files::is_complete(published)? {
            return Ok(None);
        }
        self.register(published);
        Ok(Some(Install {
            root: published.to_owned(),
            hold,
        }))
    }

    /// The install at `published`, held, and whether it is there and whole.
    fn find_locked(&self, published: &Path, lock: &FileLock) -> Result<(Install, bool)> {
        let install = self.hold_locked(published, lock)?;
        let whole = files::is_complete(published)?;
        if whole {
            self.register(published);
        }
        Ok((install, whole))
    }

    /// The install at `published`, held, whether or not it is there. Under the extraction lock no cleanup runs, so a busy
    /// hold is a program that is not devvm (a backup agent, an antivirus), and is waited for, with no time limit: without
    /// the hold a cleanup could remove the install in use.
    fn hold_locked(&self, published: &Path, _lock: &FileLock) -> Result<Install> {
        let hold = match self.superseded {
            Superseded::Kept => None,
            Superseded::Removed { .. } => {
                let mut told = false;
                let file = lock_file(published);
                loop {
                    match self.hold(published, true)? {
                        HoldOutcome::Taken(hold) => break Some(Arc::from(hold)),
                        HoldOutcome::Busy => {}
                        HoldOutcome::Absent => {
                            return Err(Error::new(ErrorKind::Io, format!("cannot make {}", file.display())));
                        }
                    }
                    if !told {
                        self.progress
                            .message(&format!("waiting for another program to close {}", file.display()));
                        told = true;
                    }
                    std::thread::sleep(HOLD_PAUSE);
                }
            }
        };
        let root = published.to_owned();
        Ok(Install { root, hold })
    }

    fn hold(&self, published: &Path, create: bool) -> Result<HoldOutcome<dyn HeldFile>> {
        let path = lock_file(published);
        self.host
            .hold_shared(&path, create)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot hold {}", path.display()), e))
    }

    /// Records that this program needs the build at `published`, which this process holds. A failure costs at most
    /// another extraction, after a cleanup that could not know of the need, so it is a warning.
    fn register(&self, published: &Path) {
        let Superseded::Removed { client } = &self.superseded else {
            return;
        };
        let name = published.file_name().expect("a build has a name").to_string_lossy();
        let registered = client
            .as_ref()
            .map_err(Error::clone)
            .and_then(|client| clients::register(self.host, self.progress, self.root, client, &name));
        if let Err(e) = registered {
            self.progress.warn(&format!(
                "cannot record that this program needs {}: {}",
                published.display(),
                e.message()
            ));
        }
    }
}

/// Unpacks `zip` into `dest`, each file with the permission bits its entry records (`0644` when it records none) less the
/// umask, and returns their paths in `dest`. An entry that would land outside `dest`, a symbolic link, and two entries of
/// one name are refused; an entry landing on a file already extracted (a name differing only in case, on a
/// case-insensitive volume) fails. An error names the entry and not `dest`, which is deleted before anybody reads it.
fn extract(host: &dyn Host, zip: &Path, dest: &Path) -> Result<Vec<PathBuf>> {
    let store = |what: String, source: &dyn std::fmt::Display| {
        Error::new(
            ErrorKind::Store,
            format!("cannot extract {}: {what}: {source}", zip.display()),
        )
    };
    let failed = |action: &str, name: &str, source: std::io::Error| {
        Error::io(
            ErrorKind::Io,
            format!("cannot {action} {name:?} of {}", zip.display()),
            source,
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
            std::fs::create_dir_all(&target).map_err(|e| failed("create", &name, e))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| failed("create the directory of", &name, e))?;
        }
        let mode = entry.unix_mode().map_or(0o644, |mode| mode & 0o777);
        let mut out = host
            .create_new_with_mode(&target, mode)
            .map_err(|e| failed("create", &name, e))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| failed("extract", &name, e))?;
        files.push(relative);
    }
    Ok(files)
}
