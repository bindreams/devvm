use std::io::Read;
use std::path::Path;

use super::{
    Entry, failed, look_failed, nearest_existing, nearest_existing_dir, refused_as_link, symlink_metadata_if_present,
};
use crate::host::current;
use crate::test_groups::{Group, symlinks};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::symlink::symlink;

fn open(root: &Path, rel: &str) -> Entry {
    current()
        .open_entry(root, rel)
        .unwrap_or_else(|e| panic!("open_entry({rel}): {e}"))
}

#[skuld::test]
fn a_regular_file_comes_back_open_with_its_bytes(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir(home.join("dir")).unwrap();
    std::fs::write(home.join("dir").join("f.txt"), b"the bytes").unwrap();
    let Entry::File(mut file) = open(home, "dir/f.txt") else {
        panic!("a regular file is a File");
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"the bytes");
    assert_eq!(file.metadata().unwrap().len(), 9);
}

#[skuld::test]
fn a_directory_is_a_directory(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir_all(home.join("a").join("b")).unwrap();
    assert!(matches!(open(home, "a/b"), Entry::Directory));
}

#[skuld::test]
fn what_is_not_there_is_absent_whichever_component_is_missing(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir(home.join("dir")).unwrap();
    std::fs::write(home.join("file"), b"x").unwrap();
    for rel in [
        "gone",
        "dir/gone",
        "gone/deeper/still",
        "file/below",
        "file/below/deeper",
    ] {
        assert!(matches!(open(home, rel), Entry::Absent), "{rel}");
    }
}

#[skuld::test]
fn a_symlink_at_the_end_is_a_symlink_and_is_not_followed(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    std::fs::write(home.join("target.txt"), b"x").unwrap();
    std::fs::create_dir(home.join("target_dir")).unwrap();
    symlink(&home.join("target.txt"), &home.join("to_file"));
    symlink(&home.join("target_dir"), &home.join("to_dir"));
    symlink(&home.join("nowhere"), &home.join("dangling"));
    for rel in ["to_file", "to_dir", "dangling"] {
        assert!(matches!(open(home, rel), Entry::Symlink), "{rel}");
    }
}

#[skuld::test]
fn a_root_that_is_itself_a_symlink_is_followed(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let real = home.join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("f.txt"), b"x").unwrap();
    symlink(&real, &home.join("link"));
    assert!(matches!(open(&home.join("link"), "f.txt"), Entry::File(_)));
}

#[skuld::test]
fn a_name_that_is_not_there_is_none_and_one_that_is_there_is_some(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("file"), b"x").unwrap();

    assert!(symlink_metadata_if_present(&home.join("file")).unwrap().is_some());
    assert!(symlink_metadata_if_present(&home.join("gone")).unwrap().is_none());
    assert!(
        symlink_metadata_if_present(&home.join("file").join("below"))
            .unwrap()
            .is_none()
    );
}

