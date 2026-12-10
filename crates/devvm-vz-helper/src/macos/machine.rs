//! The VM of a bundle and the requests that drive it. Everything here runs on the main queue.

use std::cell::{Cell, RefCell};
use std::path::Path;

use block2::RcBlock;
use devvm_vz_helper::args::{Run, Vm};
use devvm_vz_helper::leases::LEASES;
use devvm_vz_helper::protocol::{Event, Provision, Request, VmState};
use devvm_vz_helper::relay::{LeaseBaseline, Relay, SSH_PORT};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSError, NSString};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZErrorCode, VZMacGuestProvisioningOptions, VZMacOSVirtualMachineStartOptions,
    VZUSBMassStorageDevice, VZUSBMassStorageDeviceConfiguration, VZVirtualMachine, VZVirtualMachineDelegate,
    VZVirtualMachineState,
};

use super::bundle::{Bundle, file_url};
use super::configuration::{Hardware, configuration};
use super::control::{ConnectionId, Events, finish};
use super::failure::{Failure, is_vz_error};
use super::{Shared, sendable};

pub(super) struct Machine {
    events: Events,
    bundle: Bundle,
    vm: Retained<VZVirtualMachine>,
    state: Cell<State>,
    relay: RefCell<SshRelay>,
    /// The VM's delegate, which it does not retain.
    _delegate: Retained<Delegate>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Created,
    /// `killed`: a `kill` came while the VM started, and the start's completion carries it out.
    Starting {
        killed: bool,
    },
    Running,
    /// A `kill` is stopping the VM.
    Killing,
}

impl State {
    fn wire(self) -> VmState {
        match self {
            State::Created => VmState::Created,
            State::Starting { .. } => VmState::Starting,
            State::Running | State::Killing => VmState::Running,
        }
    }
}

enum SshRelay {
    /// Not asked for.
    Off,
    /// Asked for, and started once the VM runs: the guest's lease before its VM started.
    Pending(LeaseBaseline),
    Running(Relay),
}

impl Machine {
    /// The bundle's VM, made now, so a bundle or configuration that cannot run fails before the control socket answers.
    pub(super) fn new(spec: Vm, run: Run, events: Events, mtm: MainThreadMarker) -> Result<Machine, Failure> {
        let bundle = Bundle::new(spec.bundle.clone());
        let model = bundle.hardware()?;
        let id = bundle.machine_id()?;
        let aux = bundle.auxiliary_storage()?;
        let hardware = Hardware {
            model: &model,
            machine: &id,
            aux: &aux,
        };
        let config = configuration(&spec, &run.disks, &bundle, &hardware)?;
        let relay = match run.relay {
            false => SshRelay::Off,
            true => SshRelay::Pending(
                LeaseBaseline::read(Path::new(LEASES), id.mac)
                    .map_err(|e| Failure::Helper(format!("cannot read {LEASES}: {e}")))?,
            ),
        };
        // SAFETY: on the main thread, with a validated configuration; the VM then operates on the main queue.
        let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };
        let delegate = Delegate::new(events.clone(), bundle.clone(), mtm);
        // SAFETY: the delegate lives as long as the machine, which holds it.
        unsafe { vm.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
        Ok(Machine {
            events,
            bundle,
            vm,
            state: Cell::new(State::Created),
            relay: RefCell::new(relay),
            _delegate: delegate,
        })
    }

    /// Carries out `request`, which came on connection `from`.
    pub(super) fn handle(shared: &Shared<Machine>, request: Request, from: ConnectionId, mtm: MainThreadMarker) {
        let this = shared.get(mtm);
        match request {
            Request::Start { provision } => this.start(shared, provision, from),
            Request::Kill => this.kill(shared),
            Request::State => this.events.answer(
                from,
                &Event::State {
                    state: this.state.get().wire(),
                    relay: match &*this.relay.borrow() {
                        SshRelay::Running(relay) => Some(relay.port()),
                        SshRelay::Off | SshRelay::Pending(_) => None,
                    },
                },
            ),
            Request::AttachUsb { disk } => this.attach_usb(&disk, from),
        }
    }

    fn start(&self, shared: &Shared<Machine>, provision: Option<Provision>, from: ConnectionId) {
        if self.state.get() != State::Created {
            return self.events.refuse(from, "the VM has already been started");
        }
        let options = match start_options(provision) {
            Ok(options) => options,
            Err(failure) => return self.events.answer(from, &failure.event()),
        };
        self.state.set(State::Starting { killed: false });
        let shared = shared.clone();
        let done = RcBlock::new(sendable(move |error: *mut NSError| {
            let mtm = MainThreadMarker::new().expect("the VM's completions run on its queue, the main one");
            // SAFETY: the framework passes nil or a valid error.
            shared.get(mtm).started(&shared, unsafe { error.as_ref() }, from);
        }));
        // SAFETY: on the VM's queue, from `created`.
        unsafe { self.vm.startWithOptions_completionHandler(&options, &done) };
    }

