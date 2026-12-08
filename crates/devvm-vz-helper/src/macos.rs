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
use devvm_vz_helper::args::Args;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;

use machine::Machine;

pub fn main() -> ExitCode {
    let args = Args::parse();
    let mtm = MainThreadMarker::new().expect("`main` runs on the main thread");
    let (listener, events) = match control::listen(&args.control) {
        Ok(listening) => listening,
        Err(e) => {
            eprintln!("devvm-vz-helper: cannot listen on {}: {e}", args.control.display());
            return ExitCode::from(1);
        }
    };
    let machine = match Machine::new(args, events.clone(), mtm) {
        Ok(machine) => machine,
        Err(failure) => {
            events.remove_socket();
            eprintln!("devvm-vz-helper: {failure}");
            return ExitCode::from(1);
        }
    };
    let machine: Shared = Arc::new(MainThreadBound::new(machine, mtm));
    control::serve(listener, events, move |line, from, ticket| {
        let machine = machine.clone();
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
            match line {
                Ok(request) => Machine::handle(&machine, request, from, mtm),
                Err(e) => machine.get(mtm).refuse(from, &format!("not a request: {e}")),
            }
            drop(ticket);
        });
    });
    // The main run loop drains the main queue on the main thread, as the framework's main-thread-only calls need.
    // `dispatch_main` would not: it ends the main thread and drains the queue on a worker. The process ends in
    // `control::finish`.
    NSRunLoop::mainRunLoop().run();
    unreachable!("the main run loop runs while the main queue has work to come")
}

/// A machine shared by the main queue's work items.
type Shared = Arc<MainThreadBound<Machine>>;

/// The closure of a block handed to Virtualization.framework, which may release the block on any thread: what it
/// captures must be safe to drop there.
fn sendable<F: Send>(f: F) -> F {
    f
}
