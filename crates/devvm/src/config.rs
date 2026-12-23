//! User configuration: `<config>/config.yaml`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::lazy::Lazy;
use crate::{Dirs, Error, ErrorKind, Result};

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;

/// User settings. Every field is optional; a missing file is the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// Use this QEMU instead of devvm's own build.
    ///
    /// A `qemu.path` that points into devvm's own cache does not keep that build: another devvm that installs a new QEMU
    /// may remove it, also while a VM runs from it. Point it at a copy outside the cache, or remove the setting.
    ///
    /// With firmware whose UEFI shell does not show edk2's startup countdown, a disk with nothing to boot is noticed
    /// only when the boot wait's ten minutes have passed.
    pub qemu_path: Option<PathBuf>,
    /// Use this `devvm-vz-helper` executable instead of devvm's own build.
    pub vz_helper_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    qemu: Option<RawPath>,
    vz_helper: Option<RawPath>,
}

/// A section that names a program devvm runs instead of its own build.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPath {
    path: Option<PathBuf>,
}

impl Config {
    /// Reads `<config>/config.yaml`.
    pub fn load(dirs: &Dirs) -> Result<Config> {
        let path = dirs.config.join("config.yaml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Config::parse(&text, &path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(Error::io(ErrorKind::Io, format!("cannot read {}", path.display()), e)),
        }
    }

    /// Parses config text; `origin` names the file in errors. Unknown keys are errors.
    pub fn parse(text: &str, origin: &Path) -> Result<Config> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw: Option<Raw> = yaml_serde::from_str(text).map_err(|e| {
            Error::new(ErrorKind::Config, format!("invalid config {}: {e}", origin.display())).with_source(e)
        })?;
        let Some(raw) = raw else {
            return Ok(Config::default());
        };
        Ok(Config {
            qemu_path: raw.qemu.and_then(|qemu| qemu.path),
            vz_helper_path: raw.vz_helper.and_then(|helper| helper.path),
        })
    }
}

/// The `config.yaml` of one `Dirs`, read by the first use that succeeds. Every part of devvm that needs a setting reads
/// it through the one value its engine holds.
pub(crate) struct ConfigFile {
    dirs: Dirs,
    loaded: Lazy<Config>,
}

impl ConfigFile {
    pub(crate) fn new(dirs: &Dirs) -> ConfigFile {
        ConfigFile {
            dirs: dirs.clone(),
            loaded: Lazy::new(),
        }
    }

    /// The configuration; a failure is not kept, so the next call reads the file again.
    pub(crate) fn get(&self) -> Result<&Config> {
        self.loaded.get(|| Config::load(&self.dirs))
    }
}
