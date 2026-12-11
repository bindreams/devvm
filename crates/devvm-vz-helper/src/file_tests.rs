use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::file::{CreateError, create_new};

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A directory flush that succeeds: what it makes durable is the host's, which a test cannot observe.
fn synced(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[skuld::test]
fn a_new_file_is_written_whole_and_nothing_else_is_left_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    create_new(&dir.path().join("hw.json"), b"{}", File::sync_all, synced).unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"{}");
    assert_eq!(names(dir.path()), ["hw.json"]);
}

#[skuld::test]
fn a_file_that_exists_is_refused_kept_and_nothing_is_left_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hw.json"), "old").unwrap();
    let error = create_new(&dir.path().join("hw.json"), b"new", File::sync_all, synced).unwrap_err();
    assert!(
        matches!(&error, CreateError::Io(e) if e.kind() == ErrorKind::AlreadyExists),
        "{error}"
    );
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["hw.json"]);
}

/// Another writer's file beside the target, under the name a fixed staging name would take.
#[skuld::test]
fn another_writers_file_beside_the_target_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hw.json.new"), "theirs").unwrap();
    create_new(&dir.path().join("hw.json"), b"mine", File::sync_all, synced).unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"mine");
    assert_eq!(std::fs::read(dir.path().join("hw.json.new")).unwrap(), b"theirs");
}

#[skuld::test]
fn a_file_whose_directory_cannot_be_flushed_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let error = create_new(&dir.path().join("hw.json"), b"{}", File::sync_all, |_| {
        Err(std::io::Error::other("flush failed"))
    })
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Io(e) if e.to_string() == "flush failed"),
        "{error}"
    );
    assert!(names(dir.path()).is_empty());
}

#[skuld::test]
fn a_file_that_cannot_be_flushed_or_removed_is_named_left_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hw.json");
    let error = create_new(&path, b"{}", File::sync_all, |_| {
        // Removing a file fails where a directory stands in its place.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        Err(std::io::Error::other("flush failed"))
    })
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Left { sync, .. } if sync.to_string() == "flush failed"),
        "{error}"
    );
}

/// The file being written beside the target: the only one in `dir` until it is moved into place.
fn staged_in(dir: &Path) -> PathBuf {
    let [name] = names(dir).try_into().expect("one file is staged");
    dir.join(name)
}

#[skuld::test]
fn a_file_that_cannot_be_flushed_before_it_is_moved_into_place_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let error = create_new(
        &dir.path().join("hw.json"),
        b"{}",
        |_| Err(std::io::Error::other("flush failed")),
        synced,
    )
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Io(e) if e.to_string() == "flush failed"),
        "{error}"
    );
    assert!(names(dir.path()).is_empty());
}

#[skuld::test]
fn a_staged_file_that_cannot_be_removed_is_named_left_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut staged = PathBuf::new();
    let error = create_new(
        &dir.path().join("hw.json"),
        b"{}",
        |_| {
            staged = staged_in(dir.path());
            // Removing a file fails where a directory stands in its place.
            std::fs::remove_file(&staged).unwrap();
            std::fs::create_dir(&staged).unwrap();
            Err(std::io::Error::other("flush failed"))
        },
        synced,
    )
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Staged { error, staged: left, .. }
            if error.to_string() == "flush failed" && *left == staged),
        "{error}"
    );
}

#[skuld::test]
fn a_staged_file_already_gone_is_not_named_left() {
    let dir = tempfile::tempdir().unwrap();
    let error = create_new(
        &dir.path().join("hw.json"),
        b"{}",
        |_| {
            std::fs::remove_file(staged_in(dir.path())).unwrap();
            Err(std::io::Error::other("flush failed"))
        },
        synced,
    )
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Io(e) if e.to_string() == "flush failed"),
        "{error}"
    );
}

#[skuld::test]
fn a_file_already_gone_when_its_directory_cannot_be_flushed_is_not_named_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hw.json");
    let error = create_new(&path, b"{}", File::sync_all, |_| {
        std::fs::remove_file(&path).unwrap();
        Err(std::io::Error::other("flush failed"))
    })
    .unwrap_err();
    assert!(
        matches!(&error, CreateError::Io(e) if e.to_string() == "flush failed"),
        "{error}"
    );
}
