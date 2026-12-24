//! An install: the restore image is read, the bundle gets the hardware model, machine identifier and auxiliary
//! storage of the image's most featureful configuration, and Virtualization.framework installs macOS onto `disk.img`,
//! reporting its progress. The process ends when the install does; an install that fails or is killed by a `kill`
//! request removes the files it made.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;

use block2::RcBlock;
use devvm_vz_helper::args::{self, Vm};
use devvm_vz_helper::failure::Failure;
use devvm_vz_helper::log;
use devvm_vz_helper::protocol::{Event, Fraction, Provision, Request, VmState};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, MainThreadMarker, define_class, msg_send};
use objc2_foundation::{
    NSData, NSDictionary, NSError, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSProgress,
    NSString, ns_string,
};
use objc2_virtualization::{VZMacHardwareModel, VZMacOSInstaller, VZMacOSRestoreImage, VZVirtualMachine};

use super::bundle::{Bundle, file_url};
use super::configuration::{Hardware, configuration};
use super::control::{ConnectionId, Events, finish, finish_killed};
use super::{Shared, sendable};

pub(super) struct Install {
    spec: Vm,
    bundle: Bundle,
    ipsw: PathBuf,
    events: Events,
    state: Cell<State>,
    /// The files the install has made in the bundle, removed if it does not finish.
    made: RefCell<Vec<PathBuf>>,
    running: RefCell<Option<Running>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Created,
    Installing,
}

/// What a running install keeps alive until it ends.
struct Running {
    _vm: Retained<VZVirtualMachine>,
    _installer: Retained<VZMacOSInstaller>,
    _observer: Retained<ProgressObserver>,
}

/// What the restore image asks of the VM, read on whichever thread loaded it.
struct Requirements {
    model: Vec<u8>,
    cpus: usize,
    memory: u64,
}

impl Install {
    pub(super) fn new(spec: Vm, install: args::Install, events: Events) -> Install {
        Install {
            bundle: Bundle::new(spec.bundle.clone()),
            spec,
            ipsw: install.ipsw,
            events,
            state: Cell::new(State::Created),
            made: RefCell::new(Vec::new()),
            running: RefCell::new(None),
        }
    }

    /// Ends the install at once, and the process with it.
    fn kill(&self) {
        match self.state.get() {
            State::Created => finish_killed(&self.events, &Event::Stopped, 0),
            State::Installing => {
                let killed = undo(self, Failure::Helper("install killed".to_owned()));
                finish_killed(&self.events, &killed.event(), 1)
            }
        }
    }
}

/// Carries out `request`, which came on connection `from`.
pub(super) fn handle(shared: &Shared<Install>, request: Request, from: ConnectionId, mtm: MainThreadMarker) {
    let this = shared.get(mtm);
    match request {
        Request::Start { provision } => start(shared, provision, from, mtm),
        Request::Kill => this.kill(),
        Request::State => this.events.answer(
            from,
            &Event::State {
                state: match this.state.get() {
                    State::Created => VmState::Created,
                    State::Installing => VmState::Installing,
                },
                relay: None,
            },
        ),
        Request::AttachUsb { .. } => this.events.refuse(from, "the VM is not running"),
    }
}

/// Starts the install that the request from connection `from` asked for.
fn start(shared: &Shared<Install>, provision: Option<Provision>, from: ConnectionId, mtm: MainThreadMarker) {
    let this = shared.get(mtm);
    if provision.is_some() {
        return this.events.refuse(
            from,
            "an install is not provisioned; provision the first start of the installed bundle",
        );
    }
    if this.state.get() != State::Created {
        return this.events.refuse(from, "the install has already been started");
    }
    let url = match file_url(&this.ipsw) {
        Ok(url) => url,
        Err(failure) => return this.events.answer(from, &failure.event()),
    };
    this.state.set(State::Installing);
    let shared = shared.clone();
    let loaded = RcBlock::new(sendable(move |image: *mut VZMacOSRestoreImage, error: *mut NSError| {
        // SAFETY: the framework passes a valid image or a valid error, the other nil.
        let found = unsafe { requirements(image.as_ref(), error.as_ref()) };
        let shared = shared.clone();
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
            match found {
                Ok(requirements) => install(&shared, requirements, mtm),
                Err(failure) => fail(shared.get(mtm), failure),
            }
        });
    }));
    // SAFETY: a file URL, and a completion that may run on any thread.
    unsafe { VZMacOSRestoreImage::loadFileURL_completionHandler(&url, &loaded) };
}

/// # Safety
///
/// `image` and `error` are what `loadFileURL:completionHandler:` passed.
unsafe fn requirements(image: Option<&VZMacOSRestoreImage>, error: Option<&NSError>) -> Result<Requirements, Failure> {
    if let Some(error) = error {
        return Err(Failure::ns(error));
    }
    let image = image.expect("a restore image that loaded without an error");
    // SAFETY: plain property reads of a loaded image.
    unsafe {
        let configuration = image
            .mostFeaturefulSupportedConfiguration()
            .ok_or_else(|| Failure::Helper("this Mac cannot install the restore image".to_owned()))?;
        Ok(Requirements {
            model: configuration.hardwareModel().dataRepresentation().to_vec(),
            cpus: configuration.minimumSupportedCPUCount(),
            memory: configuration.minimumSupportedMemorySize(),
        })
    }
}

