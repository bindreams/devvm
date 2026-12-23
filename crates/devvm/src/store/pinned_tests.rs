//! Installing a pinned zip, here a small one served from a table.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Cache, PinnedZip, Superseded};
use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_of};
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::{ErrorKind, Result, host};

const URL: &str = "https://example.test/program.zip";

/// A program's zip, its cache directory, and how often it was extracted.
struct World {
    root: PathBuf,
    zip: Vec<u8>,
    transport: Arc<Counting>,
    progress: Arc<MemoryProgress>,
    fetcher: Fetcher,
    extractions: AtomicUsize,
}

fn world(home: &Path) -> World {
    let files: Vec<(String, Vec<u8>)> = ["bin/tool", "share/deep/a.fd", "share/b.fd"]
        .map(|name| (name.to_owned(), name.as_bytes().to_vec()))
        .into();
    let zip = zip_of(&files);
    let transport = Counting::serving(zip.clone());
    let progress = Arc::new(MemoryProgress::default());
    World {
        root: home.join("cache"),
        fetcher: Fetcher::new(home.join("downloads"), transport.clone(), progress.clone()),
        zip,
        transport,
        progress,
        extractions: AtomicUsize::new(0),
    }
}

impl World {
    fn install(&self) -> Result<PathBuf> {
        let cache = Cache {
            host: host::current(),
            fetcher: &self.fetcher,
            progress: &*self.progress,
            root: &self.root,
            superseded: Superseded::Kept,
        };
        let install = cache.install(
            &PinnedZip {
                program: "the program",
                version: "1.0",
                url: URL,
                sha256: sha_of(&self.zip),
            },
            &|_| {
                self.extractions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )?;
        Ok(install.root)
    }

    fn extractions(&self) -> usize {
        self.extractions.load(Ordering::SeqCst)
    }
}

/// Asserts that `install` holds each file of the zip, with the zip's contents but for `changed`, whose are `mine`.
fn assert_whole(install: &Path, changed: Option<&str>) {
    for name in ["bin/tool", "share/deep/a.fd", "share/b.fd"] {
        let expected = if changed == Some(name) { "mine" } else { name };
        assert_eq!(std::fs::read_to_string(install.join(name)).unwrap(), expected, "{name}");
    }
}

#[skuld::test]
fn an_install_that_lost_files_gets_them_back_and_the_files_it_has_are_not_touched(
    #[fixture(unicode_home)] home: &Path,
) {
    let world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("bin/tool")).unwrap();
    std::fs::remove_dir_all(published.join("share/deep")).unwrap();
    std::fs::write(published.join("share/b.fd"), "mine").unwrap();

    assert_eq!(world.install().unwrap(), published);

    assert_whole(&published, Some("share/b.fd"));
    assert_eq!(world.extractions(), 2);
    assert_eq!(world.transport.gets(), 1, "the zip is in the downloads cache");
    world.install().unwrap();
    assert_eq!(world.extractions(), 2, "a repaired install is complete");
}

/// An install that a devvm before the list published, or one whose list was lost: nobody can tell that it is whole.
#[skuld::test]
fn an_install_with_no_readable_list_is_repaired_once(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    let list = published.join(super::files::LIST);
    for (round, damage) in [None, Some("not a list")].into_iter().enumerate() {
        std::fs::remove_file(&list).unwrap();
        if let Some(text) = damage {
            std::fs::write(&list, text).unwrap();
        }
        std::fs::remove_file(published.join("share/b.fd")).unwrap();

        world.install().unwrap();
        assert_whole(&published, None);
        world.install().unwrap();
        assert_eq!(
            world.extractions(),
            round + 2,
            "{damage:?}: extracted once more, not twice"
        );
    }
}

#[skuld::test]
fn threads_that_find_an_install_incomplete_repair_it_once_and_all_get_it_whole(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("bin/tool")).unwrap();

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert_whole(&world.install().unwrap(), None));
        }
    });

    assert_eq!(world.extractions(), 2);
}

#[skuld::test]
fn a_file_that_cannot_be_put_back_is_an_error_naming_it(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    let tool = published.join("bin/tool");
    // A directory with something in it has the file's name.
    std::fs::remove_file(&tool).unwrap();
    std::fs::create_dir(&tool).unwrap();
    std::fs::write(tool.join("mine"), b"").unwrap();

    let error = world.install().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains(&published.display().to_string()), "{error}");
    assert!(
        error.message().contains("tool is missing and cannot be put back"),
        "{error}"
    );
    assert!(tool.join("mine").is_file());
}

#[skuld::test]
fn a_zip_that_brings_a_file_of_the_lists_name_is_refused_and_nothing_is_published(
    #[fixture(unicode_home)] home: &Path,
) {
    let mut world = world(home);
    world.zip = zip_of(&[(super::files::LIST.to_owned(), b"[]".to_vec())]);
    world.transport = Counting::serving(world.zip.clone());
    world.fetcher = Fetcher::new(home.join("downloads"), world.transport.clone(), world.progress.clone());

    let error = world.install().unwrap_err();

    assert!(error.message().contains(super::files::LIST), "{error}");
    let published: Vec<_> = std::fs::read_dir(&world.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert!(published.is_empty(), "{published:?}");
}
