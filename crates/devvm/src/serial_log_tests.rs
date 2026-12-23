use std::io::Write;
use std::path::Path;

use super::LogFollower;
use crate::test_support::fixtures::unicode_home;

/// Appends `bytes` to the log at `path`, as QEMU does.
pub(crate) fn append(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[skuld::test]
fn log_follower_returns_each_finished_line_once_and_keeps_the_unfinished_one(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let mut follower = LogFollower::new(&log, 0);

    append(&log, b"one\r\ntw");
    assert_eq!(follower.finished_lines().unwrap(), b"one\r\n");
    assert_eq!(follower.unfinished(), b"tw");
    append(&log, b"o");
    assert_eq!(follower.finished_lines().unwrap(), b"");
    assert_eq!(follower.unfinished(), b"two");
    append(&log, b"\rthree");
    assert_eq!(follower.finished_lines().unwrap(), b"two\r");
    assert_eq!(follower.take_unfinished(), b"three");
    assert_eq!(follower.finished_lines().unwrap(), b"");
    assert_eq!(follower.unfinished(), b"");
}

#[skuld::test]
fn log_follower_reads_nothing_before_the_byte_it_starts_at(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    append(&log, b"old\n");
    let mut follower = LogFollower::new(&log, 4);

    assert_eq!(follower.finished_lines().unwrap(), b"");
    append(&log, b"new\n");
    assert_eq!(follower.finished_lines().unwrap(), b"new\n");
}

#[skuld::test]
fn log_follower_of_a_missing_file_is_empty_and_reads_it_from_its_start_once_it_exists(
    #[fixture(unicode_home)] home: &Path,
) {
    let log = home.join("serial.log");
    let mut follower = LogFollower::new(&log, 0);

    assert_eq!(follower.finished_lines().unwrap(), b"");
    append(&log, b"one\n");
    assert_eq!(follower.finished_lines().unwrap(), b"one\n");
}

#[skuld::test]
fn log_follower_of_a_log_that_cannot_be_read_is_an_error(#[fixture(unicode_home)] home: &Path) {
    // A directory where the log should be: opening or reading it fails on every host.
    LogFollower::new(home, 0).finished_lines().unwrap_err();
}
