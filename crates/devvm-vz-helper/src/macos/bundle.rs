//! The VM's directory: `disk.img` (raw, made by devvm), `aux.img` (the VM's NVRAM), `hw.json` (its hardware model)
//! and `machine-id.bin` (its machine identifier, made on its first run when absent, so each copy of a bundle without
//! one is a machine of its own).

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use devvm_vz_helper::file::create_new;
use devvm_vz_helper::mac::MacAddress;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSData, NSString, NSURL};
use objc2_virtualization::{
    VZMacAuxiliaryStorage, VZMacAuxiliaryStorageInitializationOptions, VZMacHardwareModel, VZMacMachineIdentifier,
};
use serde::{Deserialize, Serialize};

use super::failure::Failure;

#[derive(Clone)]
pub(super) struct Bundle(PathBuf);

/// `hw.json`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HardwareFile {
    /// `VZMacHardwareModel.dataRepresentation`, base64.
    model: String,
}

/// The machine identifier, and the guest's MAC address, which derives from it.
pub(super) struct MachineId {
    pub id: Retained<VZMacMachineIdentifier>,
    pub mac: MacAddress,
}

impl Bundle {
    pub(super) fn new(dir: PathBuf) -> Bundle {
        Bundle(dir)
    }

    pub(super) fn disk(&self) -> PathBuf {
        self.0.join("disk.img")
    }

    pub(super) fn aux(&self) -> PathBuf {
        self.0.join("aux.img")
    }

    pub(super) fn hardware_file(&self) -> PathBuf {
        self.0.join("hw.json")
    }

    pub(super) fn machine_id_file(&self) -> PathBuf {
        self.0.join("machine-id.bin")
    }

    /// Waits, with no bound, until no process holds `disk.img` or `aux.img` locked. The VM's process holds an
    /// exclusive lock on each while it uses them.
    pub(super) fn wait_until_released(&self) -> Result<(), Failure> {
        for path in [self.disk(), self.aux()] {
            let file = File::open(&path).map_err(|e| io_failure("cannot open", &path, e))?;
            loop {
                match file.lock() {
                    Ok(()) => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(io_failure("cannot lock", &path, e)),
                }
            }
        }
        Ok(())
    }

    pub(super) fn hardware(&self) -> Result<Retained<VZMacHardwareModel>, Failure> {
        let path = self.hardware_file();
        let text = std::fs::read_to_string(&path).map_err(|e| io_failure("cannot read", &path, e))?;
        let file: HardwareFile = serde_json::from_str(&text)
            .map_err(|e| Failure::Helper(format!("{} is not valid: {e}", path.display())))?;
        let model = STANDARD
            .decode(file.model)
            .map_err(|e| Failure::Helper(format!("{} is not valid: {e}", path.display())))?;
        // SAFETY: `initWithDataRepresentation:` takes any data and answers nil for data it does not recognise.
        let model = unsafe {
            VZMacHardwareModel::initWithDataRepresentation(VZMacHardwareModel::alloc(), &NSData::with_bytes(&model))
        };
        let model = model.ok_or_else(|| Failure::Helper(format!("{} holds no hardware model", path.display())))?;
        // SAFETY: a plain property read.
        if !unsafe { model.isSupported() } {
            return Err(Failure::Helper(format!(
                "the hardware model in {} is not supported on this Mac",
                path.display()
            )));
        }
        Ok(model)
    }

    pub(super) fn create_hardware(&self, model: &VZMacHardwareModel) -> Result<(), Failure> {
        // SAFETY: a plain property read.
        let data = unsafe { model.dataRepresentation() };
        let file = HardwareFile {
            model: STANDARD.encode(data.to_vec()),
        };
        let text = serde_json::to_string(&file).expect("hw.json serializes");
        let path = self.hardware_file();
        create_new(&path, text.as_bytes(), sync_dir).map_err(|e| io_failure("cannot create", &path, e))
    }

    /// The bundle's machine identifier, made and kept if the bundle has none.
    pub(super) fn machine_id(&self) -> Result<MachineId, Failure> {
        let path = self.machine_id_file();
        match std::fs::read(&path) {
            Ok(bytes) => {
                // SAFETY: `initWithDataRepresentation:` answers nil for data it does not recognise.
                let id = unsafe {
                    VZMacMachineIdentifier::initWithDataRepresentation(
                        VZMacMachineIdentifier::alloc(),
                        &NSData::with_bytes(&bytes),
                    )
                };
                let id =
                    id.ok_or_else(|| Failure::Helper(format!("{} holds no machine identifier", path.display())))?;
                Ok(MachineId {
                    id,
                    mac: MacAddress::from_machine_id(&bytes),
                })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => self.create_machine_id(),
            Err(e) => Err(io_failure("cannot read", &path, e)),
        }
    }

    /// A new machine identifier, which must not exist yet.
    pub(super) fn create_machine_id(&self) -> Result<MachineId, Failure> {
        // SAFETY: `init` makes a new random identifier.
        let id = unsafe { VZMacMachineIdentifier::init(VZMacMachineIdentifier::alloc()) };
        // SAFETY: a plain property read.
        let bytes = unsafe { id.dataRepresentation() }.to_vec();
        let path = self.machine_id_file();
        create_new(&path, &bytes, sync_dir).map_err(|e| io_failure("cannot create", &path, e))?;
        Ok(MachineId {
            id,
            mac: MacAddress::from_machine_id(&bytes),
        })
    }

    pub(super) fn auxiliary_storage(&self) -> Result<Retained<VZMacAuxiliaryStorage>, Failure> {
        let url = file_url(&self.aux())?;
        // SAFETY: `initWithURL:` refers to the file; the configuration's validation reads it.
        Ok(unsafe { VZMacAuxiliaryStorage::initWithURL(VZMacAuxiliaryStorage::alloc(), &url) })
    }

    /// New auxiliary storage for `model`, which must not exist yet. `claimed` runs once the file is the helper's: from
    /// then on a failure may leave it, partly written.
    pub(super) fn create_auxiliary_storage(
        &self,
        model: &VZMacHardwareModel,
        claimed: impl FnOnce(),
    ) -> Result<Retained<VZMacAuxiliaryStorage>, Failure> {
        let path = self.aux();
        let url = file_url(&path)?;
        std::fs::File::create_new(&path).map_err(|e| io_failure("cannot create", &path, e))?;
        claimed();
        // SAFETY: `AllowOverwrite` replaces only the empty file made above, which is the helper's.
        unsafe {
            VZMacAuxiliaryStorage::initCreatingStorageAtURL_hardwareModel_options_error(
                VZMacAuxiliaryStorage::alloc(),
                &url,
                model,
                VZMacAuxiliaryStorageInitializationOptions::AllowOverwrite,
            )
        }
        .map_err(|e| Failure::ns(&e))
    }
}

pub(super) fn file_url(path: &Path) -> Result<Retained<NSURL>, Failure> {
    let text = path
        .to_str()
        .ok_or_else(|| Failure::Helper(format!("{} is not UTF-8", path.display())))?;
    Ok(NSURL::fileURLWithPath(&NSString::from_str(text)))
}

fn io_failure(what: &str, path: &Path, error: impl std::fmt::Display) -> Failure {
    Failure::Helper(format!("{what} {}: {error}", path.display()))
}

/// Makes the entries of directory `dir` durable.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}
