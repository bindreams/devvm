use std::path::{Path, PathBuf};

use super::{Filled, byte_total, create_dir, finish, nearest_dir, taken_for_one, total};
use crate::access::sftp::local::HostSide;
use crate::access::sftp::plan::plan_tests::items;
use crate::access::sftp::plan::{self, Item, Kind, Mode};
use crate::access::sftp::sftp_tests::tree;
use crate::access::sftp::typed::Typed;
use crate::test_groups::{Group, symlinks};
#[cfg(windows)]
use crate::test_support::exfat::exfat_dir;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::{RecordingHost, TestHost};
use crate::test_support::name_folding::measured_one_name;
use crate::test_support::symlink::symlink;

fn file(size: u64) -> Item {
    Item {
        rel: vec!["f".to_owned()],
        kind: Kind::File {
            mode: Mode::fixed_file(false),
            mtime: None,
            size,
        },
    }
}

fn dir() -> Kind {
    Kind::Dir {
        mode: Mode::FIXED_DIR,
        mtime: None,
    }
}

#[skuld::test]
fn the_total_counts_what_the_walk_found() {
    let items = [file(1024), file(1024)];
    assert_eq!(total(&dir(), &items), "2 files (2.0 KiB), 0 symlinks, 0 directories");
}

#[skuld::test]
fn sizes_that_sum_past_u64_are_announced_as_more_than_the_largest_total() {
    // A guest reports these sizes; none of them is checked against the others.
    let items = [file(1 << 63), file(1 << 63), file(1)];
    let max = crate::progress::human_bytes(u64::MAX);
    assert_eq!(
        total(&dir(), &items),
        format!("3 files (more than {max}), 0 symlinks, 0 directories")
    );
    assert_eq!(
        total(&file(u64::MAX).kind, &[file(u64::MAX)]),
        format!("2 files (more than {max}), 0 symlinks, 0 directories")
    );
}

#[skuld::test]
fn a_sum_that_ends_exactly_at_u64_max_is_not_an_overflow() {
    let items = [file(u64::MAX - 1), file(1)];
    let max = crate::progress::human_bytes(u64::MAX);
    assert_eq!(
        total(&dir(), &items),
        format!("2 files ({max}), 0 symlinks, 0 directories")
    );
}

#[skuld::test]
fn the_task_total_is_the_sum_of_the_file_sizes() {
    let items = [file(1024), file(1), dir_item()];
    assert_eq!(byte_total(&dir(), &items), 1025);
    assert_eq!(byte_total(&file(7).kind, &[]), 7);
    assert_eq!(byte_total(&dir(), &[]), 0);
}

#[skuld::test]
fn a_copy_past_u64_max_total_still_reports() {
    // A guest reports these sizes; the task's total is the largest there is, not a wrapped or refused one.
    let items = [file(1 << 63), file(1 << 63), file(1)];
    assert_eq!(byte_total(&dir(), &items), u64::MAX);
}

fn dir_item() -> Item {
    Item {
        rel: vec!["d".to_owned()],
        kind: dir(),
    }
}

/// A side that keeps no permission bits has no mode to set: finishing a directory there says nothing.
#[skuld::test]
fn finishing_a_directory_on_a_side_without_permission_bits_says_nothing(#[fixture(unicode_home)] home: &Path) {
    let host = RecordingHost::new();
    host.answer_change_dir_mode(Ok(None));
    let progress = MemoryProgress::default();
    let dirs = vec![Filled {
        path: home.join("d"),
        mtime: None,
        mode: Some(0o555),
    }];
    finish(&HostSide::new(&host, Typed::none()), dirs, true, Vec::new(), &progress).unwrap();
    assert!(progress.warnings().is_empty(), "{:?}", progress.warnings());
}

/// A host directory found there when the copy made it, and gone when it looked, is made again.
#[skuld::test]
fn a_host_directory_gone_after_it_was_found_there_is_made_again(#[fixture(unicode_home)] home: &Path) {
    let host = RecordingHost::new();
    host.answer_create_dir_with_mode(Err(std::io::ErrorKind::AlreadyExists.into()));
    let dir = home.join("d");

    let made = create_dir(&HostSide::new(&host, Typed::none()), &dir, Some(Mode::FIXED_DIR)).unwrap();

    assert!(made);
    assert!(dir.is_dir());
}

/// Which two of `names`, entries of one source directory, the host directory `dir` takes for one.
fn host_taken_for_one(dir: &Path, names: &[&str]) -> crate::Result<Option<[String; 2]>> {
    let side = HostSide::new(&TestHost, Typed::none());
    let entries = items(names);
    let sets = plan::twins(&entries);
    let found = taken_for_one(&side, &dir.to_owned(), &sets.iter().collect::<Vec<_>>())?;
    Ok(found.map(|pair| pair.map(|rel| rel.join("/"))))
}

