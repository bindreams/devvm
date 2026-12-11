//! Raw disks in APFS clones: a layer is a `disk.img`, its `aux.img` (the NVRAM) and `hw.json` (the hardware model),
//! and an instance directory is the helper's bundle, holding clones of the three.

use std::path::Path;
use std::sync::Arc;

use crate::backend::{DEFAULT_DISK, Patch, Storage, directory_of};
use crate::host::Host;
use crate::progress::Progress;
use crate::store::layers::LayerDir;
use crate::store::lock::{FileLock, Mode};
use crate::{Arch, Error, ErrorKind, Result};

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "storage_macos_tests.rs"]
mod storage_macos_tests;

/// The raw disk of a layer and of an instance.
pub(crate) const DISK: &str = "disk.img";
/// The VM's NVRAM.
pub(crate) const AUX: &str = "aux.img";
/// The VM's hardware model.
pub(crate) const HARDWARE: &str = "hw.json";

pub(crate) struct VzStorage {
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
}

impl VzStorage {
    pub(crate) fn new(host: &'static dyn Host, progress: Arc<dyn Progress>) -> VzStorage {
        VzStorage { host, progress }
    }
}

/// The files a layer holds, in the order an instance is made of them: the disk first, which the size check reads.
const LAYER_FILES: [&str; 3] = [DISK, AUX, HARDWARE];

/// `NotSupported` for what only the QEMU backend's storage does.
fn only_the_builder(what: &str) -> Error {
    Error::new(
        ErrorKind::NotSupported,
        format!("macOS layers come only from devvm's macOS builder, so VZ storage cannot {what}"),
    )
}

/// The size an instance disk of `size` bytes is made with: rounded up to a 512-byte sector. `None` past `u64`.
fn sector_size(size: u64) -> Option<u64> {
    size.checked_next_multiple_of(512)
}

impl VzStorage {
    /// Waits, with no time limit, until no process holds `paths` (that exist) locked: the VM of a helper holds its
    /// disks with `flock` and may outlive the helper's last event, so this is the one wait before a disk is used again.
    pub(crate) fn wait_until_released(&self, paths: &[&Path]) -> Result<()> {
        for path in paths {
            if let Some(mut lock) = FileLock::open_existing_with_host(self.host, path)? {
                lock.lock(
                    Mode::Exclusive,
                    &format!("the VM that used {} to let go of it", path.display()),
                    &mut |message| self.progress.message(message),
                )?;
            }
        }
        Ok(())
    }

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
    /// Clones the layer's disk, NVRAM and hardware model into the directory of `into`, which is named [`DISK`], and
    /// grows the disk, sparsely, to the size asked for. No machine identifier is made: the helper draws one
    /// at the instance's first run, so the instance is a machine of its own.
    fn create_instance_disk(&self, layer: &LayerDir, into: &Path, size: Option<u64>) -> Result<()> {
        debug_assert_eq!(
            into.file_name(),
            Some(DISK.as_ref()),
            "the helper finds the disk by name"
        );
        let made = match size {
            Some(size) => Some(sector_size(size).ok_or_else(|| {
                Error::new(
                    ErrorKind::Recipe,
                    format!("a disk of {size} bytes is more than a file can hold; set resources.disk lower"),
                )
            })?),
            None => None,
        };
        let backing = layer.path().join(DISK);
        let layer_size = std::fs::metadata(&backing)
            .map_err(|e| {
                Error::io(
                    ErrorKind::Store,
                    format!("cannot look at the layer disk {}", backing.display()),
                    e,
                )
            })?
            .len();
        if let (Some(size), Some(made)) = (size, made)
            && made < layer_size
        {
            return Err(Error::new(
                ErrorKind::Recipe,
                format!(
                    "a disk of {size} bytes is smaller than the {layer_size} bytes of the layer {}; set \
                     resources.disk to at least {layer_size}",
                    layer.path().display()
                ),
            ));
        }
        let target = made.unwrap_or(DEFAULT_DISK.max(layer_size));
        let dir = directory_of(into, "the instance disk")?;
        self.clone_bundle(layer.path(), dir)?;
        if target > layer_size {
            std::fs::OpenOptions::new()
                .write(true)
                .open(into)
                .and_then(|disk| disk.set_len(target))
                .map_err(|e| {
                    Error::io(
                        ErrorKind::Io,
                        format!("cannot grow {} to {target} bytes", into.display()),
                        e,
                    )
                })?;
        }
        Ok(())
    }

    /// Clones the instance's disk, NVRAM and hardware model into `staging`, once no VM holds them.
    fn commit_layer(&self, instance_disk: &Path, staging: &LayerDir) -> Result<()> {
        let dir = directory_of(instance_disk, "the instance disk")?;
        self.wait_until_released(&[instance_disk, &dir.join(AUX)])?;
        self.clone_bundle(dir, staging.path())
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
