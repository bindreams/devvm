//! Installing a pinned zip, here a small one served from a table.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Cache, PinnedZip, Superseded};
use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_of};
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::transport::RefusingTransport;
use crate::{Error, ErrorKind, Result, host};

const URL: &str = "https://example.test/program.zip";

/// The files of the zip.
const FILES: [&str; 3] = ["bin/tool", "share/deep/a.fd", "share/b.fd"];

/// The one file of the zip that a launch needs.
const NEEDED: &str = "bin/tool";

/// What becomes of an extraction before it is published.
type Check = Box<dyn Fn(&Path) -> Result<()> + Send + Sync>;

/// A program's zip, its cache directory, and how often it was extracted.
struct World {
    downloads: PathBuf,
    root: PathBuf,
    zip: Vec<u8>,
    transport: Arc<Counting>,
    progress: Arc<MemoryProgress>,
    fetcher: Fetcher,
    extractions: AtomicUsize,
    check: Check,
}

fn world(home: &Path) -> World {
    let files: Vec<(String, Vec<u8>)> = FILES.map(|name| (name.to_owned(), name.as_bytes().to_vec())).into();
    let zip = zip_of(&files);
    let transport = Counting::serving(zip.clone());
    let progress = Arc::new(MemoryProgress::default());
    World {
        root: home.join("cache"),
        downloads: home.join("downloads"),
        fetcher: Fetcher::new(home.join("downloads"), transport.clone(), progress.clone()),
        zip,
        transport,
        progress,
        extractions: AtomicUsize::new(0),
        check: Box::new(|_| Ok(())),
    }
}

impl World {
    fn cache(&self) -> Cache<'_> {
        Cache {
            host: host::current(),
            fetcher: &self.fetcher,
            progress: &*self.progress,
            root: &self.root,
            superseded: Superseded::Kept,
        }
    }

    /// Publishes to `published` an extraction that lost `name` before the check.
    fn publish_without(&self, name: &str, published: &Path) -> Result<()> {
        let staging = tempfile::tempdir_in(&self.root).unwrap();
        let files = FILES.map(PathBuf::from);
        for file in files.iter().filter(|file| *file != Path::new(name)) {
            let path = staging.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        self.cache().publish(staging.path(), published, &files, &|_| {
            self.extractions.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn install(&self) -> Result<PathBuf> {
        let install = self.cache().install(
            &PinnedZip {
                program: "the program",
                version: "1.0",
                url: URL,
                sha256: sha_of(&self.zip),
            },
            &|extracted| {
                self.extractions.fetch_add(1, Ordering::SeqCst);
                (self.check)(extracted)
            },
            &|published, _| match published.join(NEEDED).is_file() {
                true => Ok(()),
                false => Err(Error::new(ErrorKind::Store, format!("a launch needs {NEEDED}"))),
            },
        )?;
        Ok(install.root)
    }

    /// From here on every extraction loses `name`, as to an antivirus that takes the file each time it appears.
    fn lose_from_extractions(&mut self, name: &'static str) {
        self.check = Box::new(move |extracted| {
            std::fs::remove_file(extracted.join(name)).unwrap();
            Ok(())
        });
    }

    /// From here on the zip is neither in the downloads cache nor to be downloaded.
    fn go_offline(&mut self) {
        std::fs::remove_dir_all(&self.downloads).unwrap();
        self.fetcher = Fetcher::new(
            self.downloads.clone(),
            Arc::new(RefusingTransport::default()),
            self.progress.clone(),
        );
    }

    /// The one warning there is, which names the build and no extraction directory.
    fn warning(&self, published: &Path) -> String {
        let warnings = self.progress.warnings();
        let [warning] = warnings.as_slice() else {
            panic!("not one warning: {warnings:?}");
        };
        assert_names_the_build(warning, published);
        warning.clone()
    }

    fn extractions(&self) -> usize {
        self.extractions.load(Ordering::SeqCst)
    }
}

/// Asserts that `message` names the published build, and no extraction directory: that is gone when it is read.
fn assert_names_the_build(message: &str, published: &Path) {
    assert!(message.contains(&published.display().to_string()), "{message}");
    assert!(!message.contains(super::EXTRACTION_PREFIX), "{message}");
}

/// Asserts that `install` holds each file of the zip, with the zip's contents but for `changed`, whose are `mine`.
fn assert_whole(install: &Path, changed: Option<&str>) {
    for name in FILES {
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

// A build that cannot be made whole ===================================================================================

#[skuld::test]
fn a_build_whose_repair_fails_is_used_with_a_warning_when_a_launch_does_not_need_the_file(
    #[fixture(unicode_home)] home: &Path,
) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.lose_from_extractions("share/b.fd");

    assert_eq!(world.install().unwrap(), published);

    let warning = world.warning(&published);
    assert!(warning.contains("b.fd is missing and cannot be put back"), "{warning}");

    // The next launch tries again, and here nothing takes the file any more.
    world.check = Box::new(|_| Ok(()));
    world.install().unwrap();
    assert_whole(&published, None);
    assert_eq!(world.progress.warnings().len(), 1);
}

#[skuld::test]
fn a_file_that_cannot_be_put_back_does_not_keep_the_others_from_it(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("share/deep/a.fd")).unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.lose_from_extractions("share/deep/a.fd");

    world.install().unwrap();

    assert!(published.join("share/b.fd").is_file());
    let warning = world.warning(&published);
    assert!(warning.contains("a.fd is missing and cannot be put back"), "{warning}");
}

#[skuld::test]
fn a_build_whose_repair_fails_is_an_error_naming_the_file_when_a_launch_needs_it(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(NEEDED)).unwrap();
    world.lose_from_extractions(NEEDED);

    let error = world.install().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(
        error.message().contains("tool is missing and cannot be put back"),
        "{error}"
    );
    assert_names_the_build(error.message(), &published);
    assert!(world.progress.warnings().is_empty(), "{:?}", world.progress.warnings());
}

/// All its files are there, so the refusal is about what is in them.
#[skuld::test]
fn an_extraction_that_is_refused_gives_a_build_nothing(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.check = Box::new(|_| Err(Error::new(ErrorKind::Store, "its tool does not start")));

    assert_eq!(world.install().unwrap(), published);

    assert!(!published.join("share/b.fd").exists());
    let warning = world.warning(&published);
    assert!(warning.contains("its tool does not start"), "{warning}");

    std::fs::remove_file(published.join(NEEDED)).unwrap();
    let error = world.install().unwrap_err();
    assert!(error.message().contains("its tool does not start"), "{error}");
    assert!(!published.join(NEEDED).exists());
}

/// Another program took the file before `check` saw the extraction, in which a tool may now not start.
#[skuld::test]
fn an_extraction_that_lost_a_file_is_not_checked_and_gives_a_build_the_others(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(NEEDED)).unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();

    let error = world.publish_without("share/b.fd", &published).unwrap_err();

    assert!(
        error.message().contains("b.fd is missing and cannot be put back"),
        "{error}"
    );
    assert_eq!(world.extractions(), 1, "only the first one was checked");
    assert!(published.join(NEEDED).is_file());
}

#[skuld::test]
fn a_first_install_whose_extraction_lost_a_file_is_used_when_a_launch_does_not_need_it(
    #[fixture(unicode_home)] home: &Path,
) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_dir_all(&published).unwrap();

    let error = world.publish_without("share/b.fd", &published).unwrap_err();

    assert!(error.message().contains("b.fd is gone from its extraction"), "{error}");
    assert_eq!(world.extractions(), 1, "only the first one was checked");
    // What `install` does with such an error, here for want of the zip.
    world.go_offline();
    assert_eq!(world.install().unwrap(), published);
    let warning = world.warning(&published);
    assert!(warning.contains("b.fd"), "{warning}");
}

