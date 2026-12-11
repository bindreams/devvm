//! The VM's configuration: the bundle's machine, the CPUs and memory asked for, the bundle's disk and the extra ones,
//! NAT networking with the machine's MAC, the serial port to the log file, a USB controller for hot-plugged disks, and
//! a Mac display that no window shows.

use std::fs::{OpenOptions, TryLockError};
use std::os::fd::IntoRawFd;
use std::path::Path;

use devvm_vz_helper::args::{Disk, Vm};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSFileHandle, NSString};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZFileHandleSerialPortAttachment, VZGraphicsDeviceConfiguration,
    VZKeyboardConfiguration, VZMACAddress, VZMacAuxiliaryStorage, VZMacGraphicsDeviceConfiguration,
    VZMacGraphicsDisplayConfiguration, VZMacHardwareModel, VZMacKeyboardConfiguration, VZMacOSBootLoader,
    VZMacPlatformConfiguration, VZMacTrackpadConfiguration, VZNATNetworkDeviceAttachment, VZNetworkDeviceConfiguration,
    VZPointingDeviceConfiguration, VZSerialPortConfiguration, VZStorageDeviceConfiguration,
    VZUSBControllerConfiguration, VZVirtioBlockDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioNetworkDeviceConfiguration, VZVirtualMachineConfiguration, VZXHCIControllerConfiguration,
};

use super::bundle::{Bundle, MachineId, file_url, io_failure};
use super::failure::Failure;

/// What makes the machine itself, from the bundle.
pub(super) struct Hardware<'a> {
    pub model: &'a VZMacHardwareModel,
    pub machine: &'a MachineId,
    pub aux: &'a VZMacAuxiliaryStorage,
}

/// The validated configuration, with `disks` attached after the bundle's.
pub(super) fn configuration(
    spec: &Vm,
    disks: &[Disk],
    bundle: &Bundle,
    hardware: &Hardware,
) -> Result<Retained<VZVirtualMachineConfiguration>, Failure> {
    let log = serial_log(&spec.serial_log)?;
    // SAFETY: every object below is new and owned here; the setters take values of the types the framework documents,
    // and `validateWithError:` checks the whole before a VM is made from it.
    unsafe {
        let platform = VZMacPlatformConfiguration::init(VZMacPlatformConfiguration::alloc());
        platform.setHardwareModel(hardware.model);
        platform.setMachineIdentifier(&hardware.machine.id);
        platform.setAuxiliaryStorage(Some(hardware.aux));

        let config = VZVirtualMachineConfiguration::new();
        config.setPlatform(&platform);
        config.setBootLoader(Some(&VZMacOSBootLoader::init(VZMacOSBootLoader::alloc())));
        config.setCPUCount(spec.cpus as usize);
        config.setMemorySize(spec.memory_bytes());

        let display = VZMacGraphicsDisplayConfiguration::initWithWidthInPixels_heightInPixels_pixelsPerInch(
            VZMacGraphicsDisplayConfiguration::alloc(),
            1280,
            800,
            80,
        );
        let graphics = VZMacGraphicsDeviceConfiguration::init(VZMacGraphicsDeviceConfiguration::alloc());
        graphics.setDisplays(&NSArray::from_retained_slice(&[display]));
        config.setGraphicsDevices(&NSArray::from_retained_slice(&[
            Retained::into_super(graphics) as Retained<VZGraphicsDeviceConfiguration>
        ]));
        let keyboard = VZMacKeyboardConfiguration::init(VZMacKeyboardConfiguration::alloc());
        config.setKeyboards(&NSArray::from_retained_slice(&[
            Retained::into_super(keyboard) as Retained<VZKeyboardConfiguration>
        ]));
        let trackpad = VZMacTrackpadConfiguration::init(VZMacTrackpadConfiguration::alloc());
        config.setPointingDevices(&NSArray::from_retained_slice(&[
            Retained::into_super(trackpad) as Retained<VZPointingDeviceConfiguration>
        ]));

        let boot = Disk {
            path: bundle.disk(),
            read_only: false,
        };
        let disks = std::iter::once(&boot)
            .chain(disks)
            .map(block_device)
            .collect::<Result<Vec<_>, _>>()?;
        config.setStorageDevices(&NSArray::from_retained_slice(&disks));

        let network = VZVirtioNetworkDeviceConfiguration::init(VZVirtioNetworkDeviceConfiguration::alloc());
        network.setAttachment(Some(&VZNATNetworkDeviceAttachment::init(
            VZNATNetworkDeviceAttachment::alloc(),
        )));
        let mac = VZMACAddress::initWithString(
            VZMACAddress::alloc(),
            &NSString::from_str(&hardware.machine.mac.to_string()),
        )
        .expect("a MacAddress displays as VZMACAddress parses it");
        network.setMACAddress(&mac);
        config.setNetworkDevices(&NSArray::from_retained_slice(&[
            Retained::into_super(network) as Retained<VZNetworkDeviceConfiguration>
        ]));

        let log = VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
            VZFileHandleSerialPortAttachment::alloc(),
            None,
            Some(&log),
        );
        let serial =
            VZVirtioConsoleDeviceSerialPortConfiguration::init(VZVirtioConsoleDeviceSerialPortConfiguration::alloc());
        serial.setAttachment(Some(&log));
        config.setSerialPorts(&NSArray::from_retained_slice(&[
            Retained::into_super(serial) as Retained<VZSerialPortConfiguration>
        ]));

        let usb = VZXHCIControllerConfiguration::init(VZXHCIControllerConfiguration::alloc());
        config.setUsbControllers(&NSArray::from_retained_slice(&[
            Retained::into_super(usb) as Retained<VZUSBControllerConfiguration>
        ]));

        config.validateWithError().map_err(|e| Failure::ns(&e))?;
        Ok(config)
    }
}

/// The serial log at `path`, emptied, as a handle on a file this process holds locked (`flock`). The VM's process gets the
/// same open file and holds the lock with it until it exits: the lock is free once both processes have exited, which
/// is how devvm waits for the end of a VM. A lock held by another is refused.
fn serial_log(path: &Path) -> Result<Retained<NSFileHandle>, Failure> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| io_failure("cannot open", path, e))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(Failure::Helper(format!(
                "another process holds {} locked",
                path.display()
            )));
        }
        Err(TryLockError::Error(e)) => return Err(io_failure("cannot lock", path, e)),
    }
    // Emptied only once locked: a log another process holds is left as it is.
    file.set_len(0).map_err(|e| io_failure("cannot empty", path, e))?;
    // The handle owns the descriptor from here, and closes it when deallocated.
    Ok(NSFileHandle::initWithFileDescriptor_closeOnDealloc(
        NSFileHandle::alloc(),
        file.into_raw_fd(),
        true,
    ))
}

fn block_device(disk: &Disk) -> Result<Retained<VZStorageDeviceConfiguration>, Failure> {
    let url = file_url(&disk.path)?;
    // SAFETY: a new attachment of a file URL; the framework opens the file and reports a missing one as an error.
    unsafe {
        let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &url,
            disk.read_only,
        )
        .map_err(|e| Failure::ns(&e))?;
        let device = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &attachment,
        );
        Ok(Retained::into_super(device))
    }
}
