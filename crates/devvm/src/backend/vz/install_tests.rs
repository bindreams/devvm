//! Where the helper comes from: `vz_helper.path`, or the pinned zip, served here from a table.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{HELPER, HelperEntry, LazyHelper};
use zip::write::SimpleFileOptions;

use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_of, zip_with};
use crate::config::{Config, ConfigFile};
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::qemu::write_config;
use crate::{Dirs, ErrorKind, host};

const VERSION: &str = "0.1.0";

/// A helper over `dirs` whose manifest pins `entry`, downloading what `transport` serves.
fn helper(dirs: &Dirs, entry: Option<HelperEntry>, transport: Arc<Counting>) -> LazyHelper {
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport, progress.clone()));
    LazyHelper::new(
        dirs.clone(),
        Arc::new(ConfigFile::new(dirs)),
        fetcher,
        progress,
        host::current(),
        Ok(entry),
    )
}

fn pinning(zip: &[u8]) -> HelperEntry {
    HelperEntry {
        version: VERSION.to_owned(),
        url: "https://example.test/vz-helper.zip".to_owned(),
        sha256: sha_of(zip),
    }
}

fn configure(dirs: &Dirs, path: &Path) {
    write_config(
        dirs,
        &Config {
            vz_helper_path: Some(path.to_path_buf()),
            ..Config::default()
        },
    );
}

/// A zip of the helper `bytes`, whose entry records `mode`.
fn helper_zip(bytes: &[u8], mode: u32) -> Vec<u8> {
    zip_with(&[(format!("bin/{HELPER}"), bytes.to_vec())], |_| {
        SimpleFileOptions::default().unix_permissions(mode)
    })
}

/// The entries of `dir` that are not hidden: what a failed install must not have published.
fn published(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect()
}

#[skuld::test]
fn the_pinned_zip_is_downloaded_once_and_its_helper_is_the_one_run(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let zip = helper_zip(b"the helper", 0o755);
    let transport = Counting::serving(zip.clone());
    let helper = helper(&dirs, Some(pinning(&zip)), transport.clone());

    let path = helper.get().unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"the helper");
    assert!(path.starts_with(dirs.vz_helper()), "{}", path.display());
    assert_eq!(helper.get().unwrap(), path);
    assert_eq!(transport.gets(), 1);
}

#[skuld::test]
fn a_helper_that_is_gone_from_its_install_is_put_back(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let zip = helper_zip(b"the helper", 0o755);
    let transport = Counting::serving(zip.clone());
    let path = helper(&dirs, Some(pinning(&zip)), transport.clone()).get().unwrap();
    std::fs::remove_file(&path).unwrap();

    assert_eq!(
        helper(&dirs, Some(pinning(&zip)), transport.clone()).get().unwrap(),
        path
    );

    assert_eq!(std::fs::read(&path).unwrap(), b"the helper");
    assert_eq!(transport.gets(), 1);
}

/// With no list in the install and the zip not to be had, nothing can be repaired: a helper that is there is run.
#[skuld::test]
fn a_helper_whose_install_cannot_be_repaired_is_run_if_it_is_there(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let zip = helper_zip(b"the helper", 0o755);
    let path = helper(&dirs, Some(pinning(&zip)), Counting::serving(zip.clone()))
        .get()
        .unwrap();
    let install = path.parent().unwrap().parent().unwrap();
    std::fs::remove_file(install.join(".files.json")).unwrap();
    std::fs::remove_dir_all(dirs.downloads()).unwrap();
    // What is served is not the zip that is pinned.
    let offline = || helper(&dirs, Some(pinning(&zip)), Counting::serving(Vec::new()));

    assert_eq!(offline().get().unwrap(), path);

    std::fs::remove_file(&path).unwrap();
    let error = offline().get().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum, "{error}");
    let named = format!("{} holds no bin/{HELPER}", install.display());
    assert!(error.message().contains(&named), "{error}");
}

/// Nothing tells whether a helper is in use, so none is removed, and a cache of helpers has none of the files that say it.
#[skuld::test]
fn a_new_helper_removes_no_older_one(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    for bytes in [b"the old helper", b"the new helper"] {
        let zip = helper_zip(bytes, 0o755);
        helper(&dirs, Some(pinning(&zip)), Counting::serving(zip.clone()))
            .get()
            .unwrap();
    }

    let published = published(&dirs.vz_helper());
    assert_eq!(published.len(), 2, "{published:?}");
    assert!(published.iter().all(|path| path.join("bin").join(HELPER).is_file()));
    assert!(!dirs.vz_helper().join(".clients").exists());
}

