//! The one line of `devvm doctor` that is about QEMU.

use super::args::ArchFiles;
use super::sidecar::{LazyInstall, ManifestEntry, QemuInstall, configured};
use crate::backend::Check;
use crate::store::fetch::hash_file;
use crate::{Arch, Result, Sha256};

#[cfg(test)]
#[path = "checks_tests.rs"]
mod checks_tests;

#[cfg(all(test, unix))]
#[path = "checks_unix_tests.rs"]
mod checks_unix_tests;

#[cfg(all(test, windows))]
#[path = "checks_windows_tests.rs"]
mod checks_windows_tests;

/// Where QEMU comes from.
enum QemuSource<'a> {
    Configured(QemuInstall),
    Pinned(&'a ManifestEntry),
}

/// Where a launch gets QEMU from, without downloading it, or why it can have none. A configured `qemu.path` is checked as
/// a launch checks it (`configured`), on every call.
fn qemu_source(install: &LazyInstall) -> Result<QemuSource<'_>> {
    match &install.config()?.qemu_path {
        Some(dir) => configured(dir, Arch::host()).map(QemuSource::Configured),
        None => install.entry().map(QemuSource::Pinned),
    }
}

/// Whether QEMU can be had: the error of the `qemu` line, whole.
pub(super) fn check_available(install: &LazyInstall) -> Result<()> {
    qemu_source(install).map(drop)
}

/// Whether QEMU can be had: the line that `doctor` prints. It passes when the manifest has a build that runs on this
/// host, which a launch downloads if it is not cached, or when the configured `qemu.path` is accepted by the check a
/// launch applies (`configured`). It hashes the configured QEMU, which reads the whole executable.
pub(super) fn qemu_check(install: &LazyInstall) -> Check {
    Check {
        name: "qemu".to_owned(),
        outcome: qemu_source(install)
            .map(|source| describe(&source))
            .map_err(|e| e.message().to_owned()),
    }
}

fn describe(source: &QemuSource<'_>) -> String {
    match source {
        QemuSource::Pinned(entry) => format!(
            "QEMU {}, zip sha256 {}, downloaded on first use if not cached",
            entry.qemu_version, entry.sha256
        ),
        QemuSource::Configured(qemu) => {
            let system = ArchFiles::of(Arch::host()).system;
            // Informational.
            let hash = match hash_file(&qemu.tool(&system)) {
                Ok(bytes) => Sha256::from_bytes(bytes).to_string(),
                Err(e) => format!("unavailable ({})", e.message()),
            };
            format!("QEMU in {}, {system} sha256 {hash}", qemu.bin.display())
        }
    }
}
