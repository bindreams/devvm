//! The VM and the requests that drive it. Everything here runs on the main queue.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use block2::RcBlock;
use devvm_vz_helper::args::Args;
use devvm_vz_helper::leases::LEASES;
use devvm_vz_helper::mac::MacAddress;
use devvm_vz_helper::protocol::{Event, Provision, Request, VmState};
use devvm_vz_helper::relay::{LeaseBaseline, Relay, SSH_PORT};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSError, NSString};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZMacGuestProvisioningOptions, VZMacOSVirtualMachineStartOptions,
    VZUSBMassStorageDevice, VZUSBMassStorageDeviceConfiguration, VZVirtualMachine, VZVirtualMachineDelegate,
};

use super::bundle::{Bundle, file_url};
use super::configuration::{Hardware, configuration};
use super::control::{ConnectionId, Events, finish};
use super::failure::Failure;
use super::install;
use super::{Shared, sendable};

pub(super) struct Machine {
    pub(super) args: Args,
    pub(super) bundle: Bundle,
    pub(super) events: Events,
    pub(super) state: Cell<VmState>,
    vm: RefCell<Option<Retained<VZVirtualMachine>>>,
    /// The guest's MAC, for the relay. An install has none: it runs no relay.
    mac: Cell<Option<MacAddress>>,
    /// The guest's lease before its VM started, read in `start` for the relay that `started` starts.
    lease_baseline: RefCell<Option<LeaseBaseline>>,
    relay: RefCell<Option<Relay>>,
    /// A `kill` is in flight: its completion ends the process.
    killing: Cell<bool>,
    delegate: Retained<Delegate>,
    /// What an install keeps alive until it ends.
    pub(super) install: RefCell<Option<install::Running>>,
    /// The files the install has made in the bundle, removed if it does not finish.
    pub(super) install_made: RefCell<Vec<PathBuf>>,
}

impl Machine {
    /// A machine in the state `created`. One that runs a bundle has its VM made now, so a bundle or configuration that
    /// cannot run fails before the control socket answers; an install makes its VM once the restore image is read.
    pub(super) fn new(args: Args, events: Events, mtm: MainThreadMarker) -> Result<Machine, Failure> {
        let machine = Machine {
            bundle: Bundle::new(args.bundle.clone()),
            delegate: Delegate::new(events.clone(), mtm),
            args,
            events,
            state: Cell::new(VmState::Created),
            vm: RefCell::new(None),
            mac: Cell::new(None),
            lease_baseline: RefCell::new(None),
            relay: RefCell::new(None),
            killing: Cell::new(false),
            install: RefCell::new(None),
            install_made: RefCell::new(Vec::new()),
        };
        if machine.args.install.is_none() {
            let model = machine.bundle.hardware()?;
            let id = machine.bundle.machine_id()?;
            let aux = machine.bundle.auxiliary_storage()?;
            let hardware = Hardware {
                model: &model,
                machine: &id,
                aux: &aux,
            };
            let config = configuration(&machine.args, &machine.bundle, &hardware)?;
            // SAFETY: on the main thread, with a validated configuration; the VM then operates on the main queue.
            let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };
            // SAFETY: the delegate lives as long as the machine, which holds it. An install sets none: its
            // installer's completion is what ends it.
            unsafe { vm.setDelegate(Some(ProtocolObject::from_ref(&*machine.delegate))) };
            machine.adopt(vm);
            machine.mac.set(Some(id.mac));
        }
        Ok(machine)
    }

    pub(super) fn adopt(&self, vm: Retained<VZVirtualMachine>) {
        *self.vm.borrow_mut() = Some(vm);
    }

    fn vm(&self) -> Retained<VZVirtualMachine> {
        self.vm.borrow().clone().expect("a machine past `created` has its VM")
    }

    /// Answers the request from connection `to` with an error.
    pub(super) fn refuse(&self, to: ConnectionId, message: &str) {
        self.events.answer(
            to,
            &Event::Error {
                vz_code: None,
                message: message.to_owned(),
            },
        );
    }

    /// Carries out `request`, which came on connection `from`.
    pub(super) fn handle(shared: &Shared, request: Request, from: ConnectionId, mtm: MainThreadMarker) {
        let this = shared.get(mtm);
        match request {
            Request::Start { provision } => match this.args.install.clone() {
                Some(ipsw) => install::start(shared, ipsw, provision, from, mtm),
                None => this.start(shared, provision, from),
            },
            Request::Stop => this.stop(from),
            Request::Kill => this.kill(),
            Request::State => this.events.answer(
                from,
                &Event::State {
                    state: this.state.get(),
                    relay: this.relay.borrow().as_ref().map(Relay::port),
                },
            ),
            Request::AttachUsb { disk } => this.attach_usb(&disk, from),
        }
    }

    fn start(&self, shared: &Shared, provision: Option<Provision>, from: ConnectionId) {
        if self.state.get() != VmState::Created {
            return self.refuse(from, "the VM has already been started");
        }
        let options = match start_options(provision) {
            Ok(options) => options,
            Err(failure) => return self.events.answer(from, &failure.event()),
        };
        if self.args.relay {
            let mac = self.mac.get().expect("a VM that runs a bundle has its MAC");
            match LeaseBaseline::read(Path::new(LEASES), mac) {
                Ok(baseline) => *self.lease_baseline.borrow_mut() = Some(baseline),
                Err(e) => return self.refuse(from, &format!("cannot read {LEASES}: {e}")),
            }
        }
        self.state.set(VmState::Starting);
        let shared = shared.clone();
        let done = RcBlock::new(sendable(move |error: *mut NSError| {
            let mtm = MainThreadMarker::new().expect("the VM's completions run on its queue, the main one");
            // SAFETY: the framework passes nil or a valid error.
            shared.get(mtm).started(unsafe { error.as_ref() }, from);
        }));
        // SAFETY: on the VM's queue, from `created`.
        unsafe { self.vm().startWithOptions_completionHandler(&options, &done) };
    }

    fn started(&self, error: Option<&NSError>, from: ConnectionId) {
        if let Some(error) = error {
            finish(&self.events, &Failure::ns(error).event(), 1);
        }
        if let Some(baseline) = self.lease_baseline.take() {
            match Relay::start(baseline, SSH_PORT) {
                Ok(relay) => {
                    self.events.answer(from, &Event::Relay { port: relay.port() });
                    *self.relay.borrow_mut() = Some(relay);
                }
                Err(e) => {
                    let failure = Failure::Helper(format!("cannot start the SSH relay: {e}"));
                    finish(&self.events, &failure.event(), 1);
                }
            }
        }
        self.state.set(VmState::Running);
        self.events.answer(from, &Event::Running);
    }

    /// Asks the guest to shut down; the delegate ends the process when it has.
    fn stop(&self, from: ConnectionId) {
        if self.state.get() != VmState::Running {
            return self.refuse(from, "the VM is not running");
        }
        // SAFETY: on the VM's queue.
        match unsafe { self.vm().requestStopWithError() } {
            Ok(()) => self.state.set(VmState::Stopping),
            Err(error) => self.events.answer(from, &Failure::ns(&error).event()),
        }
    }

    /// Ends the VM at once, and the process with it.
    fn kill(&self) {
        match self.state.get() {
            VmState::Created => finish(&self.events, &Event::Stopped, 0),
            VmState::Installing => install::abort(self),
            VmState::Starting | VmState::Running | VmState::Stopping => {
                if self.killing.replace(true) {
                    return;
                }
                let events = self.events.clone();
                // SAFETY: the framework passes nil or a valid error.
                let done = RcBlock::new(sendable(move |error: *mut NSError| match unsafe { error.as_ref() } {
                    Some(error) => finish(&events, &Failure::ns(error).event(), 1),
                    None => finish(&events, &Event::Stopped, 0),
                }));
                // SAFETY: on the VM's queue.
                unsafe { self.vm().stopWithCompletionHandler(&done) };
            }
        }
    }

    /// Plugs the raw image `disk` into the VM as a USB mass storage device.
    fn attach_usb(&self, disk: &Path, from: ConnectionId) {
        if self.state.get() != VmState::Running {
            return self.refuse(from, "the VM is not running");
        }
        let device = match usb_device(disk) {
            Ok(device) => device,
            Err(failure) => return self.events.answer(from, &failure.event()),
        };
        // SAFETY: on the VM's queue.
        let controller = unsafe { self.vm().usbControllers() }
            .firstObject()
            .expect("the configuration has a USB controller");
        let events = self.events.clone();
        // SAFETY: the framework passes nil or a valid error.
        let done = RcBlock::new(sendable(move |error: *mut NSError| match unsafe { error.as_ref() } {
            Some(error) => events.answer(from, &Failure::ns(error).event()),
            None => events.answer(from, &Event::UsbAttached),
        }));
        // SAFETY: on the VM's queue, with a new device.
        unsafe { controller.attachDevice_completionHandler(ProtocolObject::from_ref(&*device), &done) };
    }
}