#[skuld::test]
fn a_zip_without_the_helper_is_refused_naming_it_and_nothing_is_published(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let zip = zip_of(&[("bin/something-else".to_owned(), b"x".to_vec())]);
    let helper = helper(&dirs, Some(pinning(&zip)), Counting::serving(zip.clone()));

    let error = helper.get().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(error.message().contains(HELPER), "{error}");
    let published = published(&dirs.vz_helper());
    assert!(published.is_empty(), "{published:?}");
}

#[skuld::test]
fn a_zip_whose_helper_cannot_be_run_is_refused_naming_it_and_nothing_is_published(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    let zip = helper_zip(b"the helper", 0o644);
    let helper = helper(&dirs, Some(pinning(&zip)), Counting::serving(zip.clone()));

    let result = helper.get();

    // Windows files have no permission bits: there, any file runs.
    if host::current().unix_mode(&std::fs::metadata(home).unwrap()).is_none() {
        result.unwrap();
        return;
    }
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(error.message().contains(HELPER), "{error}");
    assert!(error.message().contains("executable"), "{error}");
    let published = published(&dirs.vz_helper());
    assert!(published.is_empty(), "{published:?}");
}

#[skuld::test]
fn with_no_pinned_build_the_helper_is_unavailable_naming_the_setting_and_nothing_is_downloaded(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    let transport = Counting::serving(Vec::new());
    let helper = helper(&dirs, None, transport.clone());

    let error = helper.get().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("vz_helper.path"), "{error}");
    assert!(error.message().contains(crate::TARGET), "{error}");
    assert_eq!(transport.gets(), 0);
}

#[skuld::test]
fn a_configured_helper_is_run_as_it_is_and_nothing_is_downloaded(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let mine = home.join("my helper");
    std::fs::write(&mine, b"mine").unwrap();
    configure(&dirs, &mine);
    let zip = zip_of(&[(format!("bin/{HELPER}"), b"the pinned one".to_vec())]);
    let transport = Counting::serving(zip.clone());
    let helper = helper(&dirs, Some(pinning(&zip)), transport.clone());

    assert_eq!(helper.get().unwrap(), mine);
    assert_eq!(transport.gets(), 0);
}

#[skuld::test]
fn a_configured_helper_that_is_relative_or_not_a_file_is_unavailable_naming_the_setting_and_the_path(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    for path in [
        PathBuf::from("bin").join(HELPER),
        home.join("nothing here"),
        home.to_path_buf(),
    ] {
        configure(&dirs, &path);
        let helper = helper(&dirs, None, Counting::serving(Vec::new()));

        let error = helper.get().unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        assert!(error.message().contains("vz_helper.path"), "{error}");
        assert!(error.message().contains(&path.display().to_string()), "{error}");
    }
}

/// A path whose metadata cannot be read for another reason than its absence, on every platform: it holds a NUL.
fn unreadable_path(home: &Path) -> PathBuf {
    home.join("a\0b")
}

#[skuld::test]
fn a_configured_helper_whose_metadata_cannot_be_read_is_unavailable_naming_the_read_error(
    #[fixture(unicode_home)] home: &Path,
) {
    let dirs = Dirs::under(home);
    let path = unreadable_path(home);
    let read = std::fs::metadata(&path).unwrap_err();
    assert_ne!(read.kind(), std::io::ErrorKind::NotFound, "{read}");
    configure(&dirs, &path);
    let helper = helper(&dirs, None, Counting::serving(Vec::new()));

    let error = helper.get().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("vz_helper.path"), "{error}");
    assert!(error.message().contains(&read.to_string()), "{error}");
    assert!(!error.message().contains("is not a file"), "{error}");
}

#[skuld::test]
fn a_zip_whose_helper_path_cannot_be_read_is_refused_naming_the_read_error(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    // `bin` is a file, so the helper's path runs through it: Unix reads that as not a directory, Windows as absent.
    let zip = zip_of(&[("bin".to_owned(), b"a file".to_vec())]);
    let helper = helper(&dirs, Some(pinning(&zip)), Counting::serving(zip.clone()));
    let probe = home.join("probe");
    std::fs::write(&probe, b"a file").unwrap();
    let read = std::fs::metadata(probe.join(HELPER)).unwrap_err();

    let error = helper.get().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    if read.kind() == std::io::ErrorKind::NotFound {
        assert!(error.message().contains(&format!("holds no bin/{HELPER}")), "{error}");
    } else {
        assert!(error.message().contains(&read.to_string()), "{error}");
    }
    let published = published(&dirs.vz_helper());
    assert!(published.is_empty(), "{published:?}");
}
