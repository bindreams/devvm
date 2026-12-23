//! Several programs at several pins over one cache. A program is a file the test makes; nothing runs it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_of};
use crate::host::{self, HoldOutcome};
use crate::store::fetch::Fetcher;
use crate::store::lock::{FileLock, Mode};
use crate::store::pinned::{Cache, Install, PinnedZip, Superseded, lock_file};
use crate::test_groups::{Group, symlinks};
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::symlink::symlink;
use crate::{Error, ErrorKind, Result};

const FILES: [&str; 2] = ["bin/tool", "share/a.fd"];

/// One devvm: the program it runs in and the version it pins.
pub(super) struct Devvm {
    home: PathBuf,
    client: Result<PathBuf>,
    version: &'static str,
    zip: Vec<u8>,
    transport: Arc<Counting>,
    progress: Arc<MemoryProgress>,
    extractions: AtomicUsize,
}

/// The devvm at `version` in the program `name`, which exists.
pub(super) fn devvm(home: &Path, name: impl AsRef<Path>, version: &'static str) -> Devvm {
    let program = home.join(name);
    std::fs::write(&program, b"a program").unwrap();
    let files: Vec<(String, Vec<u8>)> = FILES
        .iter()
        .map(|name| ((*name).to_owned(), format!("{name} {version}").into_bytes()))
        .collect();
    let zip = zip_of(&files);
    Devvm {
        home: home.to_owned(),
        client: Ok(program),
        version,
        transport: Counting::serving(zip.clone()),
        zip,
        progress: Arc::new(MemoryProgress::default()),
        extractions: AtomicUsize::new(0),
    }
}

impl Devvm {
    fn root(&self) -> PathBuf {
        self.home.join("cache")
    }

    fn try_install(&self) -> Result<Install> {
        let fetcher = Fetcher::new(
            self.home.join("downloads"),
            self.transport.clone(),
            self.progress.clone(),
        );
        Cache {
            host: host::current(),
            fetcher: &fetcher,
            progress: &*self.progress,
            root: &self.root(),
            superseded: Superseded::Removed { client: &self.client },
        }
        .install(
            &PinnedZip {
                program: "the program",
                version: self.version,
                url: "https://example.test/program.zip",
                sha256: sha_of(&self.zip),
            },
            &|_| {
                self.extractions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            &|_, _| Ok(()),
        )
    }

    fn install(&self) -> Install {
        let install = self.try_install().unwrap();
        self.assert_whole(&install.root);
        install
    }

    /// Installs, uses the build and exits.
    pub(super) fn run(&self) -> PathBuf {
        self.install().root
    }

    pub(super) fn assert_whole(&self, build: &Path) {
        for name in FILES {
            assert_eq!(
                std::fs::read_to_string(build.join(name)).unwrap(),
                format!("{name} {}", self.version)
            );
        }
    }

    fn extractions(&self) -> usize {
        self.extractions.load(Ordering::SeqCst)
    }

    fn client_files(&self) -> usize {
        std::fs::read_dir(self.root().join(".clients"))
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().extension().is_some_and(|e| e == "json"))
            .count()
    }

    fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".extract-"))
            .collect()
    }
}

#[skuld::test]
fn an_upgraded_program_leaves_only_the_build_it_needs_now(#[fixture(unicode_home)] home: &Path) {
    let old = devvm(home, "devvm", "1.0").run();
    let upgraded = devvm(home, "devvm", "2.0");

    let new = upgraded.run();

    assert!(!old.exists(), "the superseded build is removed");
    upgraded.assert_whole(&new);
    assert!(upgraded.leftovers().is_empty(), "{:?}", upgraded.leftovers());
    assert!(lock_file(&old).is_file(), "the lock file stays");
    assert!(
        upgraded.progress.warnings().is_empty(),
        "{:?}",
        upgraded.progress.warnings()
    );
    // The upgrade is undone: the old build is had again, from the downloads cache.
    let downgraded = devvm(home, "devvm", "1.0");
    assert_eq!(downgraded.run(), old);
    assert_eq!(downgraded.transport.gets(), 0);
    assert!(!new.exists());
}

#[skuld::test]
fn a_build_another_program_needs_stays_until_that_program_is_gone(#[fixture(unicode_home)] home: &Path) {
    let other = devvm(home, "other", "1.0");
    let theirs = other.run();

    let superseded = devvm(home, "devvm", "2.0").run();
    other.assert_whole(&theirs);

    std::fs::remove_file(home.join("other")).unwrap();
    let last = devvm(home, "devvm", "3.0");
    last.run();
    assert!(!theirs.exists() && !superseded.exists());
    assert_eq!(
        last.client_files(),
        1,
        "the client file of the program that is gone is dropped"
    );
}