fn start_options(provision: Option<Provision>) -> Result<Retained<VZMacOSVirtualMachineStartOptions>, Failure> {
    // SAFETY: new objects, set before use; the provisioning class is looked up before it is used.
    unsafe {
        let options = VZMacOSVirtualMachineStartOptions::new();
        if let Some(provision) = provision {
            if AnyClass::get(c"VZMacGuestProvisioningOptions").is_none() {
                return Err(Failure::Helper(
                    "guest provisioning needs macOS 27 or later on the host".to_owned(),
                ));
            }
            let guest = VZMacGuestProvisioningOptions::init(VZMacGuestProvisioningOptions::alloc());
            let user = NSString::from_str(&provision.user);
            guest.setFullName(&user);
            guest.setUsername(&user);
            guest.setPassword(&NSString::from_str(provision.password.expose()));
            guest.setLogsInAutomatically(true);
            guest.setEnablesRemoteLogin(true);
            options
                .setGuestProvisioningOptions_error(Some(&guest))
                .map_err(|e| Failure::ns(&e))?;
        }
        Ok(options)
    }
}

fn usb_device(disk: &Path) -> Result<Retained<VZUSBMassStorageDevice>, Failure> {
    // SAFETY: new objects over a file URL; the framework reports a file it cannot open as an error.
    let url = file_url(disk)?;
    unsafe {
        let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &url,
            false,
        )
        .map_err(|e| Failure::ns(&e))?;
        let configuration = VZUSBMassStorageDeviceConfiguration::initWithAttachment(
            VZUSBMassStorageDeviceConfiguration::alloc(),
            &attachment,
        );
        Ok(VZUSBMassStorageDevice::initWithConfiguration(
            VZUSBMassStorageDevice::alloc(),
            &configuration,
        ))
    }
}

define_class!(
    /// Ends the process when the VM ends on its own: the guest shut down, or the VM failed.
    // SAFETY: NSObject has no subclassing requirements, and `Delegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DevvmVzHelperDelegate"]
    struct Delegate {
        events: Events,
    }

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            finish(self.events(), &Event::Stopped, 0);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            finish(self.events(), &Failure::ns(error).event(), 1);
        }
    }
);

impl Delegate {
    fn new(events: Events, mtm: MainThreadMarker) -> Retained<Delegate> {
        let this = Delegate::alloc(mtm).set_ivars(objc2::Ivars::<Delegate> { events });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
