//! devvm's own QEMU build: found in the cache under `Dirs::qemu()`, or downloaded, extracted and published once
//! ([`pinned`]). A published install holds `bin/` and `share/`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use super::args::{ArchFiles, EVERY_GUESTS_ROMS};
use crate::config::{Config, ConfigFile};
use crate::host::{HeldFile, Host, SystemDirs, canonical_or_raw, require_macos};
use crate::lazy::Lazy;
use crate::progress::Progress;
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::pinned::{self, BuildState, Cache, Lack, LackedFile, PinnedZip, Superseded};
use crate::{Arch, Dirs, Error, ErrorKind, Result, Sha256};

#[cfg(test)]
#[path = "sidecar_tests.rs"]
pub(crate) mod sidecar_tests;

const MANIFEST: &str = include_str!("../../../qemu-manifest.toml");

/// Tools and firmware a downloaded build must hold to be published, besides [`EVERY_GUESTS_ROMS`]: those of every
/// architecture. A launch needs those of one ([`require_for_launch`]).
const ARCHIVE_TOOLS: &[&str] = &["qemu-img", "qemu-system-x86_64", "qemu-system-aarch64"];
const ARCHIVE_FIRMWARE: &[&str] = &[
    "edk2-x86_64-code.fd",
    "edk2-aarch64-code.fd",
    "edk2-i386-vars.fd",
    "edk2-arm-vars.fd",
];
/// The tools run with `--version` before an extraction is published.
const VERSIONED_TOOLS: &[&str] = &["qemu-img", "qemu-system-x86_64"];

// Manifest ============================================================================================================

/// One target's pinned build, as `qemu-manifest.toml` states it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ManifestEntry {
    pub qemu_version: String,
    pub url: String,
    pub sha256: Sha256,
    /// The major version of the oldest macOS the build runs on: in every macOS target's table and in no other
    /// ([`entry_in`]).
    pub min_macos: Option<u32>,
}

impl ManifestEntry {
    pub(crate) fn artifact(&self) -> Artifact {
        Artifact {
            url: self.url.clone(),
            hash: self.sha256.into(),
        }
    }

    fn pinned(&self) -> PinnedZip<'_> {
        PinnedZip {
            program: "QEMU",
            version: &self.qemu_version,
            url: &self.url,
            sha256: self.sha256,
        }
    }
}

/// The pinned build for `triple`; `Unavailable` naming the triple when devvm publishes none, `Internal` when its table is
/// invalid.
pub(crate) fn manifest_entry(triple: &str) -> Result<ManifestEntry> {
    entry_in(MANIFEST, triple)
}

/// [`manifest_entry`] in the manifest `text`.
fn entry_in(text: &str, triple: &str) -> Result<ManifestEntry> {
    const FILE: &str = "qemu-manifest.toml";
    let entry: ManifestEntry = pinned::manifest_table(text, FILE, triple)?.ok_or_else(|| {
        Error::new(
            ErrorKind::Unavailable,
            format!("devvm publishes no QEMU build for {triple}; set qemu.path in the configuration to use your own"),
        )
    })?;
    let wrong = match (triple.ends_with("-apple-darwin"), entry.min_macos) {
        (true, None) => "lacks min_macos",
        (false, Some(_)) => "has min_macos, which only a macOS target's table has",
        (true, Some(_)) | (false, None) => return Ok(entry),
    };
    Err(Error::new(
        ErrorKind::Internal,
        format!("the embedded {FILE} is invalid: the table of {triple} {wrong}"),
    ))
}

// Install =============================================================================================================

/// A QEMU installation: where its tools and firmware are.
#[derive(Clone, Debug)]
pub(crate) struct QemuInstall {
    pub bin: PathBuf,
    pub share: PathBuf,
    pub version: String,
    /// The sha256 of the downloaded archive; `None` for a configured QEMU.
    pub zip_sha256: Option<Sha256>,
    /// Keeps a downloaded build in the cache while this, or a QEMU a launch gave it to, lasts. `None` for a configured
    /// QEMU, which devvm does not track.
    pub hold: Option<Arc<dyn HeldFile>>,
}

