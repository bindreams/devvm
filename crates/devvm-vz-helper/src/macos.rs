//! The helper on an Apple-silicon Mac. The VM runs on the main dispatch queue, drained by the main thread's run loop,
//! as Virtualization.framework requires; the control socket is served on a thread of its own, which hands each
//! request to that queue.

#[path = "macos/bundle.rs"]
mod bundle;
#[path = "macos/configuration.rs"]
mod configuration;
#[path = "macos/control.rs"]
mod control;
#[path = "macos/failure.rs"]
mod failure;
#[path = "macos/install.rs"]
mod install;
#[path = "macos/machine.rs"]
mod machine;

use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use devvm_vz_helper::args::{self, Args};
use devvm_vz_helper::log;
use devvm_vz_helper::protocol::Request;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;

use control::{ConnectionId, Events, finish};
use failure::Failure;
use install::Install;
use machine::Machine;

pub fn main() -> ExitCode {
    let args = Args::parse();
    let mtm = MainThreadMarker::new().expect("`main` runs on the main thread");
    let (listener, events) = match control::listen(&args.control) {
        Ok(listening) => listening,
        Err(e) => {
            log!("devvm-vz-helper: cannot listen on {}: {e}", args.control.display());
            return ExitCode::from(1);
        }
    };
    let mode = match args.mode {
        args::Mode::Install(install) => Mode::Install(share(Install::new(args.vm, install, events.clone()), mtm)),
        args::Mode::Run(run) => match Machine::new(args.vm, run, events.clone(), mtm) {
            Ok(machine) => Mode::Run(share(machine, mtm)),
            Err(failure) => Mode::Failed {
                failure: Arc::new(failure),
                events: events.clone(),
            },
        },
    };
    let dispatching = events.clone();
    let served = control::serve(listener, events.clone(), move |line, from, ticket| {
        let mode = mode.clone();
        let events = dispatching.clone();
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
            match line {
                Ok(request) => mode.handle(request, from, mtm),
                Err(e) => events.refuse(from, &format!("not a request: {e}")),
            }
            drop(ticket);
        });
    });
    if let Err(e) = served {
        events.remove_socket();
        log!("devvm-vz-helper: cannot serve {}: {e}", args.control.display());
        return ExitCode::from(1);
    }
    // The main run loop drains the main queue on the main thread, as the framework's main-thread-only calls need.
    // `dispatch_main` would not: it ends the main thread and drains the queue on a worker. The process ends in
    // `control::finish`.
    NSRunLoop::mainRunLoop().run();
    unreachable!("the main run loop runs while the main queue has work to come")
}

/// A value shared by the main queue's work items.
type Shared<T> = Arc<MainThreadBound<T>>;

fn share<T>(value: T, mtm: MainThreadMarker) -> Shared<T> {
    Arc::new(MainThreadBound::new(value, mtm))
}

/// What the helper does: install macOS into the bundle, or run its VM.
#[derive(Clone)]
enum Mode {
    Install(Shared<Install>),
    Run(Shared<Machine>),
    /// The bundle's VM cannot be made: the first request is answered with why, and ends the helper.
    Failed {
        failure: Arc<Failure>,
        events: Events,
    },
}

impl Mode {
    /// Carries out `request`, which came on connection `from`.
    fn handle(&self, request: Request, from: ConnectionId, mtm: MainThreadMarker) {
        match self {
            Mode::Install(install) => install::handle(install, request, from, mtm),
            Mode::Run(machine) => Machine::handle(machine, request, from, mtm),
            Mode::Failed { failure, events } => finish(events, &failure.event(), 1),
        }
    }
}

/// The closure of a block handed to Virtualization.framework, which may release the block on any thread: what it
/// captures must be safe to drop there.
fn sendable<F: Send>(f: F) -> F {
    f
}