    fn started(&self, shared: &Shared<Machine>, error: Option<&NSError>, from: ConnectionId) {
        if let Some(error) = error {
            finish(&self.events, &Failure::ns(error).event(), 1);
        }
        if self.state.get() == (State::Starting { killed: true }) {
            return self.stop(shared);
        }
        let mut relay = self.relay.borrow_mut();
        match std::mem::replace(&mut *relay, SshRelay::Off) {
            SshRelay::Pending(baseline) => match Relay::start(baseline, SSH_PORT) {
                Ok(started) => {
                    self.events.answer(from, &Event::Relay { port: started.port() });
                    *relay = SshRelay::Running(started);
                }
                Err(e) => {
                    let failure = Failure::Helper(format!("cannot start the SSH relay: {e}"));
                    finish(&self.events, &failure.event(), 1);
                }
            },
            unchanged => *relay = unchanged,
        }
        drop(relay);
        self.state.set(State::Running);
        self.events.answer(from, &Event::Running);
    }

    /// Stops the VM at once, and ends the process. A VM that is starting is stopped once it has started.
    fn kill(&self, shared: &Shared<Machine>) {
        match self.state.get() {
            State::Created => stopped(&self.events, &self.bundle),
            State::Starting { .. } => self.state.set(State::Starting { killed: true }),
            State::Running => self.stop(shared),
            State::Killing => {}
        }
    }

    /// Stops the VM, which has started; the stop's completion ends the process.
    fn stop(&self, shared: &Shared<Machine>) {
        self.state.set(State::Killing);
        // SAFETY: on the VM's queue.
        if !unsafe { self.vm.canStop() } {
            // SAFETY: a property read on the VM's queue.
            let state = unsafe { self.vm.state() };
            debug_assert!(state == VZVirtualMachineState::Stopped || state == VZVirtualMachineState::Error);
            // The VM has ended on its own: the delegate's report of it ends the process.
            return;
        }
        let shared = shared.clone();
        let done = RcBlock::new(sendable(move |error: *mut NSError| {
            let this = shared.get(MainThreadMarker::new().expect("the VM's completions run on the main queue"));
            // SAFETY: the framework passes nil or a valid error.
            match unsafe { error.as_ref() } {
                Some(error) if !this.stopped_anyway(error) => finish(&this.events, &Failure::ns(error).event(), 1),
                _ => stopped(&this.events, &this.bundle),
            }
        }));
        // SAFETY: on the VM's queue, which can stop the VM.
        unsafe { self.vm.stopWithCompletionHandler(&done) };
    }

    /// Whether a stop that failed with `error` found the VM ended: the guest stopped it first, or it failed.
    fn stopped_anyway(&self, error: &NSError) -> bool {
        // SAFETY: a property read on the VM's queue.
        let state = unsafe { self.vm.state() };
        state == VZVirtualMachineState::Stopped
            || state == VZVirtualMachineState::Error
            || is_vz_error(error, VZErrorCode::InvalidVirtualMachineStateTransition)
    }

    /// Plugs the raw image `disk` into the VM as a USB mass storage device.
    fn attach_usb(&self, disk: &Path, from: ConnectionId) {
        if self.state.get() != State::Running {
            return self.events.refuse(from, "the VM is not running");
        }
        let device = match usb_device(disk) {
            Ok(device) => device,
            Err(failure) => return self.events.answer(from, &failure.event()),
        };
        // SAFETY: on the VM's queue.
        let controller = unsafe { self.vm.usbControllers() }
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

/// Ends the process with `stopped` once the VM's process has let the bundle go.
fn stopped(events: &Events, bundle: &Bundle) -> ! {
    match bundle.wait_until_released() {
        Ok(()) => finish(events, &Event::Stopped, 0),
        Err(failure) => finish(events, &failure.event(), 1),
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
            // Guest programs get a logged-in GUI session, as macOS CI images provide.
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
        bundle: Bundle,
    }

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            stopped(self.events(), self.bundle());
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            finish(self.events(), &Failure::ns(error).event(), 1);
        }
    }
);

impl Delegate {
    fn new(events: Events, bundle: Bundle, mtm: MainThreadMarker) -> Retained<Delegate> {
        let this = Delegate::alloc(mtm).set_ivars(objc2::Ivars::<Delegate> { events, bundle });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
