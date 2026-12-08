use std::io::ErrorKind;
use std::path::Path;

use crate::file::create_new;

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[skuld::test]
fn a_new_file_is_written_whole_and_nothing_else_is_left_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    create_new(&dir.path().join("hw.json"), b"{}").unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"{}");
    assert_eq!(names(dir.path()), ["hw.json"]);
}

#[skuld::test]
fn a_file_that_exists_is_refused_kept_and_nothing_is_left_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hw.json"), "old").unwrap();
    let error = create_new(&dir.path().join("hw.json"), b"new").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["hw.json"]);
}

/// Another writer's file beside the target, under the name a fixed staging name would take.
#[skuld::test]
fn another_writers_file_beside_the_target_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hw.json.new"), "theirs").unwrap();
    create_new(&dir.path().join("hw.json"), b"mine").unwrap();
    assert_eq!(std::fs::read(dir.path().join("hw.json")).unwrap(), b"mine");
    assert_eq!(std::fs::read(dir.path().join("hw.json.new")).unwrap(), b"theirs");
}
