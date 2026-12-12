//! VZ storage on APFS, whose clones it is made of.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::{AUX, DISK, HARDWARE, VzStorage};
use crate::backend::Storage;
use crate::host;
use crate::store::layers::layers_tests::{env, key, request};
use crate::store::layers::{Built, ChainLease};
use crate::test_support::fixtures::unicode_home;

const LAYER_DISK: u64 = 1 << 20;

fn storage() -> VzStorage {
    VzStorage::new(host::current())
}

/// A layer as the builder leaves one: a raw disk of [`LAYER_DISK`] bytes, the NVRAM and the hardware model.
fn layer(home: &Path) -> ChainLease {
    env(home)
        .store
        .build(&request(key(1)), None, |staging| {
            let mut disk = vec![0; LAYER_DISK as usize];
            disk[..4].copy_from_slice(b"boot");
            std::fs::write(staging.dir.path().join(DISK), disk).unwrap();
            std::fs::write(staging.dir.path().join(AUX), b"nvram of the layer").unwrap();
            std::fs::write(staging.dir.path().join(HARDWARE), b"{\"model\":\"m\"}").unwrap();
            Ok(Built::default())
        })
        .unwrap()
}

/// The disk of a new instance directory `name` under `home`.
fn instance_disk(home: &Path, name: &str) -> PathBuf {
    let dir = home.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(DISK)
}

/// A macOS guest cannot grow its system container past the Recovery container that follows it, so an instance disk is
/// its layer's, which was installed at the recipe's size.
#[skuld::test]
fn an_instance_disk_is_its_layers_size_and_writing_it_leaves_the_layers_disk_as_it_was(
    #[fixture(unicode_home)] home: &Path,
) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");
    storage()
        .create_instance_disk(layer.tip().dir(), &into, Some(LAYER_DISK))
        .unwrap();

    let mut disk = std::fs::OpenOptions::new().write(true).open(&into).unwrap();
    disk.write_all(b"written by the VM").unwrap();
    drop(disk);

    let disk = std::fs::read(&into).unwrap();
    assert_eq!(disk.len() as u64, LAYER_DISK);
    assert_eq!(&disk[..17], b"written by the VM");
    let layer_disk = std::fs::read(layer.tip().dir().path().join(DISK)).unwrap();
    assert_eq!(layer_disk.len() as u64, LAYER_DISK);
    assert_eq!(&layer_disk[..4], b"boot");
    assert!(
        layer_disk[4..].iter().all(|byte| *byte == 0),
        "the layer's disk changed"
    );
}

#[skuld::test]
fn an_instance_disk_with_no_size_is_its_layers(#[fixture(unicode_home)] home: &Path) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");

    storage().create_instance_disk(layer.tip().dir(), &into, None).unwrap();

    let disk = std::fs::read(&into).unwrap();
    assert_eq!(disk.len() as u64, LAYER_DISK);
    assert_eq!(&disk[..4], b"boot");
}

/// Each instance's NVRAM is its own, and the machine identifier is left for the helper to draw at the first run.
#[skuld::test]
fn two_instances_of_one_layer_have_their_own_aux_img(#[fixture(unicode_home)] home: &Path) {
    let layer = layer(home);
    let first = instance_disk(home, "first");
    let second = instance_disk(home, "second");
    for into in [&first, &second] {
        storage().create_instance_disk(layer.tip().dir(), into, None).unwrap();
    }

    std::fs::write(first.with_file_name(AUX), b"written by the first VM").unwrap();

    assert_eq!(
        std::fs::read(second.with_file_name(AUX)).unwrap(),
        b"nvram of the layer"
    );
    assert_eq!(
        std::fs::read(layer.tip().dir().path().join(AUX)).unwrap(),
        b"nvram of the layer"
    );
    for into in [&first, &second] {
        assert_eq!(
            std::fs::read(into.with_file_name(HARDWARE)).unwrap(),
            b"{\"model\":\"m\"}"
        );
        assert!(!into.with_file_name("machine-id.bin").exists());
    }
}

#[skuld::test]
fn a_committed_layer_holds_the_disk_the_nvram_and_the_hardware_model_and_no_machine_identifier(
    #[fixture(unicode_home)] home: &Path,
) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");
    storage().create_instance_disk(layer.tip().dir(), &into, None).unwrap();
    std::fs::write(&into, b"disk after a run").unwrap();
    std::fs::write(into.with_file_name(AUX), b"nvram after a run").unwrap();
    std::fs::write(into.with_file_name("machine-id.bin"), b"the instance's own").unwrap();

    let committed = env(home)
        .store
        .build(&request(key(2)), Some(&layer), |staging| {
            storage().commit_layer(&into, staging.dir)?;
            Ok(Built::default())
        })
        .unwrap();

    let dir = committed.tip().dir().path();
    assert_eq!(std::fs::read(dir.join(DISK)).unwrap(), b"disk after a run");
    assert_eq!(std::fs::read(dir.join(AUX)).unwrap(), b"nvram after a run");
    assert_eq!(std::fs::read(dir.join(HARDWARE)).unwrap(), b"{\"model\":\"m\"}");
    assert!(!dir.join("machine-id.bin").exists());
}
