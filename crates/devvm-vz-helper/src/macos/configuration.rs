//! The VM's configuration: the bundle's machine, the CPUs and memory asked for, the bundle's disk and the extra ones,
//! NAT networking with the machine's MAC, the serial port to the log file, a USB controller for hot-plugged disks, and
//! a Mac display that no window shows.

use devvm_vz_helper::args::{Disk, Vm};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSString};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZFileSerialPortAttachment, VZGraphicsDeviceConfiguration,
    VZKeyboardConfiguration, VZMACAddress, VZMacAuxiliaryStorage, VZMacGraphicsDeviceConfiguration,
    VZMacGraphicsDisplayConfiguration, VZMacHardwareModel, VZMacKeyboardConfiguration, VZMacOSBootLoader,
    VZMacPlatformConfiguration, VZMacTrackpadConfiguration, VZNATNetworkDeviceAttachment, VZNetworkDeviceConfiguration,
    VZPointingDeviceConfiguration, VZSerialPortConfiguration, VZStorageDeviceConfiguration,
    VZUSBControllerConfiguration, VZVirtioBlockDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioNetworkDeviceConfiguration, VZVirtualMachineConfiguration, VZXHCIControllerConfiguration,
};

use super::bundle::{Bundle, MachineId, file_url};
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
    let log = file_url(&spec.serial_log)?;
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

        let log =
            VZFileSerialPortAttachment::initWithURL_append_error(VZFileSerialPortAttachment::alloc(), &log, false)
                .map_err(|e| Failure::ns(&e))?;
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
