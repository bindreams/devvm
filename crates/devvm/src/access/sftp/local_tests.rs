use std::path::{Path, PathBuf};

use super::super::typed::Typed;
use super::{HostSide, finish_file, joined, lexically_normal, replace, without_trailing_separator};
use crate::access::sftp::copy::{CopySide, create_dir};
use crate::access::sftp::plan::{Beyond, ModeChange, Present};
use crate::host::ChangeDirModeError;
use crate::test_groups::{Group, symlinks};
use crate::test_support::fixtures::{non_unicode_name, unicode_home};
use crate::test_support::host::{RecordingHost, TestHost};
use crate::test_support::symlink::symlink;

/// The text of `path` as written: `Path` equality ignores a trailing separator, so only the text can tell `C:\` from
/// `C:`.
fn text(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

/// A root is a directory: stripping its separator would name the drive's current directory (`C:`) or the volume device
/// (`\\?\C:`).
#[cfg(windows)]
#[skuld::test]
fn a_drive_root_keeps_its_separator() {
    for root in [r"C:\", r"D:\", "C:/", r"\\?\C:\", r"\\?\UNC\server\share\"] {
        let kept = without_trailing_separator(Path::new(root));
        assert_eq!(text(&kept), root, "{root}");
        assert!(kept.has_root(), "{root}");
    }
    // A UNC prefix has an implicit root, so the share without its separator is still the share's root.
    let share = without_trailing_separator(Path::new(r"\\server\share\"));
    assert_eq!(text(&share), r"\\server\share");
    assert!(share.has_root());
    assert_eq!(
        text(&without_trailing_separator(Path::new(r"C:\")).join("f.txt")),
        r"C:\f.txt"
    );
}

#[skuld::test]
fn a_trailing_separator_is_dropped_from_anything_but_a_root() {
    assert_eq!(text(&without_trailing_separator(Path::new("/"))), "/");
    assert_eq!(text(&without_trailing_separator(Path::new("a/b/"))), "a/b");
    assert_eq!(text(&without_trailing_separator(Path::new("a/b"))), "a/b");
    #[cfg(windows)]
    {
        assert_eq!(text(&without_trailing_separator(Path::new(r"C:\work\"))), r"C:\work");
        assert_eq!(text(&without_trailing_separator(Path::new("C:work/"))), "C:work");
    }
}

/// The path is trimmed as the bytes it is, not as the text it lossily reads as: a name that is not Unicode stays the
/// name the user typed.
#[skuld::test]
fn a_trailing_separator_is_dropped_from_a_name_that_is_not_unicode() {
    let name = non_unicode_name();
    for separator in ["/", "//", std::path::MAIN_SEPARATOR_STR] {
        let mut typed = name.clone();
        typed.push(separator);
        assert_eq!(
            without_trailing_separator(Path::new(&typed)).as_os_str(),
            name.as_os_str(),
            "{separator}"
        );

        let mut nested = std::ffi::OsString::from("a/");
        nested.push(&name);
        let expected = nested.clone();
        nested.push(separator);
        assert_eq!(
            without_trailing_separator(Path::new(&nested)).as_os_str(),
            expected.as_os_str(),
            "a/{separator}"
        );
    }
}

/// A root made of non-Unicode text is still a root: only the separators after it go, or none.
#[cfg(windows)]
#[skuld::test]
fn a_root_that_is_not_unicode_is_trimmed_like_any_other() {
    let mut share_path = std::ffi::OsString::from(r"\\server-");
    share_path.push(non_unicode_name());
    share_path.push(r"\share");
    let mut typed = share_path.clone();
    typed.push(r"\");
    assert_eq!(
        without_trailing_separator(Path::new(&typed)).as_os_str(),
        share_path.as_os_str()
    );
    assert!(without_trailing_separator(Path::new(&typed)).has_root());
}

#[skuld::test]
fn dot_and_dotdot_segments_are_resolved_by_name_without_touching_the_disk() {
    let sep = std::path::MAIN_SEPARATOR;
    let at = |path: &str| path.replace('/', &sep.to_string());
    for (given, want) in [
        ("new/.", "new"),
        ("./new", "new"),
        ("a/./b", "a/b"),
        ("a/../b", "b"),
        ("a/b/../../c", "c"),
        ("a/..", "."),
        (".", "."),
        ("..", ".."),
        ("../a", "../a"),
        ("a/../../b", "../b"),
    ] {
        assert_eq!(text(&lexically_normal(Path::new(&at(given)))), at(want), "{given}");
    }
}

/// `a:b` is a name here, but `PathBuf::push` would read it as a drive.
#[cfg(windows)]
#[skuld::test]
fn a_name_that_looks_like_a_drive_stays_a_name() {
    for (given, want) in [
        (r"x\a:b", r"x\a:b"),
        (r"x\y\..\a:b", r"x\a:b"),
        (r"C:\x\a:b\.", r"C:\x\a:b"),
    ] {
        assert_eq!(text(&lexically_normal(Path::new(given))), want, "{given}");
    }
}

/// The prefixes of a destination are the path read piece by piece, whatever a name looks like: `PathBuf::push` would
/// read `c:b` as a drive and drop what came before it, and the destination check would then look at the wrong path.
#[cfg(windows)]
#[skuld::test]
fn the_prefixes_of_a_destination_keep_a_drive_like_name_a_name() {
    let side = HostSide::new(&TestHost, Typed::none());
    for (given, want) in [
        (r"out\c:b", vec![r"out", r"out\c:b"]),
        (r"out\c:b\y", vec![r"out", r"out\c:b", r"out\c:b\y"]),
        (r"C:\out\d:b", vec![r"C:", r"C:\", r"C:\out", r"C:\out\d:b"]),
        (
            r"\\?\C:\out\d:b",
            vec![r"\\?\C:", r"\\?\C:\", r"\\?\C:\out", r"\\?\C:\out\d:b"],
        ),
        (
            r"\\server\share\out\d:b",
            vec![
                r"\\server\share",
                r"\\server\share\",
                r"\\server\share\out",
                r"\\server\share\out\d:b",
            ],
        ),
        (r"..\c:b", vec![r"..", r"..\c:b"]),
        (r".\c:b", vec![r".", r".\c:b"]),
        (r"C:b", vec![r"C:", r"C:b"]),
    ] {
        let chain = side.chain(&PathBuf::from(given));
        let got: Vec<String> = chain.iter().map(|(_, path)| text(path)).collect();
        assert_eq!(got, want, "{given}");
    }
}

/// A name joined to a base is that name under the base, on every host: it is never read as a drive or a root.
#[skuld::test]
fn a_name_joined_to_a_base_stays_under_it() {
    let sep = std::path::MAIN_SEPARATOR;
    let at = |path: &str| path.replace('/', &sep.to_string());
    for (base, name, want) in [
        ("out", "f", "out/f"),
        ("out/", "f", "out/f"),
        ("", "f", "f"),
        (".", "f", "./f"),
        ("..", "f", "../f"),
        ("a/b", "c", "a/b/c"),
    ] {
        assert_eq!(
            text(&joined(Path::new(&at(base)), name.as_ref())),
            at(want),
            "{base} + {name}"
        );
    }
    let side = HostSide::new(&TestHost, Typed::none());
    assert_eq!(text(&side.join(&PathBuf::from(at("out")), "x")), at("out/x"));
}

/// The same on Windows, where a name can look like a drive or a root.
#[cfg(windows)]
#[skuld::test]
fn a_drive_like_name_joined_to_a_base_stays_under_it() {
    for (base, name, want) in [
        ("out", "c:b", r"out\c:b"),
        (r"out\", "c:b", r"out\c:b"),
        (r"C:\", "d:b", r"C:\d:b"),
        ("C:", "b", "C:b"),
        (r"\\?\C:\", "d:b", r"\\?\C:\d:b"),
        (r"\\server\share\", "d:b", r"\\server\share\d:b"),
        ("", "c:b", "c:b"),
    ] {
        assert_eq!(text(&joined(Path::new(base), name.as_ref())), want, "{base} + {name}");
    }
}

#[cfg(windows)]
#[skuld::test]
fn dotdot_stops_at_the_root_of_a_drive() {
    for (given, want) in [
        (r"C:\a\..\b", r"C:\b"),
        (r"C:\..", r"C:\"),
        (r"C:\a\.", r"C:\a"),
        (r"\\server\share\a\..\..", r"\\server\share\"),
    ] {
        assert_eq!(text(&lexically_normal(Path::new(given))), want, "{given}");
    }
}

#[cfg(unix)]
#[skuld::test]
fn dotdot_stops_at_the_root() {
    assert_eq!(text(&lexically_normal(Path::new("/.."))), "/");
    assert_eq!(text(&lexically_normal(Path::new("/a/../.."))), "/");
}

#[skuld::test]
fn create_dir_says_whether_it_made_the_directory(#[fixture(unicode_home)] home: &Path) {
    let side = HostSide::new(&TestHost, Typed::none());
    let deep = home.join("a").join("b").join("c");
    assert!(create_dir(&side, &deep, None).unwrap(), "made, with its parents");
    assert!(deep.is_dir());
    assert!(!create_dir(&side, &deep, None).unwrap(), "it was already there");
    assert!(
        !create_dir(&side, &deep.parent().unwrap().to_path_buf(), None).unwrap(),
        "so was its parent"
    );
}

/// Creating a Windows drive root fails with access denied, not already exists, so a file copied to `C:\` met an error.
#[skuld::test]
fn create_dir_on_an_existing_root_finds_it_there(#[fixture(unicode_home)] home: &Path) {
    let side = HostSide::new(&TestHost, Typed::none());
    let root = home.ancestors().last().unwrap().to_path_buf();
    assert!(root.parent().is_none(), "{} is a root", root.display());
    assert!(!create_dir(&side, &root, None).unwrap(), "{}", root.display());
}

#[skuld::test]
fn create_dir_does_not_follow_a_link_that_is_in_the_way(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let real = home.join("real");
    std::fs::create_dir(&real).unwrap();
    let link = home.join("link");
    symlink(&real, &link);
    assert!(
        !create_dir(&side, &link, None).unwrap(),
        "something is there, so the copy made nothing"
    );
    assert!(
        std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
        "the link is untouched"
    );
}

#[skuld::test]
fn create_dir_refuses_a_file_in_the_way(#[fixture(unicode_home)] home: &Path) {
    let side = HostSide::new(&TestHost, Typed::none());
    let file = home.join("file");
    std::fs::write(&file, "x").unwrap();
    assert!(create_dir(&side, &file, None).is_err());
    assert!(create_dir(&side, &file.join("below"), None).is_err());
}

/// Only a missing parent makes a refusal to make a directory one that making the parents may cure: a parent that is
/// there and not writable to the user fails it at once, naming that parent.
#[cfg(unix)]
#[skuld::test]
fn a_host_directory_refused_for_a_reason_other_than_a_missing_parent_fails_at_once(
    #[fixture(unicode_home)] home: &Path,
) {
    use crate::access::sftp::copy::MakeDirOutcome;
    use crate::test_support::file_mode;
    use crate::test_support::root::refuse_root;

    refuse_root("directory modes do not bind root");
    let side = HostSide::new(&TestHost, Typed::none());
    let ro = home.join("ro");
    std::fs::create_dir(&ro).unwrap();
    file_mode::set_mode(&ro, 0o555);
    let made = side.make_dir(&ro.join("x"), None);
    file_mode::set_mode(&ro, 0o755);
    match made {
        Err(error) => assert!(
            error
                .message()
                .starts_with(&format!("the host directory {} is not writable to you", ro.display())),
            "{error}"
        ),
        Ok(outcome) => panic!("{outcome:?}"),
    }
    assert!(matches!(
        side.make_dir(&home.join("missing").join("x"), None),
        Ok(MakeDirOutcome::Refused(_))
    ));
}

/// A path below a file is not there, as it is to the rest of devvm ([`crate::host::is_absent`]), and a link to one
/// leads to no directory.
#[skuld::test]
fn a_path_below_a_file_is_not_there_and_a_link_to_one_leads_to_no_directory(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let below = home.join("file").join("below");
    std::fs::write(home.join("file"), "x").unwrap();
    let link = home.join("link");
    symlink(&below, &link);

    assert_eq!(side.present(&below, false).unwrap(), Present::Nothing);
    assert_eq!(side.present(&link, true).unwrap(), Present::Link(Beyond::NotDir));
}

/// A directory to be made where a link loop is fails for the loop, not as a file in the way.
#[skuld::test]
fn a_directory_to_be_made_at_a_link_loop_fails_for_the_loop(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let looped = home.join("loop");
    symlink(&looped, &looped);

    let error = side.make_dir(&looped, None).unwrap_err();
    assert!(
        error.message().starts_with(&format!(
            "cannot inspect where the symlink leads at {}: ",
            looped.display()
        )),
        "{error}"
    );
}

/// A umask without the owner write bit, or an ACL that lets the user create but not write, leaves the downloaded file
/// unopenable for write.
#[skuld::test]
fn the_time_is_set_on_a_temporary_that_cannot_be_opened_for_write(#[fixture(unicode_home)] home: &Path) {
    let (temp, target) = (home.join("partial"), home.join("tool"));
    std::fs::write(&temp, "new").unwrap();
    let mut permissions = std::fs::metadata(&temp).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&temp, permissions).unwrap();
    finish_file(
        &temp,
        &target,
        Some(1_000_000_000),
        &HostSide::new(&TestHost, Typed::none()),
    )
    .unwrap();
    let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
    assert_eq!(
        modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        1_000_000_000
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
}

#[skuld::test]
fn a_file_whose_time_cannot_be_set_never_replaces_the_target(#[fixture(unicode_home)] home: &Path) {
    let host = RecordingHost::new();
    host.fail_set_mtime();
    let (temp, target) = (home.join("partial"), home.join("tool"));
    std::fs::write(&temp, "new").unwrap();
    std::fs::write(&target, "old").unwrap();
    let error = finish_file(
        &temp,
        &target,
        Some(1_000_000_000),
        &HostSide::new(&host, Typed::none()),
    )
    .unwrap_err();
    assert!(error.message().contains("cannot set the time of"), "{error}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert!(!temp.exists(), "the temporary file is removed");
}

#[skuld::test]
fn a_move_whose_cleanup_fails_too_names_both(#[fixture(unicode_home)] home: &Path) {
    // A directory cannot be moved over a directory that holds something, and `remove_file` cannot remove it.
    let (temp, target) = (home.join("partial"), home.join("tool"));
    std::fs::create_dir(&temp).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("held"), "old").unwrap();
    let error = replace(&HostSide::new(&TestHost, Typed::none()), &temp, &target).unwrap_err();
    let text = error.message();
    assert!(text.contains("cannot move the copy into place"), "{text}");
    assert!(
        text.contains("cleaning up failed") && text.contains("partial"),
        "{text}"
    );
    assert!(temp.is_dir(), "it was left, and the error says so");
}

/// Windows removes a symlink to a directory as a directory, which `remove_file` cannot do; the cleanup of a temporary
/// link must not leave it behind.
#[skuld::test]
fn a_move_that_fails_removes_a_temporary_that_is_a_link_to_a_directory(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let (aim, temp, target) = (home.join("aim"), home.join("partial"), home.join("tool"));
    std::fs::create_dir(&aim).unwrap();
    symlink(&aim, &temp);
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("held"), "old").unwrap();
    let error = replace(&HostSide::new(&TestHost, Typed::none()), &temp, &target).unwrap_err();
    assert!(error.message().contains("cannot move the copy into place"), "{error}");
    assert!(
        !error.message().contains("cleaning up failed"),
        "the temporary was removed: {error}"
    );
    assert!(std::fs::symlink_metadata(&temp).is_err(), "the temporary link is gone");
    assert!(aim.is_dir(), "what the link led to stays");
}

/// A path that ends in a name is in the directory before it, a relative name in `.`; a root, `.` and a path that ends
/// in `..` have no parent their names tell.
#[skuld::test]
fn the_host_parent_of_a_path_is_what_its_names_tell() {
    let side = HostSide::new(&TestHost, Typed::none());
    let root = std::env::current_dir().unwrap().ancestors().last().unwrap().to_owned();
    let sep = std::path::MAIN_SEPARATOR;
    for (path, parent) in [
        (format!("a{sep}b"), Some(PathBuf::from("a"))),
        ("a".to_owned(), Some(PathBuf::from("."))),
        (format!("..{sep}a"), Some(PathBuf::from(".."))),
        (root.join("a").display().to_string(), Some(root.clone())),
        (root.display().to_string(), None),
        (".".to_owned(), None),
        ("..".to_owned(), None),
        (format!("..{sep}.."), None),
        (format!("a{sep}.."), None),
    ] {
        assert_eq!(side.parent(&PathBuf::from(&path)), parent, "{path}");
    }
}

#[skuld::test]
fn a_source_name_that_is_not_unicode_is_said_to_be_so_and_a_path_without_a_name_is_said_to_have_none() {
    let side = HostSide::new(&TestHost, Typed::none());
    let bad = Path::new("dir").join(non_unicode_name());
    let error = side.file_name(&bad).unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Usage, "{error}");
    assert!(error.message().contains("not valid Unicode"), "{error}");
    assert!(!error.message().contains("no usable file name"), "{error}");

    let error = side.file_name(&PathBuf::from("..")).unwrap_err();
    assert!(error.message().contains("no usable file name"), "{error}");
}

/// A refusal to make something below a path that cannot be looked at (here a link loop) keeps its own error: which
/// directory is not writable is not known.
#[skuld::test]
fn a_refusal_below_a_path_that_cannot_be_looked_at_keeps_its_own_error(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let side = HostSide::new(&TestHost, Typed::none());
    let looped = home.join("loop");
    symlink(&looped, &looped);
    let path = looped.join("x");
    let refusal = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let error = side.create_error("cannot create", &path, refusal);
    let said = format!("cannot create {}: ", path.display());
    assert!(error.message().starts_with(&said), "{error}");
    assert!(!error.message().contains("not writable"), "{error}");
}

/// Only a directory the host cannot open is one its owner cannot read; a mode it cannot set (`EPERM` on a file system
/// that keeps none) is said with the host's own error.
#[skuld::test]
fn a_directory_mode_the_host_cannot_set_is_said_with_its_error(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("d");
    std::fs::create_dir(&dir).unwrap();
    let refusal = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "the test refused it");
    for (failure, said) in [
        (
            ChangeDirModeError::Open(refusal()),
            format!(
                "cannot set the mode of the directory {}: its owner cannot read it: the test refused it",
                dir.display()
            ),
        ),
        (
            ChangeDirModeError::Change(refusal()),
            format!(
                "cannot set the mode of the directory {}: the test refused it",
                dir.display()
            ),
        ),
    ] {
        let host = RecordingHost::new();
        host.answer_change_dir_mode(Err(failure));
        let side = HostSide::new(&host, Typed::none());
        let error = side.change_dir_mode(&dir, ModeChange::To(0o500)).unwrap_err();
        assert_eq!(error.message(), said);
    }
}
