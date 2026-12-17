//! Raw disks in APFS clones: a layer is a `disk.img`, its `aux.img` (the NVRAM) and `hw.json` (the hardware model),
//! and an instance directory is the helper's bundle, holding clones of the three.

use std::path::Path;

use crate::backend::{Patch, Storage, directory_of};
use crate::host::Host;
use crate::store::layers::LayerDir;
use crate::{Arch, Error, ErrorKind, Result};

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "storage_macos_tests.rs"]
mod storage_macos_tests;

pub(crate) const DISK: &str = "disk.img";
pub(crate) const AUX: &str = "aux.img";
pub(crate) const HARDWARE: &str = "hw.json";

pub(crate) struct VzStorage {
    host: &'static dyn Host,
}

impl VzStorage {
    pub(crate) fn new(host: &'static dyn Host) -> VzStorage {
        VzStorage { host }
    }
}

/// The files a layer holds.
const LAYER_FILES: [&str; 3] = [DISK, AUX, HARDWARE];

/// `NotSupported` for what only the QEMU backend's storage does.
fn only_the_builder(what: &str) -> Error {
    Error::new(
        ErrorKind::NotSupported,
        format!("macOS layers come only from devvm's macOS builder, so VZ storage cannot {what}"),
    )
}

impl VzStorage {
    /// Clones `LAYER_FILES` from `from` into `to`. What a failure leaves is in the caller's directory, which the caller
    /// removes.
    fn clone_bundle(&self, from: &Path, to: &Path) -> Result<()> {
        for name in LAYER_FILES {
            self.host
                .clone_file(&from.join(name), &to.join(name))
                .map_err(|e| Error::io(ErrorKind::Io, format!("cannot clone {name}"), e))?;
        }
        Ok(())
    }
}

impl Storage for VzStorage {
    /// Clones the layer's disk, NVRAM and hardware model into the directory of `into`, which is named [`DISK`]. No
    /// machine identifier is made: the helper draws one at the instance's first run, so the instance is a machine of
    /// its own.
    ///
    /// The disk is the layer's size, which the builder installed at the recipe's (`guest::macos::builder::BASE_DISK`):
    /// a `size` (the recipe's, or `None`) that rounds to another is a `recipe` error, with nothing made.
    fn create_instance_disk(&self, layer: &LayerDir, into: &Path, size: Option<u64>) -> Result<()> {
        debug_assert_eq!(
            into.file_name(),
            Some(DISK.as_ref()),
            "the helper finds the disk by name"
        );
        if let Some(size) = size {
            let disk = layer.path().join(DISK);
            let have = std::fs::metadata(&disk)
                .map_err(|e| Error::io(ErrorKind::Io, format!("cannot stat {}", disk.display()), e))?
                .len();
            if size.checked_next_multiple_of(512) != Some(have) {
                return Err(Error::new(
                    ErrorKind::Recipe,
                    format!("a macOS instance takes the disk size of its base, {have} bytes, not {size}"),
                ));
            }
        }
        self.clone_bundle(layer.path(), directory_of(into, "the instance disk")?)
    }

    /// Clones the instance's disk, NVRAM and hardware model into `staging`. The instance's machine has ended: its end
    /// returns once the VM's process has exited.
    fn commit_layer(&self, instance_disk: &Path, staging: &LayerDir) -> Result<()> {
        self.clone_bundle(directory_of(instance_disk, "the instance disk")?, staging.path())
    }

    fn import_base(&self, _image: &Path, _arch: Arch, _staging: &LayerDir) -> Result<()> {
        Err(only_the_builder("import a base image"))
    }

    fn create_blank_disk(&self, _size: u64, _arch: Arch, _staging: &LayerDir) -> Result<()> {
        Err(only_the_builder("make a blank disk"))
    }

    fn overlay_with_patches(&self, _backing: &Path, _patches: &[Patch], _into: &Path) -> Result<()> {
        Err(only_the_builder("make an overlay"))
    }
}