/// The host's file system answers which names a directory takes for one, for that directory and for one not made yet
/// below it, and the probe leaves nothing behind.
#[skuld::test]
fn a_host_directory_answers_which_names_it_takes_for_one_as_its_file_system_finds_them(
    #[fixture(unicode_home)] home: &Path,
) {
    for [a, b] in [
        ["README", "Readme"],
        ["cafe\u{301}", "caf\u{e9}"],
        ["\u{3c3}", "\u{3c2}"],
    ] {
        let want = measured_one_name(home, a, b).then(|| [a.to_owned(), b.to_owned()]);
        for dir in [home.to_owned(), home.join("not").join("made")] {
            assert_eq!(host_taken_for_one(&dir, &[a, b]).unwrap(), want, "{}", dir.display());
        }
    }
    assert!(tree(home).is_empty(), "the probes are gone: {:?}", tree(home));
}

/// A host directory the user may write in but not list is asked about every set.
#[cfg(unix)]
#[skuld::test]
fn a_host_directory_that_cannot_be_listed_answers_which_names_it_takes_for_one(#[fixture(unicode_home)] home: &Path) {
    use crate::test_support::file_mode::set_mode;

    crate::test_support::root::refuse_root("directory modes do not bind root");
    let want = measured_one_name(home, "README", "Readme").then(|| ["README".to_owned(), "Readme".to_owned()]);
    let dir = home.join("drop");
    std::fs::create_dir(&dir).unwrap();
    // To its owner, what `0733` is to everyone else.
    set_mode(&dir, 0o333);

    let found = host_taken_for_one(&dir, &["README", "Readme"]);
    set_mode(&dir, 0o755);

    assert_eq!(found.unwrap(), want);
    assert!(tree(&dir).is_empty(), "the probe is gone: {:?}", tree(&dir));
}

/// exFAT has no per-directory case flag, and finds a name by its other case.
#[cfg(windows)]
#[skuld::test]
fn an_exfat_directory_takes_names_differing_in_case_for_one(#[fixture(exfat_dir)] volume: &Path) {
    let dir = volume.join("names");
    std::fs::create_dir(&dir).unwrap();

    let found = host_taken_for_one(&dir, &["README", "Readme"]).unwrap();

    assert_eq!(found, Some(["README".to_owned(), "Readme".to_owned()]));
    assert!(tree(&dir).is_empty(), "the probe is gone: {:?}", tree(&dir));
}

/// A probe that fails names the directory it was for.
#[skuld::test]
fn a_failed_probe_names_the_directory_it_was_for(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let looped = home.join("loop");
    symlink(&looped, &looped);
    let dir = looped.join("x");

    let error = host_taken_for_one(&dir, &["a", "A"]).unwrap_err();
    assert!(
        error.message().starts_with(&format!(
            "cannot test which names the host directory {} takes for one: cannot inspect {}: ",
            dir.display(),
            dir.display()
        )),
        "{error}"
    );
}

/// The nearest directory of a path is the path, or the directory holding the nearest part of it that is there: a file
/// or a link leading nowhere is not a directory, and a relative path with nothing of it there is in the working
/// directory.
#[skuld::test]
fn the_nearest_directory_holds_whatever_is_in_the_way(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let file = home.join("file");
    std::fs::write(&file, "x").unwrap();
    let dangling = home.join("dangling");
    symlink(&home.join("nowhere"), &dangling);
    let linked = home.join("linked");
    symlink(home, &linked);

    assert_eq!(nearest_dir(&side, &home.to_owned()).unwrap(), home);
    assert_eq!(nearest_dir(&side, &home.join("not").join("made")).unwrap(), home);
    assert_eq!(nearest_dir(&side, &file).unwrap(), home);
    assert_eq!(nearest_dir(&side, &file.join("below")).unwrap(), home);
    assert_eq!(nearest_dir(&side, &dangling).unwrap(), home);
    assert_eq!(nearest_dir(&side, &linked.join("new")).unwrap(), linked);
    let relative = PathBuf::from(format!("devvm-not-there-{}", std::process::id())).join("x");
    assert_eq!(nearest_dir(&side, &relative).unwrap(), Path::new("."));
}

/// A look that fails on the way up is an error, never a part found absent: a path through a symlink loop, at the loop
/// or below it, has no nearest directory.
#[skuld::test]
fn a_link_loop_at_or_above_a_path_leaves_it_no_nearest_directory(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let looped = home.join("loop");
    symlink(&looped, &looped);

    let error = nearest_dir(&side, &looped).unwrap_err();
    let said = format!("cannot inspect where the symlink leads at {}: ", looped.display());
    assert!(error.message().starts_with(&said), "{error}");
    for path in [looped.join("x"), looped.join("a").join("b")] {
        let error = nearest_dir(&side, &path).unwrap_err();
        assert!(
            error
                .message()
                .starts_with(&format!("cannot inspect {}: ", path.display())),
            "{error}"
        );
    }
}

/// A directory that cannot be searched hides what is below it: the look fails, and the path has no nearest directory.
#[cfg(unix)]
#[skuld::test]
fn a_path_below_a_directory_that_cannot_be_searched_has_no_nearest_directory(#[fixture(unicode_home)] home: &Path) {
    use std::os::unix::fs::PermissionsExt;

    crate::test_support::root::refuse_root("directory modes do not bind root");
    let side = HostSide::new(&TestHost, Typed::none());
    let locked = home.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let path = locked.join("x");

    let found = nearest_dir(&side, &path);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = found.unwrap_err();
    assert!(
        error
            .message()
            .starts_with(&format!("cannot inspect {}: ", path.display())),
        "{error}"
    );
}