#[skuld::test]
fn a_build_in_use_is_skipped_and_goes_at_the_next_cleanup(#[fixture(unicode_home)] home: &Path) {
    let first = devvm(home, "devvm", "1.0");
    let in_use = first.install();

    let second = devvm(home, "devvm", "2.0").run();
    first.assert_whole(&in_use.root);

    let old = in_use.root.clone();
    drop(in_use);
    devvm(home, "devvm", "3.0").run();
    assert!(!old.exists() && !second.exists());
}

/// Cleanup runs when a new build appears, and at no other time: not when a build is found, nor when one is repaired.
#[skuld::test]
fn finding_or_repairing_a_build_removes_nothing(#[fixture(unicode_home)] home: &Path) {
    let other = devvm(home, "other", "1.0").run();
    let devvm = devvm(home, "devvm", "2.0");
    let build = devvm.run();
    std::fs::remove_file(home.join("other")).unwrap();

    devvm.run();
    assert!(other.is_dir());

    std::fs::remove_file(build.join(FILES[0])).unwrap();
    devvm.run();
    assert_eq!(devvm.extractions(), 2, "the build was repaired");
    assert!(other.is_dir());
}

#[skuld::test]
fn an_incomplete_build_is_repaired_while_it_is_in_use(#[fixture(unicode_home)] home: &Path) {
    let devvm = devvm(home, "devvm", "1.0");
    let in_use = devvm.install();
    let running = std::fs::File::open(in_use.root.join(FILES[0])).unwrap();
    std::fs::remove_file(in_use.root.join(FILES[1])).unwrap();

    assert_eq!(devvm.run(), in_use.root);

    drop(running);
}

/// What a cleanup under way does to the build a devvm wants, by the locks it holds.
fn while_a_cleanup_has(devvm: &Devvm, build: &Path, cleanup: impl FnOnce()) -> Install {
    let mut extraction = FileLock::open(&devvm.root().join(".extract.lock")).unwrap();
    assert!(extraction.try_lock(Mode::Exclusive).unwrap());
    let HoldOutcome::Taken(hold) = host::current().hold_existing(&lock_file(build)).unwrap() else {
        panic!("nobody uses the build");
    };
    installed_once(devvm, "waiting for another devvm process to extract", || {
        cleanup();
        drop(hold);
        drop(extraction);
    })
}

/// The install of `devvm`, which says `waiting` and goes on after `free`.
fn installed_once(devvm: &Devvm, waiting: &str, free: impl FnOnce()) -> Install {
    std::thread::scope(|scope| {
        let installing = scope.spawn(|| devvm.install());
        // The devvm says that it waits before it does. One that returns instead ends the test.
        while !installing.is_finished()
            && !devvm
                .progress
                .messages()
                .iter()
                .any(|message| message.contains(waiting))
        {
            std::thread::yield_now();
        }
        assert!(!installing.is_finished(), "the devvm did not wait");
        free();
        installing.join().unwrap()
    })
}

#[skuld::test]
fn a_devvm_that_meets_a_cleanup_waits_and_extracts_the_build_again_when_it_was_removed(
    #[fixture(unicode_home)] home: &Path,
) {
    let devvm = devvm(home, "devvm", "1.0");
    let build = devvm.run();

    while_a_cleanup_has(&devvm, &build, || std::fs::remove_dir_all(&build).unwrap());

    assert_eq!(devvm.extractions(), 2);
    assert_eq!(devvm.transport.gets(), 1);
}

#[skuld::test]
fn a_devvm_that_meets_a_cleanup_uses_the_build_when_it_was_kept_and_downloads_nothing(
    #[fixture(unicode_home)] home: &Path,
) {
    let devvm = devvm(home, "devvm", "1.0");
    let build = devvm.run();
    std::fs::remove_dir_all(home.join("downloads")).unwrap();

    while_a_cleanup_has(&devvm, &build, || {});

    assert_eq!(devvm.extractions(), 1);
    assert_eq!(devvm.transport.gets(), 1);
}

