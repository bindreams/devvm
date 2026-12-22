//! What VZ storage refuses: it needs no clone, so it runs on every host.

use std::path::Path;

use super::{DISK, VzStorage};
use crate::backend::{Patch, Storage};
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{env, key, request};
use crate::test_support::fixtures::unicode_home;
use crate::{Arch, ErrorKind, host};

#[skuld::test]
fn macos_layers_come_only_from_the_builder_so_imports_overlays_and_blank_disks_are_not_supported(
    #[fixture(unicode_home)] home: &Path,
) {
    let storage = VzStorage::new(host::current());
    let image = home.join("image.raw");
    std::fs::write(&image, vec![0; 4096]).unwrap();
    let into = home.join("overlay.qcow2");

    let overlay = storage
        .overlay_with_patches(
            &image,
            &[Patch {
                offset: 0,
                bytes: vec![1; 512],
            }],
            &into,
        )
        .unwrap_err();
    assert_eq!(overlay.kind(), ErrorKind::NotSupported, "{overlay}");
    assert!(!into.exists());

    env(home)
        .store
        .build(&request(key(1)), None, |staging| {
            for error in [
                storage.import_base(&image, Arch::Arm64, staging.dir).unwrap_err(),
                storage
                    .create_blank_disk(1 << 20, Arch::Arm64, staging.dir)
                    .unwrap_err(),
            ] {
                assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
                assert!(error.message().contains("macOS"), "{error}");
            }
            assert!(
                std::fs::read_dir(staging.dir.path()).unwrap().next().is_none(),
                "something was made"
            );
            Ok(Built::default())
        })
        .unwrap();
}

/// The base is installed at the recipe's disk size, which its instances cannot change.
#[skuld::test]
fn an_instance_disk_of_another_size_than_its_layers_is_a_recipe_error(#[fixture(unicode_home)] home: &Path) {
    let storage = VzStorage::new(host::current());
    let instance = home.join("instance");
    std::fs::create_dir(&instance).unwrap();

    env(home)
        .store
        .build(&request(key(1)), None, |staging| {
            std::fs::write(staging.dir.path().join(DISK), vec![0; 1 << 20]).unwrap();
            let error = storage
                .create_instance_disk(staging.dir, &instance.join(DISK), Some(2 << 20))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Recipe, "{error}");
            assert!(error.message().contains("the disk size of its base"), "{error}");
            Ok(Built::default())
        })
        .unwrap();
    assert!(
        std::fs::read_dir(&instance).unwrap().next().is_none(),
        "something was made"
    );
}
