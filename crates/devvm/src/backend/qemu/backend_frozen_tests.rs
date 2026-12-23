//! The launch step against a downloaded build whose emulator is a copy of the test executable, started frozen and never
//! resumed. Windows and macOS, like every test that freezes a process.

use std::path::Path;
use std::sync::Arc;

use super::QemuBackend;
use crate::backend::fake::fake_spec;
use crate::backend::qemu::args::ArchFiles;
use crate::backend::qemu::qmp::QmpEndpoint;
use crate::backend::qemu::sidecar::QemuInstall;
use crate::backend::qemu::sidecar::sidecar_tests::Cached;
use crate::backend::qemu::storage::QemuStorage;
use crate::contain::{Lifetime, VmProcess};
use crate::host;
use crate::progress::NullProgress;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::helper;
use crate::test_support::qemu::{lazy_at, scratch_run};

/// The process a backend's launch step starts from `install`, and nothing of the backend but that.
fn launched_from(install: &QemuInstall, home: &Path) -> VmProcess {
    let host = host::current();
    let lazy = lazy_at(&install.bin);
    let run = scratch_run();
    let backend = QemuBackend::new(
        lazy.clone(),
        Arc::new(QemuStorage::new(lazy, host)),
        host,
        Ok(run.path().to_path_buf()),
        Arc::new(MemoryProgress::default()),
    );
    let reservation = QmpEndpoint::reserve(host, run.path(), &NullProgress).unwrap();
    let spec = fake_spec(
        home.join("instance").join("disk.qcow2"),
        home.join("serial.log"),
        Lifetime::DiesWithOwner,
    );
    std::fs::create_dir_all(&spec.dir).unwrap();
    std::fs::copy(helper::exe(), install.tool(&ArchFiles::of(spec.arch).system)).unwrap();
    let mut started = None;
    backend
        .start(&spec, install, &reservation.endpoint, reservation.hold, &mut started)
        .unwrap();
    started.expect("a started launch has its process")
}

/// The build a VM runs from is not removed under it, though the devvm that launched the VM has let go of the build; once
/// the VM is gone, the next cleanup takes it.
#[skuld::test]
fn a_build_stays_for_as_long_as_a_qemu_launched_from_it_runs(#[fixture(unicode_home)] home: &Path) {
    let cached = Cached::new(home);
    let install = cached.resolve("1.0");
    let old = install.bin.clone();
    let mut qemu = launched_from(&install, home);
    // The launch's devvm is gone, as far as the build can tell.
    drop(install);

    drop(cached.resolve("2.0"));
    assert!(
        old.join("qemu-img")
            .with_extension(std::env::consts::EXE_EXTENSION)
            .is_file()
    );

    qemu.kill().unwrap();
    drop(cached.resolve("3.0"));
    assert!(!old.exists(), "nobody uses the build any more");
}