impl QemuInstall {
    /// The executable `name` (`qemu-img`, `qemu-system-<arch>`).
    pub(crate) fn tool(&self, name: &str) -> PathBuf {
        self.bin.join(executable(name))
    }

    /// A command for the tool `name` that runs it as QEMU itself is run: nothing in its environment but
    /// [`QemuInstall::environment`], no input, and no console window.
    pub(crate) fn command(&self, name: &str, host: &dyn Host) -> Result<std::process::Command> {
        let mut command = std::process::Command::new(self.tool(name));
        command
            .env_clear()
            .envs(self.environment(host.system_dirs().as_ref())?)
            .stdin(std::process::Stdio::null());
        host.quiet(&mut command);
        Ok(command)
    }

    /// The whole environment QEMU is started with: `SystemRoot`, and `PATH` of System32 then `bin`. Pure: the
    /// Windows directories come from the host. With `None` (no Windows directories here) `PATH` is `bin` alone.
    pub(crate) fn environment(&self, system: Option<&SystemDirs>) -> Result<Vec<(OsString, OsString)>> {
        let join = |dirs: Vec<&Path>| {
            std::env::join_paths(dirs).map_err(|e| {
                Error::new(
                    ErrorKind::Io,
                    format!("cannot build PATH for QEMU from {}: {e}", self.bin.display()),
                )
            })
        };
        Ok(match system {
            Some(system) => vec![
                ("SystemRoot".into(), system.root.clone().into_os_string()),
                ("PATH".into(), join(vec![&system.system32, &self.bin])?),
            ],
            None => vec![("PATH".into(), join(vec![&self.bin])?)],
        })
    }
}

/// Runs the tool `name` of an install with `--version` and returns what it printed.
pub(crate) type Verify = Arc<dyn Fn(&QemuInstall, &str) -> Result<String> + Send + Sync>;

