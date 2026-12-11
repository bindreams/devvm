use std::io::ErrorKind;
use std::path::Path;

use crate::file::{CreateError, create_new, discard};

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
    create_new(&dir.path().join("hw.json"), b"{}", synced).unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"{}");
    assert_eq!(names(dir.path()), ["hw.json"]);
}

#[skuld::test]
fn a_file_that_exists_is_refused_kept_and_nothing_is_left_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hw.json"), "old").unwrap();
    let error = create_new(&dir.path().join("hw.json"), b"new", synced).unwrap_err();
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
    create_new(&dir.path().join("hw.json"), b"mine", synced).unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"mine");
    assert_eq!(std::fs::read(dir.path().join("hw.json.new")).unwrap(), b"theirs");
}

#[skuld::test]
fn a_file_whose_directory_cannot_be_flushed_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let error = create_new(&dir.path().join("hw.json"), b"{}", |_| {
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
    let error = create_new(&path, b"{}", |_| {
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

#[skuld::test]
fn a_staged_file_that_cannot_be_removed_is_named_left_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
    let staged_path = staged.to_path_buf();
    // Removing a file fails where a directory stands in its place.
    std::fs::remove_file(&staged_path).unwrap();
    std::fs::create_dir(&staged_path).unwrap();

    let error = discard(staged, std::io::Error::other("write failed"));
    assert!(
        matches!(&error, CreateError::Staged { error, staged, .. }
            if error.to_string() == "write failed" && *staged == staged_path),
        "{error}"
    );
    assert!(staged_path.is_dir(), "the leftover the error names is gone");
}

#[skuld::test]
fn a_staged_file_is_removed_and_the_error_says_nothing_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();

    let error = discard(staged, std::io::Error::other("write failed"));
    assert!(
        matches!(&error, CreateError::Io(e) if e.to_string() == "write failed"),
        "{error}"
    );
    assert!(names(dir.path()).is_empty());
}