fn install(shared: &Shared<Install>, requirements: Requirements, mtm: MainThreadMarker) {
    let this = shared.get(mtm);
    if (this.spec.cpus as usize) < requirements.cpus || this.spec.memory_bytes() < requirements.memory {
        let failure = Failure::Helper(format!(
            "the restore image needs at least {} CPUs and {} MiB of memory",
            requirements.cpus,
            requirements.memory >> 20
        ));
        fail(this, failure);
    }
    let prepared = prepare(this, &requirements).and_then(|config| Ok((config, file_url(&this.ipsw)?)));
    let (config, url) = match prepared {
        Ok(prepared) => prepared,
        Err(failure) => fail(this, failure),
    };
    // SAFETY: on the main thread, with a validated configuration; the VM then operates on the main queue.
    let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };
    // SAFETY: on the VM's queue, with a file URL.
    let installer =
        unsafe { VZMacOSInstaller::initWithVirtualMachine_restoreImageURL(VZMacOSInstaller::alloc(), &vm, &url) };
    let observer = ProgressObserver::new(this.events.clone());
    // SAFETY: the observer outlives the installer's progress: both live until the process ends.
    unsafe {
        installer.progress().addObserver_forKeyPath_options_context(
            &observer,
            ns_string!("fractionCompleted"),
            NSKeyValueObservingOptions::empty(),
            std::ptr::null_mut(),
        );
    }
    let shared = shared.clone();
    let done = RcBlock::new(sendable(move |error: *mut NSError| {
        let this = shared.get(MainThreadMarker::new().expect("the VM's completions run on its queue, the main one"));
        // SAFETY: the framework passes nil or a valid error.
        match unsafe { error.as_ref() } {
            Some(error) => fail(this, Failure::ns(error)),
            None => finish(&this.events, &Event::Installed, 0),
        }
    }));
    // SAFETY: on the VM's queue, once.
    unsafe { installer.installWithCompletionHandler(&done) };
    *this.running.borrow_mut() = Some(Running {
        _vm: vm,
        _installer: installer,
        _observer: observer,
    });
}

/// Ends the install with `failure`, once the files it made are removed ([`undo`]).
fn fail(install: &Install, failure: Failure) -> ! {
    finish(&install.events, &undo(install, failure).event(), 1)
}

/// Removes the files the install made. Returns `failure`, naming each that cannot be removed.
fn undo(install: &Install, mut failure: Failure) -> Failure {
    for path in install.made.borrow().iter() {
        if let Err(e) = std::fs::remove_file(path) {
            failure = failure.noted(&format!("cannot remove {}: {e}", path.display()));
        }
    }
    failure
}

/// Gives the bundle the image's hardware model, a new machine identifier and new auxiliary storage, and configures
/// the VM over them.
fn prepare(
    install: &Install,
    requirements: &Requirements,
) -> Result<Retained<objc2_virtualization::VZVirtualMachineConfiguration>, Failure> {
    // SAFETY: the data came from the framework's own hardware model.
    let model = unsafe {
        VZMacHardwareModel::initWithDataRepresentation(
            VZMacHardwareModel::alloc(),
            &NSData::with_bytes(&requirements.model),
        )
    }
    .expect("the restore image's own hardware model");
    let bundle = &install.bundle;
    let made = |path: PathBuf| install.made.borrow_mut().push(path);
    bundle.create_hardware(&model)?;
    made(bundle.hardware_file());
    let id = bundle.create_machine_id()?;
    made(bundle.machine_id_file());
    let aux = bundle.create_auxiliary_storage(&model, || made(bundle.aux()))?;
    configuration(
        &install.spec,
        &[],
        bundle,
        &Hardware {
            model: &model,
            machine: &id,
            aux: &aux,
        },
    )
}

define_class!(
    /// Hands the install's progress to [`Events::progress`] each time it changes. Key-value observing calls it on
    /// whichever thread changed the progress.
    // SAFETY: NSObject has no subclassing requirements, and `ProgressObserver` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "DevvmVzHelperProgressObserver"]
    struct ProgressObserver {
        events: Events,
    }

    impl ProgressObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            _key_path: Option<&NSString>,
            object: Option<&AnyObject>,
            _change: Option<&NSDictionary<NSString, AnyObject>>,
            _context: *mut c_void,
        ) {
            let progress = object
                .and_then(|object| object.downcast_ref::<NSProgress>())
                .expect("the observer is registered on the installer's progress only");
            let fraction = progress.fractionCompleted();
            match Fraction::new(fraction) {
                Some(fraction) => self.events().progress(fraction),
                None => log!("devvm-vz-helper: install progress out of range: {fraction}"),
            }
        }
    }

    unsafe impl NSObjectProtocol for ProgressObserver {}
);

impl ProgressObserver {
    fn new(events: Events) -> Retained<ProgressObserver> {
        let this = ProgressObserver::alloc().set_ivars(objc2::Ivars::<ProgressObserver> { events });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
