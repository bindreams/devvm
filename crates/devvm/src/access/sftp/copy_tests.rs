use std::path::Path;

use super::{Filled, byte_total, finish, name_folding, total, with_removal};
use crate::access::sftp::local::HostSide;
use crate::access::sftp::plan::{Item, Kind, Mode};
use crate::access::sftp::sftp_tests::tree;
use crate::access::sftp::typed::Typed;
use crate::test_groups::{Group, symlinks};
#[cfg(windows)]
use crate::test_support::exfat::exfat_drive;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::{RecordingHost, TestHost};
use crate::test_support::name_folding::measured_folding;
use crate::test_support::symlink::symlink;
use crate::{Error, ErrorKind};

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

/// The probe answers what the host's file system does in a directory, for that directory and for one not made yet below
/// it, and leaves nothing behind.
#[skuld::test]
fn a_host_directory_answers_which_names_it_takes_for_one_as_its_file_system_finds_them(
    #[fixture(unicode_home)] home: &Path,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let measured = measured_folding(home);

    assert_eq!(name_folding(&side, &home.to_owned()).unwrap(), measured);
    assert_eq!(name_folding(&side, &home.join("not").join("made")).unwrap(), measured);
    assert!(tree(home).is_empty(), "the probes are gone: {:?}", tree(home));
}

/// exFAT has no per-directory case flag, and finds a name by its other case: the probe says what the volume does.
#[cfg(windows)]
#[skuld::test]
fn an_exfat_directory_answers_that_it_ignores_case(
    #[fixture(exfat_drive)] volume: &crate::test_support::exfat::ExfatVolume,
) {
    let dir = volume.root().join("names");
    std::fs::create_dir(&dir).unwrap();
    let side = HostSide::new(&TestHost, Typed::none());
    let measured = measured_folding(&dir);

    assert!(measured.case, "exFAT finds a name by its other case");
    assert_eq!(name_folding(&side, &dir).unwrap(), measured);
}

/// A probe that fails names the directory it was for.
#[skuld::test]
fn a_failed_probe_names_the_directory_it_was_for(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let looped = home.join("loop");
    symlink(&looped, &looped);
    let dir = looped.join("x");

    let error = name_folding(&side, &dir).unwrap_err();
    assert!(
        error.message().starts_with(&format!(
            "cannot test which names the host directory {} takes for one: cannot look up {}: ",
            dir.display(),
            dir.display()
        )),
        "{error}"
    );
}

/// A step done in a test directory fails with its own error; a failed removal of the directory after it is the error
/// where the step succeeded, and is named after the step's where both failed.
#[skuld::test]
fn a_failed_removal_of_a_test_directory_is_reported_with_any_failure_before_it() {
    let step = || Error::new(ErrorKind::Io, "cannot inspect x");
    let removal = || Error::new(ErrorKind::Io, "cannot remove y");

    assert_eq!(with_removal(Ok(7), Ok(())).unwrap(), 7);
    assert_eq!(
        with_removal(Err::<u8, _>(step()), Ok(())).unwrap_err().message(),
        "cannot inspect x"
    );
    assert_eq!(
        with_removal(Ok(7), Err(removal())).unwrap_err().message(),
        "cannot remove y"
    );
    assert_eq!(
        with_removal(Err::<u8, _>(step()), Err(removal()))
            .unwrap_err()
            .message(),
        "cannot inspect x; removing the test directory failed as well (io: cannot remove y)"
    );
}
