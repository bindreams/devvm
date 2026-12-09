use std::path::Path;

use crate::Arch;
use crate::host::current;
use crate::test_support::fixtures::unicode_home;

#[skuld::test]
fn accelerator_on_linux_names_the_os() {
    for arch in [Arch::Amd64, Arch::Arm64] {
        let missing = current().accelerator(arch).unwrap_err().missing;
        assert_eq!(
            missing,
            format!(
                "{} hosts are not supported in this version of devvm",
                std::env::consts::OS
            )
        );
    }
}

/// Linux has no file clones: the call is refused and makes nothing.
#[skuld::test]
fn a_clone_on_linux_is_unsupported_and_makes_nothing(#[fixture(unicode_home)] home: &Path) {
    let (from, to) = (home.join("layer.img"), home.join("instance.img"));
    std::fs::write(&from, b"layer").unwrap();

    let error = current().clone_file(&from, &to).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported, "{error}");
    assert!(!to.exists());
}
