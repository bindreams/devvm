//! VZ storage on APFS, whose clones it is made of.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::{AUX, DISK, HARDWARE, VzStorage};
use crate::backend::{DEFAULT_DISK, Storage};
use crate::store::layers::layers_tests::{env, key, request};
use crate::store::layers::{Built, ChainLease};
use crate::test_support::fixtures::unicode_home;
use crate::{ErrorKind, host};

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

#[skuld::test]
fn an_instance_disk_is_grown_to_the_requested_size(#[fixture(unicode_home)] home: &Path) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");

    storage()
        .create_instance_disk(layer.tip().dir(), &into, Some(8 << 20))
        .unwrap();

    let disk = std::fs::read(&into).unwrap();
    assert_eq!(disk.len() as u64, 8 << 20);
    assert_eq!(&disk[..4], b"boot", "the instance disk starts as the layer's");
}

#[skuld::test]
fn growing_and_writing_an_instance_disk_leaves_its_layers_disk_as_it_was(#[fixture(unicode_home)] home: &Path) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");
    storage()
        .create_instance_disk(layer.tip().dir(), &into, Some(8 << 20))
        .unwrap();

    let mut disk = std::fs::OpenOptions::new().write(true).open(&into).unwrap();
    disk.write_all(b"written by the VM").unwrap();
    drop(disk);

    let layer_disk = std::fs::read(layer.tip().dir().path().join(DISK)).unwrap();
    assert_eq!(layer_disk.len() as u64, LAYER_DISK);
    assert_eq!(&layer_disk[..4], b"boot");
    assert!(
        layer_disk[4..].iter().all(|byte| *byte == 0),
        "the layer's disk changed"
    );
}

#[skuld::test]
fn an_instance_disk_with_no_size_is_the_default_or_the_layers_whichever_is_larger(
    #[fixture(unicode_home)] home: &Path,
) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");

    storage().create_instance_disk(layer.tip().dir(), &into, None).unwrap();

    assert_eq!(std::fs::metadata(&into).unwrap().len(), DEFAULT_DISK.max(LAYER_DISK));
}

#[skuld::test]
fn an_instance_disk_smaller_than_its_layer_is_a_recipe_error_and_nothing_is_made(#[fixture(unicode_home)] home: &Path) {
    let layer = layer(home);
    let into = instance_disk(home, "inst");

    let error = storage()
        .create_instance_disk(layer.tip().dir(), &into, Some(LAYER_DISK / 2))
        .unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Recipe, "{error}");
    assert!(error.message().contains("resources.disk"), "{error}");
    let dir = into.parent().unwrap();
    assert!(
        std::fs::read_dir(dir).unwrap().next().is_none(),
        "something was made in {}",
        dir.display()
    );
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
    storage()
        .create_instance_disk(layer.tip().dir(), &into, Some(2 << 20))
        .unwrap();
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
    assert_eq!(std::fs::metadata(dir.join(DISK)).unwrap().len(), 2 << 20);
    assert_eq!(std::fs::read(dir.join(AUX)).unwrap(), b"nvram after a run");
    assert_eq!(std::fs::read(dir.join(HARDWARE)).unwrap(), b"{\"model\":\"m\"}");
    assert!(!dir.join("machine-id.bin").exists());
}