/// A lookup that fails for another reason than absence says so: it is not an absent name.
#[skuld::test]
fn a_lookup_that_fails_for_another_reason_is_the_error(#[fixture(unicode_home)] home: &Path) {
    let error = symlink_metadata_if_present(&home.join("a\0b")).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[skuld::test]
fn a_failed_look_says_so_and_keeps_the_original_error_with_its_os_code() {
    let original = std::io::Error::from_raw_os_error(5);
    let (kind, text) = (original.kind(), original.to_string());

    let error = look_failed(Path::new("/x/y"), original);

    assert_eq!(error.kind(), kind);
    assert_eq!(error.to_string(), format!("cannot look at /x/y: {text}"));
    let source = std::error::Error::source(error.get_ref().expect("the look is the error's payload"))
        .and_then(|s| s.downcast_ref::<std::io::Error>())
        .expect("the original is the source");
    assert_eq!(source.raw_os_error(), Some(5));
}

#[skuld::test]
fn a_failure_with_context_keeps_the_kind_the_source_and_its_os_code() {
    let original = std::io::Error::from_raw_os_error(5);
    let (kind, text) = (original.kind(), original.to_string());

    let error = failed(format_args!("cannot write {}", "/x/y"), original);

    assert_eq!(error.kind(), kind);
    assert_eq!(error.to_string(), format!("cannot write /x/y: {text}"));
    let source = std::error::Error::source(error.get_ref().expect("the context is the error's payload"))
        .and_then(|s| s.downcast_ref::<std::io::Error>())
        .expect("the original is the source");
    assert_eq!(source.raw_os_error(), Some(5));
}

#[skuld::test]
fn a_link_is_looked_at_not_followed(#[fixture(unicode_home)] home: &Path, #[fixture(symlinks)] _group: &Group) {
    symlink(&home.join("nowhere"), &home.join("dangling"));

    let meta = symlink_metadata_if_present(&home.join("dangling")).unwrap().unwrap();

    assert!(meta.file_type().is_symlink());
}

/// Whatever error a system gives an open that refuses a link (`ELOOP`, `EMLINK`, `EFTYPE`, or another, and Linux's
/// `ENOTDIR` for one that asks for a directory), a link at the name is "is a link".
#[skuld::test]
fn a_failed_open_of_a_link_is_a_link_whatever_the_error(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    std::fs::write(home.join("target"), b"x").unwrap();
    symlink(&home.join("target"), &home.join("link"));

    let errors = [40, 31, 79, 13].map(std::io::Error::from_raw_os_error);
    for e in errors.into_iter().chain([std::io::ErrorKind::NotADirectory.into()]) {
        let said = e.to_string();
        let error = refused_as_link(&home.join("link"), e);
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{said}: {error}");
        assert!(error.to_string().ends_with("is a link"), "{said}: {error}");
    }
}

#[skuld::test]
fn a_failed_open_of_what_is_not_a_link_is_the_error_it_was(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("file"), b"x").unwrap();

    for name in ["file", "gone"] {
        let error = refused_as_link(&home.join(name), std::io::Error::from_raw_os_error(5));
        assert_eq!(error.raw_os_error(), Some(5), "{name}: {error}");
    }
}

/// A failure that says the name is absent is not looked behind.
#[skuld::test]
fn a_failed_open_that_says_the_name_is_absent_is_the_error_it_was(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    symlink(&home.join("nowhere"), &home.join("dangling"));

    let error = refused_as_link(&home.join("dangling"), std::io::ErrorKind::NotFound.into());

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
}

#[skuld::test]
fn the_nearest_existing_path_is_the_path_itself_when_it_exists(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir(home.join("dir")).unwrap();
    assert_eq!(nearest_existing(&home.join("dir")).unwrap().0, home.join("dir"));
}

#[skuld::test]
fn the_nearest_existing_path_skips_every_missing_component(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir(home.join("dir")).unwrap();
    let missing = home.join("dir").join("a").join("b").join("c");
    assert_eq!(nearest_existing(&missing).unwrap().0, home.join("dir"));
}

#[skuld::test]
fn below_a_file_the_nearest_existing_path_is_the_file(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("file"), b"x").unwrap();
    assert_eq!(
        nearest_existing(&home.join("file").join("x")).unwrap().0,
        home.join("file")
    );
}

#[skuld::test]
fn the_nearest_existing_directory_is_found_below_a_directory(#[fixture(unicode_home)] home: &Path) {
    std::fs::create_dir(home.join("dir")).unwrap();
    let missing = home.join("dir").join("a").join("b");
    assert_eq!(nearest_existing_dir(&missing).unwrap(), home.join("dir"));
}

#[skuld::test]
fn a_file_in_the_way_fails_the_nearest_existing_directory_naming_the_file(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("file"), b"x").unwrap();
    for path in [home.join("file"), home.join("file").join("a").join("b")] {
        let error = nearest_existing_dir(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory, "{}", path.display());
        let text = error.to_string();
        assert!(text.contains(&home.join("file").display().to_string()), "{text}");
        assert!(text.contains("is not a directory"), "{text}");
    }
}

#[skuld::test]
fn a_link_to_a_directory_is_a_directory_and_a_link_to_a_file_is_not(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    std::fs::create_dir(home.join("real")).unwrap();
    std::fs::write(home.join("file"), b"x").unwrap();
    symlink(&home.join("real"), &home.join("to_dir"));
    symlink(&home.join("file"), &home.join("to_file"));

    assert_eq!(
        nearest_existing_dir(&home.join("to_dir").join("new")).unwrap(),
        home.join("to_dir")
    );
    let error = nearest_existing_dir(&home.join("to_file").join("new")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
}
