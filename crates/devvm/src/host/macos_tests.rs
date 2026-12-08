use std::path::Path;

use super::{clone_error, hvf, ignores_case, major_minor};
use crate::Arch;
use crate::host::names::NameFolding;
use crate::host::{Accel, current};
use crate::test_groups::Group;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::helper;

#[skuld::test]
fn accelerator_on_this_mac_is_hvf_for_arm64(#[fixture(hvf)] _group: &Group) {
    assert_eq!(current().accelerator(Arch::Arm64).unwrap(), Accel::Hvf);
}

#[skuld::test]
fn an_amd64_guest_on_a_mac_is_emulated() {
    assert_eq!(current().accelerator(Arch::Amd64).unwrap(), Accel::Tcg);
}

#[skuld::test]
fn hvf_needs_the_macs_hypervisor_support() {
    assert_eq!(hvf(Ok(true)).unwrap(), Accel::Hvf);
    assert_eq!(
        hvf(Ok(false)).unwrap_err().missing,
        "this Mac has no Hypervisor.framework support (kern.hv_support is 0)"
    );
    let unread = hvf(Err(std::io::Error::from_raw_os_error(libc::ENOENT)))
        .unwrap_err()
        .missing;
    assert!(unread.starts_with("cannot read kern.hv_support: "), "{unread}");
}

/// The detached child leads a session of its own, and cosca contains it as the detach says it must: by the fd marker.
#[skuld::test]
fn a_detached_command_leads_a_session_of_its_own_contained_by_the_fd_marker() {
    let mut cmd = helper::cosca_command("sleeper", &[]);
    cmd.contain();
    cmd.stdin(cosca::Stdio::pipe_in()).unwrap();
    let required = current().detach(&mut cmd).unwrap();
    let mut child = cmd.spawn().unwrap();
    let pid = libc::pid_t::try_from(child.pid()).unwrap();

    // SAFETY: `getsid` reads a process attribute.
    let (theirs, ours) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
    assert_eq!(theirs, pid, "the detached child leads its own session");
    assert_ne!(theirs, ours);
    assert_eq!(required, Some(cosca::Containment::FdMarker));
    assert_eq!(child.containment(), cosca::Containment::FdMarker);

    drop(child.stdin());
    child.wait().unwrap();
}

/// Whether the directory `dir` finds the file it was given as `made` by the name `asked`.
fn finds(dir: &Path, made: &str, asked: &str) -> bool {
    std::fs::write(dir.join(made), b"").unwrap();
    let found = dir.join(asked).exists();
    std::fs::remove_file(dir.join(made)).unwrap();
    found
}

/// What the home volume does with a file's other case and its decomposed name, measured, is what the host says,
/// for the home directory and for a directory not made yet below it.
#[skuld::test]
fn the_name_folding_of_a_macs_home_volume_is_what_the_volume_does(#[fixture(unicode_home)] home: &Path) {
    let measured = NameFolding {
        case: finds(home, "x", "X"),
        normalization: finds(home, "caf\u{e9}", "cafe\u{301}"),
    };
    assert_eq!(current().name_folding(home).unwrap(), measured);
    assert_eq!(
        current().name_folding(&home.join("not").join("made")).unwrap(),
        measured
    );
}

/// `pathconf(_PC_CASE_SENSITIVE)` is 1 where case is told apart and 0 where it is not; a volume that does not say
/// (-1, `errno` unset or `EINVAL`) is taken to ignore case, and any other failure is the error.
#[skuld::test]
fn a_volume_ignores_case_unless_it_says_it_tells_case_apart() {
    let errno = std::io::Error::from_raw_os_error;
    assert!(!ignores_case(1, errno(0)).unwrap());
    assert!(ignores_case(0, errno(0)).unwrap());
    assert!(ignores_case(-1, errno(0)).unwrap());
    assert!(ignores_case(-1, errno(libc::EINVAL)).unwrap());
    let error = ignores_case(-1, errno(libc::EACCES)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
}

#[skuld::test]
fn a_clone_has_its_sources_bytes_and_a_write_to_it_leaves_the_source(#[fixture(unicode_home)] home: &Path) {
    let (from, to) = (home.join("layer.img"), home.join("instance.img"));
    std::fs::write(&from, b"layer").unwrap();

    current().clone_file(&from, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"layer");

    std::fs::write(&to, b"instance").unwrap();
    assert_eq!(std::fs::read(&from).unwrap(), b"layer");
}

/// A link is cloned as a link holding the same target; its target is not copied.
#[skuld::test]
fn a_clone_of_a_symlink_is_a_symlink_to_the_same_target(#[fixture(unicode_home)] home: &Path) {
    let (target, from, to) = (home.join("target.img"), home.join("link"), home.join("clone"));
    std::fs::write(&target, b"layer").unwrap();
    std::os::unix::fs::symlink("target.img", &from).unwrap();

    current().clone_file(&from, &to).unwrap();

    assert!(std::fs::symlink_metadata(&to).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_link(&to).unwrap(), Path::new("target.img"));
}

#[skuld::test]
fn a_clone_onto_a_file_that_is_there_is_refused_and_leaves_it(#[fixture(unicode_home)] home: &Path) {
    let (from, to) = (home.join("layer.img"), home.join("instance.img"));
    std::fs::write(&from, b"layer").unwrap();
    std::fs::write(&to, b"kept").unwrap();

    let error = current().clone_file(&from, &to).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    assert!(error.to_string().contains(&to.display().to_string()), "{error}");
    assert_eq!(std::fs::read(&to).unwrap(), b"kept");
}

#[skuld::test]
fn a_clone_across_volumes_is_an_error_naming_both_paths() {
    let (from, to) = (Path::new("/Volumes/a/layer.img"), Path::new("/Users/u/instance.img"));
    let error = clone_error(from, to, std::io::Error::from_raw_os_error(libc::EXDEV));
    assert_eq!(error.kind(), std::io::ErrorKind::CrossesDevices);
    assert!(
        error
            .to_string()
            .starts_with("cannot clone /Volumes/a/layer.img to /Users/u/instance.img: they are on different volumes"),
        "{error}"
    );
}

#[skuld::test]
fn this_macs_version_is_the_one_sw_vers_reports() {
    let output = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    assert_eq!(current().macos_version(), major_minor(said.trim()));
    assert!(current().macos_version().is_some(), "sw_vers said {said:?}");
}

#[skuld::test]
fn a_product_version_is_read_to_its_major_and_minor_numbers() {
    assert_eq!(major_minor("27.2.1"), Some((27, 2)));
    assert_eq!(major_minor("15.6"), Some((15, 6)));
    assert_eq!(major_minor("27"), Some((27, 0)));
    assert_eq!(major_minor(""), None);
    assert_eq!(major_minor("27.x"), None);
}
