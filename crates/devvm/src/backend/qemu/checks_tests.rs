use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256 as Sha2};

use super::qemu_check;
use crate::Sha256;
use crate::backend::Detail;
use crate::backend::qemu::args::ArchFiles;
use crate::backend::qemu::sidecar::sidecar_tests::{make_firmware, make_tools};
use crate::backend::qemu::sidecar::{Download, LazyInstall, ManifestEntry, Source, manifest_entry};
use crate::config::Config;
use crate::config::ConfigFile;
use crate::host::Host;
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::RecordingHost;
use crate::test_support::qemu::write_config;
use crate::test_support::transport::RefusingTransport;
use crate::{Arch, Dirs};

const VERSION: &str = "11.1.2";

fn pinned() -> ManifestEntry {
    ManifestEntry {
        qemu_version: VERSION.to_owned(),
        url: "https://example.test/qemu.zip".to_owned(),
        sha256: Sha256::from_bytes(Sha2::digest(b"the pinned zip").into()),
        min_macos: None,
    }
}

/// A `LazyInstall` over `dirs` and `entry`, and the transport it would download through.
fn install_over(dirs: &Dirs, entry: crate::Result<ManifestEntry>) -> (LazyInstall, Arc<RefusingTransport>) {
    install_on(crate::host::current(), dirs, entry)
}

/// `install_over` for a build that needs macOS 26, on a Mac that runs macOS `major.minor`.
fn install_on_macos(dirs: &Dirs, major: u32, minor: u32) -> (LazyInstall, Arc<RefusingTransport>) {
    let entry = ManifestEntry {
        min_macos: Some(26),
        ..pinned()
    };
    install_on(
        Box::leak(Box::new(RecordingHost::on_macos(major, minor))),
        dirs,
        Ok(entry),
    )
}

fn install_on(
    host: &'static dyn Host,
    dirs: &Dirs,
    entry: crate::Result<ManifestEntry>,
) -> (LazyInstall, Arc<RefusingTransport>) {
    let transport = Arc::new(RefusingTransport::default());
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), progress.clone()));
    let verify = Arc::new(|_: &_, _: &str| panic!("the check never runs a QEMU tool"));
    let source = Source::new(
        host,
        dirs.clone(),
        Arc::new(ConfigFile::new(dirs)),
        fetcher,
        progress,
        Download {
            entry,
            verify,
            client: Ok(std::env::current_exe().unwrap()),
        },
    );
    (LazyInstall::from_source(source), transport)
}

fn configure(dirs: &Dirs, qemu_path: &Path) {
    write_config(
        dirs,
        &Config {
            qemu_path: Some(qemu_path.to_path_buf()),
            ..Config::default()
        },
    );
}

#[skuld::test]
fn a_manifest_build_for_the_triple_passes_the_qemu_check_without_downloading(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let (install, transport) = install_over(&dirs, Ok(pinned()));

    let check = qemu_check(&install, Detail::Full);

    assert_eq!(check.name, "qemu");
    let detail = check
        .outcome
        .expect("a fresh install passes before anything is downloaded");
    assert!(detail.contains(VERSION), "{detail}");
    assert!(detail.contains(&pinned().sha256.to_string()), "{detail}");
    assert!(detail.contains("downloaded on first use"), "{detail}");
    assert!(transport.asked().is_empty(), "{:?}", transport.asked());
}

#[skuld::test]
fn a_mac_older_than_the_build_needs_fails_the_qemu_check_unless_it_has_a_qemu_of_its_own(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    let outcomes = |major, minor| {
        let (install, transport) = install_on_macos(&dirs, major, minor);
        let outcomes = [Detail::Brief, Detail::Full].map(|detail| qemu_check(&install, detail).outcome);
        assert!(transport.asked().is_empty(), "{:?}", transport.asked());
        outcomes
    };

    let refusal = "devvm's QEMU needs macOS 26 or later; this Mac runs macOS 15.6";
    assert_eq!(outcomes(15, 6), [Err(refusal.to_owned()), Err(refusal.to_owned())]);
    for (major, minor) in [(26, 0), (27, 3)] {
        for outcome in outcomes(major, minor) {
            let line = outcome.expect("the build runs on this macOS");
            assert!(line.contains(VERSION), "{line}");
        }
    }

    let bin = home.join("qemu").join("bin");
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    configure(&dirs, &bin);
    for outcome in outcomes(15, 6) {
        let line = outcome.expect("devvm's own build is not used");
        assert!(line.contains(&bin.display().to_string()), "{line}");
    }
}