/// A build of a devvm before the list, on a PC that cannot have the zip again.
#[skuld::test]
fn a_build_with_no_list_is_used_with_a_warning_when_its_zip_cannot_be_had(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(super::files::LIST)).unwrap();
    world.go_offline();

    assert_eq!(world.install().unwrap(), published);

    let warning = world.warning(&published);
    assert!(warning.contains("no network in this test"), "{warning}");
}

#[skuld::test]
fn the_warning_for_a_build_that_is_used_as_it_is_names_what_it_lacks(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.go_offline();

    world.install().unwrap();

    let warning = world.warning(&published);
    assert!(warning.contains("b.fd"), "{warning}");
    assert!(warning.contains("no network in this test"), "{warning}");
}

/// A build of a devvm before the list, which lost a file that cannot be put back.
#[skuld::test]
fn a_repair_that_fails_leaves_a_list_that_says_what_is_missing(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(super::files::LIST)).unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.lose_from_extractions("share/b.fd");

    world.install().unwrap();

    let warning = world.warning(&published);
    assert!(
        warning.contains(", without ") && warning.contains("b.fd: "),
        "{warning}"
    );
}

#[skuld::test]
fn a_build_that_lacks_what_a_launch_needs_is_an_error_naming_it_when_its_zip_cannot_be_had(
    #[fixture(unicode_home)] home: &Path,
) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(NEEDED)).unwrap();
    world.go_offline();

    let error = world.install().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Download, "{error}");
    assert!(error.message().contains("no network in this test"), "{error}");
    assert!(error.message().contains(NEEDED), "{error}");
    assert_names_the_build(error.message(), &published);
}

/// A list that is there and cannot be read leaves open what is missing; here a directory has its name.
#[skuld::test]
fn a_build_whose_list_cannot_be_read_is_used_with_a_warning(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    let list = published.join(super::files::LIST);
    std::fs::remove_file(&list).unwrap();
    std::fs::create_dir(&list).unwrap();

    assert_eq!(world.install().unwrap(), published);

    let warning = world.warning(&published);
    assert!(warning.contains(super::files::LIST), "{warning}");
}

#[skuld::test]
fn a_build_that_is_not_published_is_refused_whatever_its_extraction_lost(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    world.check = Box::new(|_| Err(Error::new(ErrorKind::Store, "b.fd is missing from it")));

    let error = world.install().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(error.message().contains("b.fd is missing from it"), "{error}");
    assert!(!error.message().contains(super::EXTRACTION_PREFIX), "{error}");
    assert!(world.progress.warnings().is_empty(), "{:?}", world.progress.warnings());
}

#[skuld::test]
fn an_entry_that_cannot_be_extracted_is_named_and_the_extraction_directory_is_not(
    #[fixture(unicode_home)] home: &Path,
) {
    // A file has the name of a directory of the entry.
    for (entries, name) in [
        (["bin", "bin/tool"], "bin/tool"),
        (["bin/tool", "bin/tool/deep"], "bin/tool/deep"),
    ] {
        let mut world = world(&home.join(name.replace('/', "-")));
        world.zip = zip_of(&entries.map(|name| (name.to_owned(), b"x".to_vec())));
        world.fetcher = Fetcher::new(
            world.downloads.clone(),
            Counting::serving(world.zip.clone()),
            world.progress.clone(),
        );

        let error = world.install().unwrap_err();

        assert!(error.message().contains(name), "{error}");
        assert!(!error.message().contains(super::EXTRACTION_PREFIX), "{error}");
    }
}
