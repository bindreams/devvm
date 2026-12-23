//! `devvm-vz-helper`, which runs each macOS VM: the executable `vz_helper.path` names, or devvm's own build, pinned in
//! `vz-helper-manifest.toml` and installed under `Dirs::vz_helper()` ([`pinned`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::config::ConfigFile;
use crate::host::Host;
use crate::lazy::Lazy;
use crate::progress::Progress;
use crate::store::fetch::Fetcher;
use crate::store::pinned::{self, Cache, PinnedZip, Superseded};
use crate::{Dirs, Error, ErrorKind, Result, Sha256};

#[cfg(test)]
#[path = "install_tests.rs"]
mod install_tests;

/// The helper's executable name, in its release zip's `bin/`.
pub(crate) const HELPER: &str = "devvm-vz-helper";

/// Empty until the helper has a release (`build.rs`).
const MANIFEST: &str = include_str!(concat!(env!("OUT_DIR"), "/vz-helper-manifest.toml"));

/// One target's pinned build, as `vz-helper-manifest.toml` states it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct HelperEntry {
    pub version: String,
    pub url: String,
    pub sha256: Sha256,
}

impl HelperEntry {
    fn pinned(&self) -> PinnedZip<'_> {
        PinnedZip {
            program: HELPER,
            version: &self.version,
            url: &self.url,
            sha256: self.sha256,
        }
    }
}

/// The pinned build for `triple`, `None` when devvm publishes none.
pub(crate) fn helper_entry(triple: &str) -> Result<Option<HelperEntry>> {
    pinned::manifest_table(MANIFEST, "vz-helper-manifest.toml", triple)
}

/// Where the helper is and how it got there: a line of `devvm doctor`.
pub(crate) enum HelperSource<'a> {
    Configured(PathBuf),
    Pinned(&'a HelperEntry),
}

/// Resolves the helper on first use, so nothing downloads until a macOS VM runs.
pub(crate) struct LazyHelper {
    host: &'static dyn Host,
    dirs: Dirs,
    config: Arc<ConfigFile>,
    fetcher: Arc<Fetcher>,
    progress: Arc<dyn Progress>,
    entry: Result<Option<HelperEntry>>,
    resolved: Lazy<PathBuf>,
}

impl LazyHelper {
    /// The helper `config` names, or else `entry`, the pinned build for this target ([`helper_entry`]).
    pub(crate) fn new(
        dirs: Dirs,
        config: Arc<ConfigFile>,
        fetcher: Arc<Fetcher>,
        progress: Arc<dyn Progress>,
        host: &'static dyn Host,
        entry: Result<Option<HelperEntry>>,
    ) -> LazyHelper {
        LazyHelper {
            host,
            dirs,
            config,
            fetcher,
            progress,
            entry,
            resolved: Lazy::new(),
        }
    }

    /// The executable, resolved once: downloaded and extracted first if devvm's own build is not in the cache. A
    /// failure is not kept.
    pub(crate) fn get(&self) -> Result<PathBuf> {
        self.resolved.get(|| self.resolve()).cloned()
    }

    /// Where the helper comes from, without downloading it: a configured helper is checked as [`LazyHelper::get`]
    /// checks it, on every call.
    pub(crate) fn source(&self) -> Result<HelperSource<'_>> {
        match &self.config.get()?.vz_helper_path {
            Some(path) => configured(path).map(HelperSource::Configured),
            None => self.entry().map(HelperSource::Pinned),
        }
    }

    fn entry(&self) -> Result<&HelperEntry> {
        match &self.entry {
            Ok(Some(entry)) => Ok(entry),
            Ok(None) => Err(Error::new(
                ErrorKind::Unavailable,
                format!(
                    "devvm publishes no {HELPER} for {}; set vz_helper.path in the configuration to use your own",
                    crate::TARGET
                ),
            )),
            Err(e) => Err(e.clone()),
        }
    }

    fn resolve(&self) -> Result<PathBuf> {
        let entry = match self.source()? {
            HelperSource::Configured(path) => return Ok(path),
            HelperSource::Pinned(entry) => entry,
        };
        let executable = |root: &Path| root.join("bin").join(HELPER);
        let cache = Cache {
            host: self.host,
            fetcher: &self.fetcher,
            progress: &*self.progress,
            root: &self.dirs.vz_helper(),
            superseded: Superseded::Kept,
        };
        // Whether `root` holds a helper that runs; an error says that `holder` does not.
        let check = |root: &Path, holder: &str| {
            let refused = |why: &str| Err(Error::new(ErrorKind::Store, format!("{holder} {why}")));
            let metadata = match std::fs::metadata(executable(root)) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return refused(&format!("holds no bin/{HELPER}"));
                }
                Err(e) => {
                    return Err(Error::io(
                        ErrorKind::Store,
                        format!("bin/{HELPER} of {holder} cannot be read"),
                        e,
                    ));
                }
            };
            // Windows files have no permission bits.
            let runs = self.host.unix_mode(&metadata).is_none_or(|mode| mode & 0o100 != 0);
            match (metadata.is_file(), runs) {
                (true, true) => Ok(()),
                (false, _) => refused(&format!("holds no bin/{HELPER}")),
                (true, false) => refused(&format!("holds a bin/{HELPER} that is not executable")),
            }
        };
        let install = cache.install(
            &entry.pinned(),
            &|extracted| check(extracted, &entry.url),
            &|published, _| check(published, &published.display().to_string()),
        )?;
        Ok(executable(&install.root))
    }
}

/// The helper `vz_helper.path` names: an absolute path to a file, else `Unavailable` naming the setting, the path and
/// any read error but its absence.
fn configured(path: &Path) -> Result<PathBuf> {
    let refused = |why: &str| {
        Err(Error::new(
            ErrorKind::Unavailable,
            format!("the setting vz_helper.path is {}, which {why}", path.display()),
        ))
    };
    if !path.is_absolute() {
        return refused("is not an absolute path");
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(path.to_path_buf()),
        Ok(_) => refused("is not a file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => refused("is not a file"),
        Err(e) => Err(Error::io(
            ErrorKind::Unavailable,
            format!("the setting vz_helper.path is {}, which cannot be read", path.display()),
            e,
        )),
    }
}
