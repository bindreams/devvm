//! An install: the restore image is read, the bundle gets the hardware model, machine identifier and auxiliary
//! storage of the image's most featureful configuration, and Virtualization.framework installs macOS onto `disk.img`,
//! reporting its progress. The process ends when the install does; an install that fails or ends on a `kill` request
//! removes the files it made.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};

use block2::RcBlock;
use devvm_vz_helper::protocol::{Event, Fraction, Provision, VmState};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, MainThreadMarker, define_class, msg_send};
use objc2_foundation::{
    NSData, NSDictionary, NSError, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSProgress,
    NSString, ns_string,
};
use objc2_virtualization::{VZMacHardwareModel, VZMacOSInstaller, VZMacOSRestoreImage, VZVirtualMachine};

use super::bundle::file_url;
use super::configuration::{Hardware, configuration};
use super::control::{ConnectionId, Events, finish};
use super::failure::Failure;
use super::machine::Machine;
use super::{Shared, sendable};

/// What a running install keeps alive.
pub(super) struct Running {
    _installer: Retained<VZMacOSInstaller>,
    _observer: Retained<ProgressObserver>,
}

/// What the restore image asks of the VM, read on whichever thread loaded it.
struct Requirements {
    model: Vec<u8>,
    cpus: usize,
    memory: u64,
}

/// Starts the install that the request from connection `from` asked for.
pub(super) fn start(
    shared: &Shared,
    ipsw: PathBuf,
    provision: Option<Provision>,
    from: ConnectionId,
    mtm: MainThreadMarker,
) {
    let machine = shared.get(mtm);
    if provision.is_some() {
        return machine.refuse(
            from,
            "an install is not provisioned; provision the first start of the installed bundle",
        );
    }
    if machine.state.get() != VmState::Created {
        return machine.refuse(from, "the install has already been started");
    }
    let url = match file_url(&ipsw) {
        Ok(url) => url,
        Err(failure) => return machine.events.answer(from, &failure.event()),
    };
    machine.state.set(VmState::Installing);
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

fn install(shared: &Shared, requirements: Requirements, mtm: MainThreadMarker) {
    let machine = shared.get(mtm);
    let args = &machine.args;
    if (args.cpus as usize) < requirements.cpus || args.memory_bytes() < requirements.memory {
        let failure = Failure::Helper(format!(
            "the restore image needs at least {} CPUs and {} MiB of memory",
            requirements.cpus,
            requirements.memory >> 20
        ));
        fail(machine, failure);
    }
    let ipsw = args.install.as_ref().expect("an install has a restore image");
    let prepared = prepare(machine, &requirements).and_then(|config| Ok((config, file_url(ipsw)?)));
    let (config, url) = match prepared {
        Ok(prepared) => prepared,
        Err(failure) => fail(machine, failure),
    };
    // SAFETY: on the main thread, with a validated configuration; the VM then operates on the main queue.
    let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };
    // SAFETY: on the VM's queue, with a file URL.
    let installer =
        unsafe { VZMacOSInstaller::initWithVirtualMachine_restoreImageURL(VZMacOSInstaller::alloc(), &vm, &url) };
    machine.adopt(vm);
    let observer = ProgressObserver::new(machine.events.clone());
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
        let machine = shared.get(MainThreadMarker::new().expect("the VM's completions run on its queue, the main one"));
        // SAFETY: the framework passes nil or a valid error.
        match unsafe { error.as_ref() } {
            Some(error) => fail(machine, Failure::ns(error)),
            None => finish(&machine.events, &Event::Installed, 0),
        }
    }));
    // SAFETY: on the VM's queue, once.
    unsafe { installer.installWithCompletionHandler(&done) };
    *machine.install.borrow_mut() = Some(Running {
        _installer: installer,
        _observer: observer,
    });
}

/// Ends an install that is running, as killed.
pub(super) fn abort(machine: &Machine) -> ! {
    fail(machine, Failure::Helper("install killed".to_owned()))
}

/// Ends the install with `failure`, once the files it made are removed. One that cannot be removed is named in the
/// error.
fn fail(machine: &Machine, mut failure: Failure) -> ! {
    for path in machine.install_made.borrow().iter() {
        if let Err(e) = std::fs::remove_file(path) {
            failure = failure.noted(&format!("cannot remove {}: {e}", path.display()));
        }
    }
    finish(&machine.events, &failure.event(), 1)
}

/// Gives the bundle the image's hardware model, a new machine identifier and new auxiliary storage, and configures
/// the VM over them.
fn prepare(
    machine: &Machine,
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
    let bundle = &machine.bundle;
    let made = |path: PathBuf| machine.install_made.borrow_mut().push(path);
    bundle.create_hardware(&model)?;
    made(bundle.hardware_file());
    let id = bundle.create_machine_id()?;
    made(bundle.machine_id_file());
    let aux = bundle.create_auxiliary_storage(&model, || made(bundle.aux()))?;
    configuration(
        &machine.args,
        &machine.bundle,
        &Hardware {
            model: &model,
            machine: &id,
            aux: &aux,
        },
    )
}

define_class!(
    /// Sends a `progress` event each time the install's progress passes a whole percent. Key-value observing calls it
    /// on whichever thread changed the progress.
    // SAFETY: NSObject has no subclassing requirements, and `ProgressObserver` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "DevvmVzHelperProgressObserver"]
    struct ProgressObserver {
        events: Events,
        /// The last whole percent sent.
        percent: AtomicI64,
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
            let Some(progress) = object.and_then(|object| object.downcast_ref::<NSProgress>()) else {
                return;
            };
            let fraction = progress.fractionCompleted();
            let percent = (fraction * 100.0).floor() as i64;
            if self.percent().fetch_max(percent, Ordering::Relaxed) < percent
                && let Some(fraction) = Fraction::new(fraction)
            {
                self.events().send(&Event::Progress { fraction });
            }
        }
    }

    unsafe impl NSObjectProtocol for ProgressObserver {}
);

impl ProgressObserver {
    fn new(events: Events) -> Retained<ProgressObserver> {
        let this = ProgressObserver::alloc().set_ivars(objc2::Ivars::<ProgressObserver> {
            events,
            percent: AtomicI64::new(-1),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