/// A program that is not devvm (a backup agent, an antivirus) has the lock file: no cleanup runs, so the build is there
/// to be used.
#[skuld::test]
fn a_devvm_waits_until_another_program_closes_the_lock_file_of_its_build(#[fixture(unicode_home)] home: &Path) {
    let devvm = devvm(home, "devvm", "1.0");
    let build = devvm.run();
    let HoldOutcome::Taken(open) = host::current().hold_existing(&lock_file(&build)).unwrap() else {
        panic!("nobody uses the build");
    };

    let waiting = format!("waiting for another program to close {}", lock_file(&build).display());
    let install = installed_once(&devvm, &waiting, || drop(open));

    assert!(install.hold.is_some(), "the build is held");
    assert_eq!(devvm.extractions(), 1);
}

/// Which build the program of such a file needs is not known, so all of them stay.
#[skuld::test]
fn a_client_file_that_cannot_be_read_keeps_every_build_and_is_named_in_a_warning(#[fixture(unicode_home)] home: &Path) {
    let old = devvm(home, "devvm", "1.0").run();
    let devvm = devvm(home, "devvm", "2.0");
    std::fs::write(devvm.root().join(".clients").join("odd.json"), "{").unwrap();

    devvm.run();

    assert!(old.is_dir());
    let warnings = devvm.progress.warnings();
    assert!(
        warnings.iter().any(|warning| warning.contains("odd.json")),
        "{warnings:?}"
    );
}

/// Nothing says that a build without a lock file is in use.
#[skuld::test]
fn a_build_without_a_lock_file_that_no_program_names_is_removed(#[fixture(unicode_home)] home: &Path) {
    let devvm = devvm(home, "devvm", "2.0");
    let old = devvm.root().join("1.0-0123456789ab");
    std::fs::create_dir_all(old.join("bin")).unwrap();

    devvm.run();

    assert!(!old.exists());
}

#[skuld::test]
fn only_directories_named_like_a_build_are_removed(#[fixture(unicode_home)] home: &Path) {
    let devvm = devvm(home, "devvm", "2.0");
    let directories = [
        "mine",
        "1.0-ABCDEFABCDEF",
        "1.0-0123456789abc",
        "-0123456789ab",
        "0123456789ab",
    ];
    for name in directories {
        std::fs::create_dir_all(devvm.root().join(name)).unwrap();
    }
    let file = devvm.root().join("1.0-0123456789ab");
    std::fs::write(&file, b"mine").unwrap();

    devvm.run();

    for name in directories {
        assert!(devvm.root().join(name).is_dir(), "{name}");
    }
    assert!(file.is_file());
}

#[skuld::test]
fn a_link_named_like_a_build_stays_and_so_does_what_it_leads_to(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let devvm = devvm(home, "devvm", "2.0");
    let target = home.join("theirs");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("file"), b"theirs").unwrap();
    std::fs::create_dir_all(devvm.root()).unwrap();
    let link = devvm.root().join("1.0-0123456789ab");
    symlink(&target, &link);

    devvm.run();

    assert!(link.is_symlink());
    assert!(target.join("file").is_file());
}

/// Here a directory has the name of the build's lock file, so no hold can be tried.
#[skuld::test]
fn a_build_whose_use_cannot_be_told_stays_and_is_named_in_a_warning(#[fixture(unicode_home)] home: &Path) {
    let old = devvm(home, "devvm", "1.0").run();
    std::fs::remove_file(lock_file(&old)).unwrap();
    std::fs::create_dir(lock_file(&old)).unwrap();
    let devvm = devvm(home, "devvm", "2.0");

    devvm.run();

    assert!(old.is_dir());
    let named = format!("{} stays: cannot tell whether it is in use", old.display());
    let warnings = devvm.progress.warnings();
    assert!(warnings.iter().any(|warning| warning.contains(&named)), "{warnings:?}");
}

/// On Windows a file that is held cannot be deleted, as a file of a running program cannot.
#[skuld::test]
fn a_leftover_that_cannot_be_removed_is_a_warning_and_the_build_is_extracted(#[fixture(unicode_home)] home: &Path) {
    let devvm = devvm(home, "devvm", "1.0");
    let leftover = devvm.root().join(".extract-killed");
    std::fs::create_dir_all(&leftover).unwrap();
    let hold = host::current().hold_new(&leftover.join("held")).unwrap();

    devvm.run();

    let warnings = devvm.progress.warnings();
    let warned = warnings.iter().any(|warning| warning.contains(".extract-killed"));
    assert_eq!(warned, leftover.exists(), "{warnings:?}");
    drop(hold);
}

