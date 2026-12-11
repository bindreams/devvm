//! Virtualization.framework: macOS guests, each in a `devvm-vz-helper` process driven over a control socket.

pub(crate) mod backend;
mod checks;
pub(crate) mod control;
pub(crate) mod install;
mod machine;
pub(crate) mod storage;

use std::path::Path;
use std::sync::Arc;

use self::backend::VzBackend;
use self::install::{LazyHelper, helper_entry};
use self::storage::VzStorage;
use crate::backend::Backend;
use crate::config::ConfigFile;
use crate::host::Host;
use crate::progress::Progress;
use crate::store::fetch::Fetcher;
use crate::{Dirs, GuestKind};

/// The VZ backend's entries in the engine's table: macOS guests, on one `LazyHelper` and one `VzStorage`. Nothing is
/// resolved, downloaded or created here: only a launch resolves the helper.
pub(crate) fn vz_parts(
    dirs: &Dirs,
    config: Arc<ConfigFile>,
    fetcher: Arc<Fetcher>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
) -> Vec<(GuestKind, Arc<dyn Backend>)> {
    let helper = Arc::new(LazyHelper::new(
        dirs.clone(),
        config,
        fetcher,
        progress.clone(),
        host,
        helper_entry(crate::TARGET),
    ));
    let storage = Arc::new(VzStorage::new(host, progress.clone()));
    let backend = VzBackend::new(helper, storage, host, dirs.run().map(Path::to_path_buf), progress);
    vec![(GuestKind::Macos, Arc::new(backend))]
}
