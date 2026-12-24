//! Virtualization.framework: macOS guests, each in a `devvm-vz-helper` process driven over a control socket.

pub(crate) mod backend;
pub(crate) mod checks;
pub(crate) mod control;
mod ending;
pub(crate) mod install;
pub(crate) mod machine;
pub(crate) mod storage;

use std::path::Path;
use std::sync::Arc;

use self::backend::VzBackend;
use self::install::{LazyHelper, helper_entry};
use self::storage::VzStorage;
use crate::backend::Backend;
use crate::config::ConfigFile;
use crate::guest::macos::builder::MacosBuilder;
use crate::host::Host;
use crate::progress::Progress;
use crate::store::fetch::Fetcher;
use crate::{Dirs, GuestKind};

/// The VZ backend and the builder of the macOS guests it runs.
pub(crate) struct VzParts {
    /// The backend's entry in the engine's table.
    pub by_guest: Vec<(GuestKind, Arc<dyn Backend>)>,
    pub macos: Arc<MacosBuilder>,
}

/// The VZ backend's entries in the engine's table: macOS guests, on one `LazyHelper` and one `VzStorage`. Nothing is
/// resolved, downloaded or created here: only a launch resolves the helper.
pub(crate) fn vz_parts(
    dirs: &Dirs,
    config: Arc<ConfigFile>,
    fetcher: Arc<Fetcher>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
) -> VzParts {
    let helper = Arc::new(LazyHelper::new(
        dirs.clone(),
        config,
        fetcher.clone(),
        progress.clone(),
        host,
        helper_entry(crate::TARGET),
    ));
    let storage = Arc::new(VzStorage::new(host));
    let backend = Arc::new(VzBackend::new(
        helper,
        storage,
        host,
        dirs.run().map(Path::to_path_buf),
        progress,
    ));
    VzParts {
        by_guest: vec![(GuestKind::Macos, backend.clone())],
        macos: Arc::new(MacosBuilder::new(fetcher, backend, host)),
    }
}
