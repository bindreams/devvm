use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::{clone_error, hvf, major_minor, version_of};
use crate::Arch;
use crate::host::{Accel, current};
use crate::test_groups::Group;
use crate::test_harness::DISK_IMAGE;
use crate::test_support::disk_image::{HfsVolume, hfs_volume};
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

/// `EF_SHARES_ALL_BLOCKS` of `<sys/stat.h>`; the `libc` crate does not have it.
const EF_SHARES_ALL_BLOCKS: u64 = 0x40;

/// The extended flags of the file `path` (`ATTR_CMNEXT_EXT_FLAGS`).
fn ext_flags(path: &Path) -> u64 {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_EXT_FLAGS,
    };
    // The reply's length, then the flags.
    let mut reply = [0u8; 12];
    // SAFETY: the path is NUL-terminated, and `reply` holds the `reply.len()` bytes asked for.
    let read = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&raw mut list).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    assert_eq!(
        read,
        0,
        "getattrlist {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    u64::from_ne_bytes(reply[4..].try_into().unwrap())
}

/// A clone shares every block of its source, where a file with the same bytes written does not; a write to the clone
/// leaves the source.
#[skuld::test]
fn a_clone_shares_its_sources_blocks_and_a_write_to_it_leaves_the_source(#[fixture(unicode_home)] home: &Path) {
    let (from, to, written) = (
        home.join("layer.img"),
        home.join("instance.img"),
        home.join("written.img"),
    );
    let bytes = vec![7u8; 1 << 20];
    std::fs::write(&from, &bytes).unwrap();
    std::fs::write(&written, &bytes).unwrap();

    current().clone_file(&from, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), bytes);
    assert_ne!(ext_flags(&to) & EF_SHARES_ALL_BLOCKS, 0, "the clone shares its blocks");
    assert_eq!(
        ext_flags(&written) & EF_SHARES_ALL_BLOCKS,
        0,
        "a written file shares none"
    );

    std::fs::write(&to, b"instance").unwrap();
    assert_eq!(std::fs::read(&from).unwrap(), bytes);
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

/// A clone fails naming both paths, and says why where it is the volumes: two of them, or one that cannot clone.
#[skuld::test]
fn a_failed_clone_is_an_error_naming_both_paths_and_what_the_volumes_lack() {
    let (from, to) = (Path::new("/Volumes/a/layer.img"), Path::new("/Users/u/instance.img"));
    for (errno, kind, why) in [
        (
            libc::EXDEV,
            std::io::ErrorKind::CrossesDevices,
            ": they are on different volumes",
        ),
        (
            libc::ENOTSUP,
            std::io::ErrorKind::Unsupported,
            ": the volume cannot clone files",
        ),
        (libc::ENOENT, std::io::ErrorKind::NotFound, ""),
    ] {
        let error = clone_error(from, to, std::io::Error::from_raw_os_error(errno));
        assert_eq!(error.kind(), kind, "{error}");
        let said = format!("cannot clone /Volumes/a/layer.img to /Users/u/instance.img{why}: ");
        assert!(error.to_string().starts_with(&said), "{error}");
    }
}

/// A clone onto another volume fails as clonefile does there, naming both paths.
#[skuld::test(serial = DISK_IMAGE)]
fn a_clone_onto_another_volume_is_an_error_saying_so(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(hfs_volume)] volume: &HfsVolume,
) {
    let (from, to) = (home.join("layer.img"), volume.root().join("instance.img"));
    std::fs::write(&from, b"layer").unwrap();

    let error = current().clone_file(&from, &to).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::CrossesDevices, "{error}");
    let said = format!(
        "cannot clone {} to {}: they are on different volumes",
        from.display(),
        to.display()
    );
    assert!(error.to_string().starts_with(&said), "{error}");
    assert!(!to.exists());
}

/// A clone on a volume that has no clones (HFS+) fails saying so.
#[skuld::test(serial = DISK_IMAGE)]
fn a_clone_on_a_volume_without_clones_is_an_error_saying_so(#[fixture(hfs_volume)] volume: &HfsVolume) {
    let (from, to) = (volume.root().join("layer.img"), volume.root().join("instance.img"));
    std::fs::write(&from, b"layer").unwrap();

    let error = current().clone_file(&from, &to).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported, "{error}");
    let said = format!(
        "cannot clone {} to {}: the volume cannot clone files",
        from.display(),
        to.display()
    );
    assert!(error.to_string().starts_with(&said), "{error}");
    assert!(!to.exists());
}

#[skuld::test]
fn this_macs_version_is_the_one_sw_vers_reports() {
    let output = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    assert_eq!(current().macos_version().unwrap(), major_minor(said.trim()));
    assert!(current().macos_version().unwrap().is_some(), "sw_vers said {said:?}");
}

/// A version that cannot be read, or is no version, is an error naming what was read.
#[skuld::test]
fn a_macos_version_that_cannot_be_read_is_an_error_naming_it() {
    assert_eq!(version_of(Ok("27.2.1".to_owned())).unwrap(), (27, 2));
    let garbled = version_of(Ok("27.x".to_owned())).unwrap_err();
    assert_eq!(garbled.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        garbled.to_string(),
        r#"kern.osproductversion is "27.x", which is no version"#
    );
    let unread = version_of(Err(std::io::Error::from_raw_os_error(libc::ENOENT))).unwrap_err();
    assert_eq!(unread.kind(), std::io::ErrorKind::NotFound);
    assert!(
        unread.to_string().starts_with("cannot read kern.osproductversion: "),
        "{unread}"
    );
}

#[skuld::test]
fn a_product_version_is_read_to_its_major_and_minor_numbers() {
    assert_eq!(major_minor("27.2.1"), Some((27, 2)));
    assert_eq!(major_minor("15.6"), Some((15, 6)));
    assert_eq!(major_minor("27"), Some((27, 0)));
    assert_eq!(major_minor(""), None);
    assert_eq!(major_minor("27.x"), None);
}