#[skuld::test]
fn a_program_that_cannot_be_recorded_still_gets_its_build_with_a_warning(#[fixture(unicode_home)] home: &Path) {
    let mut devvm = devvm(home, "devvm", "1.0");
    devvm.client = Err(Error::new(ErrorKind::Io, "no such program"));

    devvm.run();

    let warnings = devvm.progress.warnings();
    assert!(
        warnings.iter().any(|warning| warning.contains("no such program")),
        "{warnings:?}"
    );
}

/// Every program that finds a build is recorded, not only the one that published it.
#[skuld::test]
fn a_program_that_found_its_build_in_the_cache_keeps_it_too(#[fixture(unicode_home)] home: &Path) {
    let first = devvm(home, "first", "1.0").run();
    let second = devvm(home, "second", "1.0");
    assert_eq!(second.run(), first);
    assert_eq!(second.extractions(), 0);

    devvm(home, "first", "2.0").run();

    second.assert_whole(&first);
}

/// Such a program may be there: on a share that is away, or behind a directory that is closed to this user. Here its path
/// holds a NUL, so that every look fails.
#[skuld::test]
fn a_program_that_cannot_be_looked_at_keeps_its_build(#[fixture(unicode_home)] home: &Path) {
    let mut unseen = devvm(home, "unseen", "1.0");
    unseen.client = Ok(home.join("a\0b"));
    let build = unseen.run();

    let other = devvm(home, "other", "2.0");
    other.run();

    unseen.assert_whole(&build);
    assert_eq!(other.client_files(), 2);
}

#[skuld::test]
fn a_program_that_repaired_a_build_keeps_it(#[fixture(unicode_home)] home: &Path) {
    let build = devvm(home, "first", "1.0").run();
    std::fs::remove_file(build.join(FILES[0])).unwrap();
    let second = devvm(home, "second", "1.0");
    second.run();
    assert_eq!(second.extractions(), 1, "the build was repaired");

    devvm(home, "first", "2.0").run();

    second.assert_whole(&build);
}

/// A program is installed again while a cleanup that saw it gone is about to drop its client file.
#[skuld::test]
fn a_program_whose_client_file_a_cleanup_drops_as_it_starts_is_recorded_again(#[fixture(unicode_home)] home: &Path) {
    let program = devvm(home, "devvm", "1.0");
    let build = program.run();
    let clients = program.root().join(".clients");
    let mut cleanup = FileLock::open(&clients.join(".lock")).unwrap();
    assert!(cleanup.try_lock(Mode::Exclusive).unwrap());

    installed_once(
        &program,
        "waiting for another devvm process to finish with the list of programs",
        || {
            for entry in std::fs::read_dir(&clients).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|e| e == "json") {
                    std::fs::remove_file(path).unwrap();
                }
            }
            drop(cleanup);
        },
    );

    devvm(home, "other", "2.0").run();
    program.assert_whole(&build);
}

/// Leaves `build` without its list, and `devvm` without a way to have its zip again.
fn make_unrepairable(devvm: &mut Devvm, build: &Path) {
    std::fs::remove_file(build.join(".files.json")).unwrap();
    std::fs::remove_dir_all(devvm.home.join("downloads")).unwrap();
    // What is served is not the zip that is pinned.
    devvm.transport = Counting::serving(Vec::new());
}

#[skuld::test]
fn a_build_that_is_used_as_it_is_stays_while_it_is_in_use(#[fixture(unicode_home)] home: &Path) {
    let mut first = devvm(home, "devvm", "1.0");
    // No client file names the build, so the hold alone keeps it.
    first.client = Err(Error::new(ErrorKind::Io, "no such program"));
    let build = first.run();
    make_unrepairable(&mut first, &build);
    let in_use = first.install();
    assert_eq!(first.extractions(), 1, "the build was not repaired");

    devvm(home, "other", "2.0").run();
    first.assert_whole(&build);

    drop(in_use);
    devvm(home, "other", "3.0").run();
    assert!(!build.exists());
}

#[skuld::test]
fn a_build_that_is_used_as_it_is_is_kept_for_its_program(#[fixture(unicode_home)] home: &Path) {
    let build = devvm(home, "first", "1.0").run();
    let mut second = devvm(home, "second", "1.0");
    make_unrepairable(&mut second, &build);
    second.run();

    devvm(home, "first", "2.0").run();

    second.assert_whole(&build);
}