#[skuld::test]
fn a_configured_qemu_path_that_is_accepted_passes_and_names_its_hash(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let bin = home.join("my qemu").join("bin");
    // Only what a launch accepts a configured path for: the tools `configured` requires, on every host.
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    let system = bin.join(format!(
        "{}{}",
        ArchFiles::of(Arch::host()).system,
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::write(&system, b"the configured qemu").unwrap();
    configure(&dirs, &bin);
    let (install, transport) = install_over(&dirs, Ok(pinned()));

    let detail = qemu_check(&install, Detail::Full)
        .outcome
        .expect("the configured path is accepted");

    assert!(detail.contains(&bin.display().to_string()), "{detail}");
    assert!(
        detail.contains(&Sha256::from_bytes(Sha2::digest(b"the configured qemu").into()).to_string()),
        "{detail}"
    );
    assert!(
        !detail.contains(VERSION),
        "a configured QEMU has no pinned version: {detail}"
    );
    assert!(transport.asked().is_empty());
}

/// An unreadable system emulator costs only the hash, not the pass.
pub(super) fn brief_and_full_agree_on_an_emulator_that_cannot_be_read(
    home: &Path,
    make_unreadable: impl FnOnce(&Path),
) {
    let dirs = Dirs::under(home);
    let bin = home.join("qemu").join("bin");
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    let system = bin.join(format!(
        "{}{}",
        ArchFiles::of(Arch::host()).system,
        std::env::consts::EXE_SUFFIX
    ));
    make_unreadable(&system);
    configure(&dirs, &bin);
    let (install, _) = install_over(&dirs, Ok(pinned()));

    let brief = qemu_check(&install, Detail::Brief);
    let full = qemu_check(&install, Detail::Full);

    assert!(brief.outcome.is_ok(), "{brief:?}");
    let full = full.outcome.expect("the hash is information, not a verdict");
    assert!(full.contains("unavailable"), "{full}");
    assert!(
        full.contains(&system.display().to_string()),
        "the hash failure names the file: {full}"
    );
}

#[skuld::test]
fn a_brief_qemu_check_passes_without_a_hash(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let bin = home.join("qemu").join("bin");
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    let system = bin.join(format!(
        "{}{}",
        ArchFiles::of(Arch::host()).system,
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::write(&system, b"the configured qemu").unwrap();
    configure(&dirs, &bin);
    let (install, _) = install_over(&dirs, Ok(pinned()));

    let detail = qemu_check(&install, Detail::Brief)
        .outcome
        .expect("the configured path is accepted");

    assert!(detail.contains(&bin.display().to_string()), "{detail}");
    assert!(!detail.contains("sha256"), "{detail}");
}

#[skuld::test]
fn a_configured_path_that_is_not_accepted_fails_naming_the_path(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let empty = home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    configure(&dirs, &empty);
    let (install, _) = install_over(&dirs, Ok(pinned()));

    let why = qemu_check(&install, Detail::Full)
        .outcome
        .expect_err("the directory holds no QEMU");

    assert!(why.contains(&empty.display().to_string()), "{why}");
    assert!(why.contains("qemu-img"), "{why}");
}

#[skuld::test]
fn a_configured_path_removed_after_a_passing_check_fails_the_next_check_of_the_same_install(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    let bin = home.join("qemu").join("bin");
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    configure(&dirs, &bin);
    let (install, _) = install_over(&dirs, Ok(pinned()));
    qemu_check(&install, Detail::Brief)
        .outcome
        .expect("the configured path is accepted");

    std::fs::remove_dir_all(&bin).unwrap();

    let why = qemu_check(&install, Detail::Brief)
        .outcome
        .expect_err("the directory is gone");
    assert!(why.contains(&bin.display().to_string()), "{why}");
}

#[skuld::test]
fn no_build_for_the_triple_and_no_path_fails_the_qemu_check_naming_the_triple(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let (install, transport) = install_over(&dirs, manifest_entry("riscv64-unknown-plan9"));

    let why = qemu_check(&install, Detail::Full)
        .outcome
        .expect_err("no build for this triple");

    assert!(why.contains("riscv64-unknown-plan9"), "{why}");
    assert!(transport.asked().is_empty());
}

#[skuld::test]
fn a_configuration_that_cannot_be_read_fails_the_qemu_check_naming_the_file(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    std::fs::create_dir_all(&dirs.config).unwrap();
    let file = dirs.config.join("config.yaml");
    std::fs::write(&file, "qemu: [not, a, mapping]").unwrap();
    let (install, _) = install_over(&dirs, Ok(pinned()));

    let why = qemu_check(&install, Detail::Full)
        .outcome
        .expect_err("the configuration is unreadable");

    assert!(why.contains(&file.display().to_string()), "{why}");
}
