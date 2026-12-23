//! Installing a pinned zip, here a small one served from a table.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Cache, PinnedZip, Superseded};
use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_of};
use crate::store::fetch::Fetcher;
use crate::test_groups::{Group, symlinks};
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::symlink::symlink;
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

    /// The warnings that a build is used as it is.
    fn used_as_it_is(&self) -> Vec<String> {
        let mut warnings = self.progress.warnings();
        warnings.retain(|warning| warning.contains("is used as it is"));
        warnings
    }

    /// The one warning that a build is used as it is, which names the build and no extraction directory.
    fn warning(&self, published: &Path) -> String {
        let warnings = self.used_as_it_is();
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

/// From here on `file` can be neither read nor replaced.
fn replace_with_a_directory(file: &Path) {
    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
}

/// `file`, a name with `/`, as a message shows it.
fn shown(file: &str) -> String {
    file.split('/').collect::<PathBuf>().display().to_string()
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

/// Without a readable list nobody can tell that an install is whole.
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
    assert_eq!(world.used_as_it_is().len(), 1);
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
    assert!(world.used_as_it_is().is_empty(), "{:?}", world.used_as_it_is());
}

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

/// A build without its list, on a PC that cannot have the zip again.
#[skuld::test]
fn a_build_with_no_list_is_used_with_a_warning_when_its_zip_cannot_be_had(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(super::files::LIST)).unwrap();
    world.go_offline();

    assert_eq!(world.install().unwrap(), published);

    let warning = world.warning(&published);
    assert!(warning.contains("no network in this test"), "{warning}");
    assert!(
        warning.contains("nothing tells which of its files are missing: .files.json is missing"),
        "{warning}"
    );
}

#[skuld::test]
fn the_warning_for_a_build_with_a_damaged_list_says_that_the_list_is_damaged(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::write(published.join(super::files::LIST), "{").unwrap();
    world.go_offline();

    world.install().unwrap();

    let warning = world.warning(&published);
    assert!(
        warning.contains("nothing tells which of its files are missing: .files.json is not a list of files"),
        "{warning}"
    );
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

/// A build without its list, which lost a file that cannot be put back.
#[skuld::test]
fn a_repair_that_fails_leaves_a_list_that_says_what_is_missing(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join(super::files::LIST)).unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.lose_from_extractions("share/b.fd");

    world.install().unwrap();

    let warning = world.warning(&published);
    let lacked = format!("used as it is ({} is missing)", shown("share/b.fd"));
    assert!(warning.contains(&lacked), "{warning}");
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

/// A look at a link that leads to itself fails on every host.
#[skuld::test]
fn a_file_that_cannot_be_looked_at_is_left_alone_and_does_not_keep_the_others_from_being_put_back(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let world = world(home);
    let published = world.install().unwrap();
    let unseen = published.join("share/deep/a.fd");
    std::fs::remove_file(&unseen).unwrap();
    symlink(&unseen, &unseen);
    std::fs::remove_file(published.join("share/b.fd")).unwrap();

    assert_eq!(world.install().unwrap(), published);

    assert!(published.join("share/b.fd").is_file());
    assert!(unseen.is_symlink());
    let warning = world.warning(&published);
    let lacked = format!("used as it is (cannot look at {}: ", shown("share/deep/a.fd"));
    assert!(warning.contains(&lacked), "{warning}");
    assert!(!warning.contains("is missing"), "{warning}");
}

#[skuld::test]
fn a_build_whose_only_lack_is_a_file_that_cannot_be_looked_at_is_not_extracted_again(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let world = world(home);
    let published = world.install().unwrap();
    let unseen = published.join("share/deep/a.fd");
    std::fs::remove_file(&unseen).unwrap();
    symlink(&unseen, &unseen);

    assert_eq!(world.install().unwrap(), published);

    assert_eq!(world.extractions(), 1, "a repair leaves such a file alone");
    assert!(world.warning(&published).contains("cannot look at"));
}

#[skuld::test]
fn a_list_that_names_other_files_than_the_zip_is_replaced(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    std::fs::write(published.join(super::files::LIST), r#"["bin/tool","bin/x.dll"]"#).unwrap();

    assert_eq!(world.install().unwrap(), published);
    assert_eq!(world.install().unwrap(), published);

    assert_whole(&published, None);
    assert_eq!(world.extractions(), 2, "one repair");
    assert_eq!(world.used_as_it_is(), Vec::<String>::new());
}

/// A cleaner takes a file, and the list while the zip is extracted.
#[skuld::test]
fn a_list_that_goes_during_the_extraction_is_written_again(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    let list = published.join(super::files::LIST);
    world.check = Box::new(move |_| {
        std::fs::remove_file(&list).unwrap();
        Ok(())
    });

    assert_eq!(world.install().unwrap(), published);

    assert_whole(&published, None);
    assert_eq!(world.used_as_it_is(), Vec::<String>::new());
}

/// The list cannot be read or written, and a file cannot be put back.
#[skuld::test]
fn a_repair_that_fails_in_more_than_one_way_names_each(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    replace_with_a_directory(&published.join(super::files::LIST));
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.lose_from_extractions("share/b.fd");

    world.install().unwrap();

    let warning = world.warning(&published);
    assert!(warning.contains("cannot read .files.json"), "{warning}");
    assert!(warning.contains("cannot write .files.json"), "{warning}");
    assert!(warning.contains("b.fd is missing and cannot be put back"), "{warning}");
}

#[skuld::test]
fn a_build_whose_list_cannot_be_read_gets_its_missing_files_back(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    replace_with_a_directory(&published.join(super::files::LIST));
    std::fs::remove_file(published.join(NEEDED)).unwrap();

    assert_eq!(world.install().unwrap(), published);

    assert_whole(&published, None);
}

#[skuld::test]
fn a_repair_says_what_the_build_lacked(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    std::fs::remove_file(published.join("bin/tool")).unwrap();
    std::fs::remove_file(published.join("share/b.fd")).unwrap();
    world.install().unwrap();
    std::fs::remove_file(published.join(super::files::LIST)).unwrap();
    world.install().unwrap();

    let repairing = format!("repairing {}: ", published.display());
    let (tool, firmware) = (shown("bin/tool"), shown("share/b.fd"));
    assert_eq!(
        world.progress.warnings(),
        [
            format!("{repairing}{tool} is missing, {firmware} is missing"),
            format!("{repairing}.files.json is missing"),
        ]
    );
}

/// Another devvm repairs the build while this one fails to.
#[skuld::test]
fn a_build_that_is_whole_after_a_failed_install_is_used_without_a_warning(#[fixture(unicode_home)] home: &Path) {
    let mut world = world(home);
    let published = world.install().unwrap();
    let lost = published.join("share/b.fd");
    std::fs::remove_file(&lost).unwrap();
    world.check = Box::new(move |_| {
        std::fs::write(&lost, "share/b.fd").unwrap();
        Err(Error::new(ErrorKind::Store, "its tool does not start"))
    });

    assert_eq!(world.install().unwrap(), published);

    assert!(world.progress.warnings().is_empty(), "{:?}", world.progress.warnings());
    let messages = world.progress.messages();
    assert!(
        messages.iter().any(|text| text.contains("its tool does not start")),
        "{messages:?}"
    );
}

/// A list that is there and cannot be read leaves open what is missing.
#[skuld::test]
fn a_build_whose_list_cannot_be_read_is_used_with_a_warning(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let published = world.install().unwrap();
    replace_with_a_directory(&published.join(super::files::LIST));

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
