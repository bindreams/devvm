//! The QEMU backend: a pinned sidecar build, driven over QMP.

pub(crate) mod args;
pub(crate) mod backend;
mod checks;
pub(crate) mod machine;
pub(crate) mod ports;
pub(crate) mod qmp;
pub(crate) mod sidecar;
pub(crate) mod storage;
pub(crate) mod sweep;
pub(crate) mod uds;

use std::path::Path;
use std::sync::Arc;

use self::backend::QemuBackend;
use self::sidecar::LazyInstall;
use self::storage::QemuStorage;
use crate::backend::Backend;
use crate::config::ConfigFile;
use crate::guest::linux::{LinuxBuilder, QemuGuests};
use crate::guest::windows::builder::{Bounds, WindowsBuilder};
use crate::host::Host;
use crate::progress::Progress;
use crate::store::fetch::Fetcher;
use crate::{Dirs, GuestKind};

#[cfg(test)]
#[path = "qemu_tests.rs"]
mod qemu_tests;

/// The guests QEMU runs, on every host.
pub(crate) const GUESTS: [GuestKind; 2] = [GuestKind::Linux, GuestKind::Windows];

/// The table entries of QEMU: `backend` for each of [`GUESTS`].
pub(crate) fn by_guest(backend: Arc<dyn Backend>) -> Vec<(GuestKind, Arc<dyn Backend>)> {
    GUESTS.map(|kind| (kind, backend.clone())).to_vec()
}

/// The QEMU backend and the guests that go with it.
pub(crate) struct QemuParts {
    /// The backend's entries in the engine's table: one for each of [`GUESTS`].
    pub by_guest: Vec<(GuestKind, Arc<dyn Backend>)>,
    pub guests: QemuGuests,
}

/// The parts over devvm's own [`LazyInstall`]. Nothing is resolved, downloaded or created here: only a launch, a disk, a
/// layer commit or a base import resolve the install, so `ls`, `rm` and `stop` work offline. Only those uses and the QEMU
/// check read `config`. On a host with no manifest entry the parts still build, and the first use that needs QEMU
/// fails naming the triple.
pub(crate) fn qemu_parts(
    dirs: &Dirs,
    config: Arc<ConfigFile>,
    fetcher: Arc<Fetcher>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
) -> QemuParts {
    let install = LazyInstall::new(dirs.clone(), config, fetcher.clone(), progress.clone(), host);
    parts_over(install, dirs, fetcher, host, progress)
}

/// The QEMU backend and the Linux and Windows guests over `install` and one `QemuStorage`, which the guest's builder
/// reaches through `Storage::import_base`.
pub(crate) fn parts_over(
    install: LazyInstall,
    dirs: &Dirs,
    fetcher: Arc<Fetcher>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
) -> QemuParts {
    let install = Arc::new(install);
    let storage = Arc::new(QemuStorage::new(install.clone(), host));
    let linux = Arc::new(LinuxBuilder::new(fetcher.clone(), storage.clone()));
    let backend = Arc::new(QemuBackend::new(
        install,
        storage,
        host,
        dirs.run().map(Path::to_path_buf),
        progress,
    ));
    let windows = Arc::new(WindowsBuilder::new(fetcher, backend.clone(), host, Bounds::default()));
    QemuParts {
        by_guest: by_guest(backend.clone()),
        guests: QemuGuests::new(linux, windows),
    }
}
