use std::path::Path;
use std::sync::Arc;

use super::qemu_parts;
use crate::Dirs;
use crate::backend::{Backends, Detail};
use crate::config::ConfigFile;
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::transport::RefusingTransport;

#[skuld::test]
fn the_qemu_backend_has_the_one_qemu_check_and_downloads_nothing_for_it(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let progress = Arc::new(MemoryProgress::default());
    let transport = Arc::new(RefusingTransport::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), progress.clone()));
    let parts = qemu_parts(&dirs, Arc::new(ConfigFile::new(&dirs)), fetcher, &TestHost, progress);

    let backends = Backends::new(parts.by_guest).unwrap();
    let checks: Vec<_> = backends
        .all()
        .flat_map(|backend| backend.checks(Detail::Full))
        .collect();

    assert_eq!(checks.len(), 1, "{checks:?}");
    assert_eq!(checks[0].name, "qemu");
    assert!(transport.asked().is_empty(), "{:?}", transport.asked());
}