/// Runs the tool as QEMU runs it: its environment, and an empty working directory that nothing else can add a library to.
/// An error names the tool and not its directory: an extraction, which is deleted before anybody reads it.
fn run_version(host: &dyn Host, install: &QemuInstall, name: &str) -> Result<String> {
    let cwd = tempfile::tempdir().map_err(|e| {
        Error::io(
            ErrorKind::Io,
            format!("cannot create a working directory for {name} --version"),
            e,
        )
    })?;
    let output = install
        .command(name, host)?
        .arg("--version")
        .current_dir(cwd.path())
        .output()
        .map_err(|e| Error::io(ErrorKind::Store, format!("cannot run {name} --version"), e))?;
    if !output.status.success() {
        return Err(Error::new(
            ErrorKind::Store,
            format!(
                "{name} --version failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What it takes to download devvm's own build.
pub(crate) struct Download {
    /// The pinned build for this target, or why devvm publishes none.
    pub entry: Result<ManifestEntry>,
    pub verify: Verify,
    /// The program this process runs, for which the cache keeps the build, or why it is not known.
    pub client: Result<PathBuf>,
}

/// Where an install comes from: the configuration, or the manifest's pinned build. The configuration is read by the
/// first use that needs it.
pub(crate) struct Source {
    host: &'static dyn Host,
    dirs: Dirs,
    config: Arc<ConfigFile>,
    fetcher: Arc<Fetcher>,
    progress: Arc<dyn Progress>,
    download: Download,
}

impl Source {
    pub(crate) fn new(
        host: &'static dyn Host,
        dirs: Dirs,
        config: Arc<ConfigFile>,
        fetcher: Arc<Fetcher>,
        progress: Arc<dyn Progress>,
        download: Download,
    ) -> Source {
        Source {
            host,
            dirs,
            config,
            fetcher,
            progress,
            download,
        }
    }

    pub(crate) fn config(&self) -> Result<&Config> {
        self.config.get()
    }

    /// The pinned build for this host, or why it has none: devvm publishes none for this target, or this Mac's macOS is
    /// older than the build needs.
    fn entry(&self) -> Result<&ManifestEntry> {
        let entry = self.download.entry.as_ref().map_err(Error::clone)?;
        if let Some(min) = entry.min_macos {
            let need = format!("devvm's QEMU needs macOS {min} or later");
            require_macos(min, &need, "this Mac", &self.host.macos_version())?;
        }
        Ok(entry)
    }

    fn install_at(&self, root: &Path, entry: &ManifestEntry, hold: Option<Arc<dyn HeldFile>>) -> QemuInstall {
        QemuInstall {
            bin: root.join("bin"),
            share: root.join("share"),
            version: entry.qemu_version.clone(),
            zip_sha256: Some(entry.sha256),
            hold,
        }
    }

    /// The install, downloading and extracting it first if it is not in the cache.
    pub(crate) fn resolve(&self) -> Result<QemuInstall> {
        match &self.config()?.qemu_path {
            Some(dir) => configured(dir, Arch::host()),
            None => self.download(),
        }
    }

    fn download(&self) -> Result<QemuInstall> {
        let entry = self.entry()?;
        let cache = Cache {
            host: self.host,
            fetcher: &self.fetcher,
            progress: &*self.progress,
            root: &self.dirs.qemu(),
            superseded: Superseded::Removed {
                client: &self.download.client,
            },
        };
        let check = |extracted: &Path| {
            let tools: Vec<String> = ARCHIVE_TOOLS.iter().map(|tool| executable(tool)).collect();
            let share = extracted.join("share");
            let lacked = first_lacked(&extracted.join("bin"), &tools)
                .or_else(|| first_lacked(&share, ARCHIVE_FIRMWARE))
                .or_else(|| first_lacked(&share, EVERY_GUESTS_ROMS));
            if let Some(LackedFile { file, lack }) = lacked {
                let file = file.strip_prefix(extracted).map(Path::to_owned).unwrap_or(file);
                return Err(Error::new(
                    ErrorKind::Store,
                    format!("the extracted QEMU is incomplete: {}", LackedFile { file, lack }),
                ));
            }
            let install = self.install_at(extracted, entry, None);
            for tool in VERSIONED_TOOLS {
                let printed = (self.download.verify)(&install, tool)?;
                if !printed.contains(&entry.qemu_version) {
                    return Err(Error::new(
                        ErrorKind::Store,
                        format!(
                            "{tool} in {} should be QEMU {} but printed {:?}",
                            entry.url,
                            entry.qemu_version,
                            printed.trim()
                        ),
                    ));
                }
            }
            Ok(())
        };
        let usable = |published: &Path, state: &BuildState| {
            let share = require_for_launch(&published.join("bin"), &[published.join("share")], Arch::host())?;
            if let Some(rom) = first_lacked(&share, EVERY_GUESTS_ROMS) {
                return Err(incomplete(rom));
            }
            let lacked = match state {
                BuildState::Whole => return Ok(()),
                BuildState::Lacks(files) => files,
                // Whether a library is missing is not known, and the cache's warning says so.
                BuildState::Unlisted(_) => return Ok(()),
            };
            // Anything else in `bin` or `lib` is a library that the tools are linked with. The tools are not run to find
            // out: Windows shows a dialog for a lost DLL, and the tool then waits for somebody to close it.
            let others: Vec<PathBuf> = ARCHIVE_TOOLS
                .iter()
                .map(|tool| Path::new("bin").join(executable(tool)))
                .collect();
            let library = lacked.iter().find(|LackedFile { file, .. }| {
                (file.starts_with("bin") || file.starts_with("lib")) && !others.contains(file)
            });
            match library {
                Some(library) => Err(incomplete(library)),
                None => Ok(()),
            }
        };
        let found = cache.install(&entry.pinned(), &check, &usable)?;
        Ok(self.install_at(&found.root, entry, found.hold))
    }
}

/// A QEMU the user installed: `dir` holds the executables, the firmware is in `<dir>/share` or `<dir>/../share`. It must
/// hold what a guest of `arch` needs, the host's in every caller: the only architecture a launch uses today.
pub(super) fn configured(dir: &Path, arch: Arch) -> Result<QemuInstall> {
    if !dir.is_absolute() {
        return Err(Error::new(
            ErrorKind::Unavailable,
            format!(
                "the setting qemu.path is {}, which is not an absolute path: QEMU runs in an empty working directory, \
                 so a relative path would not find its firmware",
                dir.display()
            ),
        ));
    }
    let shares: Vec<PathBuf> = std::iter::once(dir)
        .chain(dir.parent())
        .map(|dir| dir.join("share"))
        .collect();
    let share = require_for_launch(dir, &shares, arch).map_err(|e| {
        e.with_context(
            ErrorKind::Unavailable,
            format!("the setting qemu.path is {}", dir.display()),
        )
    })?;
    Ok(QemuInstall {
        bin: dir.to_path_buf(),
        share,
        version: "configured".to_owned(),
        zip_sha256: None,
        hold: None,
    })
}

/// The one of `shares` with the firmware that a guest of `arch` needs, for a QEMU whose tools are in `bin`;
/// `Unavailable` naming what is missing when it cannot run such a guest. The one rule ([`ArchFiles`]) for what a
/// configured `qemu.path` is accepted for, by a launch and by `devvm doctor` alike.
fn require_for_launch(bin: &Path, shares: &[PathBuf], arch: Arch) -> Result<PathBuf> {
    let files = ArchFiles::of(arch);
    if let Some(tool) = first_lacked(bin, &[executable("qemu-img"), executable(&files.system)]) {
        return Err(incomplete(tool));
    }
    let firmware = [files.code.as_str(), files.vars];
    let mut unseen = None;
    for share in shares {
        match first_lacked(share, &firmware) {
            None => return Ok(share.clone()),
            Some(lacked) => match lacked.lack {
                Lack::Missing => {}
                Lack::Unseen(_) => unseen = unseen.or(Some(lacked)),
            },
        }
    }
    Err(unseen.map_or_else(
        || {
            let shares: Vec<String> = shares.iter().map(|share| share.display().to_string()).collect();
            let firmware = firmware.join(", ");
            incomplete(format!("its firmware ({firmware}) is not in {}", shares.join(" or ")))
        },
        incomplete,
    ))
}

fn incomplete(what: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Unavailable, format!("QEMU is incomplete: {what}"))
}

/// The file name of the tool `name` on this platform.
fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The first of `names` that is not known to be a file in `dir`, with its path there.
fn first_lacked(dir: &Path, names: &[impl AsRef<Path>]) -> Option<LackedFile> {
    names.iter().find_map(|name| {
        let file = dir.join(name);
        pinned::lack(&file).map(|lack| LackedFile { file, lack })
    })
}

/// The path the cache records for the program launched as `launched`, resolved so that every spelling gives one record.
/// A record under a spelling not used again would keep its build.
fn client_at(launched: std::io::Result<PathBuf>) -> Result<PathBuf> {
    launched
        .map(|path| canonical_or_raw(&path))
        .map_err(|e| Error::io(ErrorKind::Io, "cannot tell which program this process runs", e))
}

// Lazy install ========================================================================================================

/// Resolves the install on first use, so nothing downloads until a command needs a QEMU tool or the firmware.
pub(crate) struct LazyInstall {
    source: Source,
    resolved: Lazy<Arc<QemuInstall>>,
}

impl LazyInstall {
    pub(crate) fn new(
        dirs: Dirs,
        config: Arc<ConfigFile>,
        fetcher: Arc<Fetcher>,
        progress: Arc<dyn Progress>,
        host: &'static dyn Host,
    ) -> LazyInstall {
        LazyInstall::from_source(Source::new(
            host,
            dirs,
            config,
            fetcher,
            progress,
            Download {
                entry: manifest_entry(crate::TARGET),
                verify: Arc::new(move |install, name| run_version(host, install, name)),
                client: client_at(std::env::current_exe()),
            },
        ))
    }

    pub(crate) fn from_source(source: Source) -> LazyInstall {
        LazyInstall {
            source,
            resolved: Lazy::new(),
        }
    }

    /// The configuration the install is resolved from, loaded by the first call that succeeds.
    pub(crate) fn config(&self) -> Result<&Config> {
        self.source.config()
    }

    /// The pinned build for this host, or why it has none.
    pub(crate) fn entry(&self) -> Result<&ManifestEntry> {
        self.source.entry()
    }

    /// The install, resolved once. A failure is not cached.
    pub(crate) fn get(&self) -> Result<Arc<QemuInstall>> {
        self.resolved.get(|| Ok(Arc::new(self.source.resolve()?))).cloned()
    }
}
