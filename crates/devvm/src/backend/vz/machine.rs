//! A `devvm-vz-helper` process as a `Machine`: launched frozen, resumed by a `start` over its control socket, found
//! again by identity.
//!
//! The helper's output goes to `vz-helper.log` in the instance directory; it is quoted in errors when the helper has
//! exited.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::backend::{PROGRAM, Started};
use super::control::{Request, Session, installed, started};
use crate::backend::qemu::machine::{printed_since, unreadable_log};
use crate::backend::qemu::qmp::QmpEndpoint;
use crate::backend::{
    Endpoint, FileClaim, Machine, MachineExit, MachineRecord, PRINTED_NOTHING, SshEndpoint, directory_of,
};
use crate::contain::VmProcess;
use crate::host::{Host, ProcessWatch};
use crate::progress::Progress;
use crate::store::lock::{FileLock, Mode};
use crate::{Error, ErrorKind, Result};

#[cfg(all(test, target_os = "macos"))]
#[path = "machine_macos_tests.rs"]
mod machine_macos_tests;
#[cfg(test)]
#[path = "machine_tests.rs"]
mod machine_tests;

/// What the helper wrote to its standard output and error: `vz-helper.log` in the instance directory.
pub(super) fn helper_log(dir: &Path) -> PathBuf {
    dir.join("vz-helper.log")
}

/// Returns once the VM that writes `serial_log` has ended, by the file's lock (see `devvm_vz_helper::protocol`). A file
/// that is not there was never a VM's.
pub(super) fn wait_for_vm_end(host: &'static dyn Host, progress: &dyn Progress, serial_log: &Path) -> Result<()> {
    if let Some(mut lock) = FileLock::open_existing_with_host(host, serial_log)? {
        lock.lock(
            Mode::Exclusive,
            &format!("the VM that writes {} to end", serial_log.display()),
            &mut |message| progress.message(message),
        )?;
    }
    Ok(())
}

pub(super) struct VzMachine {
    vm: VmProcess,
    record: MachineRecord,
    /// The record's claim: the file whose identity says the control socket is this machine's.
    claim: FileClaim,
    ssh: Vec<(Endpoint, SocketAddr)>,
    endpoint: QmpEndpoint,
    /// The process, so that a session blocked on a dead helper wakes.
    process: Arc<dyn ProcessWatch>,
    log: PathBuf,
    /// `None` for a machine found with `attach`: already running, and not this process's to contain.
    launch: Option<Launch>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
}

/// What only a machine this process launched has.
struct Launch {
    /// The helper's relay serves these once it runs.
    forwards: Vec<Endpoint>,
    /// What starts the VM.
    start: Request,
    /// Where this launch's output begins in the log.
    log_from: u64,
}

impl VzMachine {
    /// A machine this process just launched, frozen, from what its `start` knows; resuming it sends `start`.
    #[allow(clippy::too_many_arguments, reason = "each is one part of the launch it is told")]
    pub(super) fn launched(
        vm: VmProcess,
        started: Started,
        record: MachineRecord,
        claim: FileClaim,
        forwards: Vec<Endpoint>,
        start: Request,
        host: &'static dyn Host,
        progress: Arc<dyn Progress>,
    ) -> VzMachine {
        VzMachine {
            endpoint: QmpEndpoint::from_record(&record.control),
            process: started.watch,
            log: started.log,
            launch: Some(Launch {
                forwards,
                start,
                log_from: started.log_from,
            }),
            vm,
            record,
            claim,
            ssh: Vec::new(),
            host,
            progress,
        }
    }

    /// A machine that runs already, found from its record, whose `claim` is the record's.
    pub(super) fn attached(
        vm: VmProcess,
        process: Arc<dyn ProcessWatch>,
        record: MachineRecord,
        claim: FileClaim,
        host: &'static dyn Host,
        progress: Arc<dyn Progress>,
    ) -> Result<VzMachine> {
        let log = helper_log(directory_of(&record.serial_log, "the machine's serial log")?);
        Ok(VzMachine {
            endpoint: QmpEndpoint::from_record(&record.control),
            process,
            log,
            launch: None,
            ssh: record.ssh.iter().map(|e| (e.endpoint, e.addr)).collect(),
            vm,
            record,
            claim,
            host,
            progress,
        })
    }

    /// Sends the running helper `launch.start` over a new session, which it returns. A connect that fails is explained
    /// only once the helper has exited: a live one (another launch's claim) is not waited for.
    fn send_start(&self, launch: &Launch) -> Result<Session> {
        let connected = Session::connect(self.host, &self.endpoint, &self.claim, &self.process, &*self.progress);
        let mut session = match connected {
            Ok(session) => session,
            Err(e) if self.process.has_exited()? => return Err(self.explain(e, launch)),
            Err(e) => return Err(e),
        };
        session.send(&launch.start).map_err(|e| self.explain(e, launch))?;
        Ok(session)
    }

    /// Starts the VM, and returns the relay port the helper bound, if it relays.
    fn start(&self, launch: &Launch) -> Result<Option<u16>> {
        let mut session = self.send_start(launch)?;
        started(&mut || session.next()).map_err(|e| self.explain(e, launch))
    }

    /// Starts an install, telling `report` each fraction of it done, and returns once it has finished and the helper and
    /// its VM's process have exited.
    fn install(&mut self, report: &mut dyn FnMut(f64)) -> Result<()> {
        let Some(launch) = &self.launch else {
            return Err(Error::new(
                ErrorKind::Internal,
                "a machine found with attach is not an install",
            ));
        };
        self.vm.resume()?;
        let mut session = self.send_start(launch)?;
        installed(&mut || session.next(), report).map_err(|e| self.explain(e, launch))?;
        drop(session);
        self.await_end()
    }

    /// `error` with what the helper printed in `launch`, when the error means the helper closed the session
    /// (`ConnectionLost`): this waits for the exit before it reads the log. Any other error says nothing of the
    /// process, which may be alive.
    fn explain(&self, error: Error, launch: &Launch) -> Error {
        if error.kind() != ErrorKind::ConnectionLost {
            return error;
        }
        if let Err(wait) = self.vm.wait() {
            return error
                .with_step_naming(&wait, |wait| {
                    format!("waiting for the {PROGRAM} to exit failed ({wait})")
                })
                .with_serial_log(&self.record.serial_log);
        }
        let mut error = error
            .with_context(ErrorKind::ConnectionLost, format!("the {PROGRAM} exited"))
            .with_serial_log(&self.record.serial_log);
        let output = match printed_since(&self.log, launch.log_from) {
            Ok(text) if text.is_empty() => PRINTED_NOTHING.to_owned(),
            Ok(text) => text,
            Err(e) => unreadable_log(&e),
        };
        error.append_tail(&format!("the {PROGRAM}'s output ({})", self.log.display()), &output);
        error
    }

    fn remove_leftovers(&self) {
        let mut warn = |text: String| self.progress.warn(&text);
        self.record.remove_leftovers(self.host, &mut warn);
    }
}

/// A helper launched to install macOS into a bundle ([`super::backend::VzBackend::launch_install`]), frozen until
/// [`VzInstall::run`].
pub(crate) struct VzInstall {
    machine: VzMachine,
}

impl VzInstall {
    pub(super) fn new(machine: VzMachine) -> VzInstall {
        VzInstall { machine }
    }

    pub(crate) fn record(&self) -> MachineRecord {
        self.machine.record()
    }

    /// Lets the helper run and installs, telling `report` each fraction done; returns once the install has finished and
    /// the helper and its VM's process have exited. An install the helper fails is its error; a helper that exits first
    /// fails with its output.
    pub(crate) fn run(&mut self, report: &mut dyn FnMut(f64)) -> Result<()> {
        self.machine.install(report)
    }

    /// Kills the helper, which ends its VM, and returns once its VM's process has exited too.
    pub(crate) fn kill(&mut self) -> Result<()> {
        self.machine.kill()
    }
}

impl Machine for VzMachine {
    fn record(&self) -> MachineRecord {
        self.record.clone()
    }

    fn ssh_endpoints(&self) -> &[(Endpoint, SocketAddr)] {
        &self.ssh
    }

    fn serial_log(&self) -> &Path {
        &self.record.serial_log
    }

    /// Lets the helper run, asks it to start the VM, and returns once the VM runs and the relay's loopback port is
    /// bound. A start the helper refuses is its error (the two-VM limit is `Unavailable`); a helper that exits first
    /// fails with its output.
    fn resume(&mut self) -> Result<()> {
        let Some(launch) = &self.launch else {
            return Err(Error::new(
                ErrorKind::Internal,
                "a machine found with attach already runs and cannot be resumed",
            ));
        };
        self.vm.resume()?;
        let relay = self.start(launch)?;
        let mut ssh = Vec::new();
        for endpoint in &launch.forwards {
            let Some(port) = relay.filter(|_| *endpoint == Endpoint::Normal) else {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("the {PROGRAM} relays no port for the {endpoint:?} endpoint"),
                ));
            };
            ssh.push((*endpoint, SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        }
        self.record.ssh = ssh
            .iter()
            .map(|(endpoint, addr)| SshEndpoint {
                endpoint: *endpoint,
                addr: *addr,
            })
            .collect();
        self.ssh = ssh;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        match self.launch {
            Some(_) => self.vm.release(),
            None => Ok(()),
        }
    }

    /// The status, with what the helper printed in this launch when it failed.
    fn try_wait(&self) -> Result<Option<MachineExit>> {
        let Some(status) = self.vm.try_wait()? else {
            return Ok(None);
        };
        // A machine found with `attach` does not know where its launch's output begins; `vm.try_wait` refuses it.
        let output = match &self.launch {
            Some(launch) if !status.success() => {
                printed_since(&self.log, launch.log_from).unwrap_or_else(|e| unreadable_log(&e))
            }
            _ => String::new(),
        };
        Ok(Some(MachineExit { status, output }))
    }

    /// `NotSupported`: Virtualization.framework's stop request opens loginwindow's Shut Down dialog, which nothing
    /// headless answers. A macOS guest is shut down from inside ([`crate::guest::Shutdown::Command`]).
    fn shutdown(&mut self) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotSupported,
            "a macOS VM has no power button devvm can press; the guest shuts itself down",
        ))
    }

    /// The helper exits once its VM has stopped; this returns once its VM's process has exited too
    /// ([`wait_for_vm_end`]).
    fn await_end(&mut self) -> Result<()> {
        self.vm.wait()?;
        wait_for_vm_end(self.host, &*self.progress, &self.record.serial_log)?;
        self.remove_leftovers();
        Ok(())
    }

    /// Kills the helper, which ends its VM, and returns once its VM's process has exited too ([`wait_for_vm_end`]).
    fn kill(&mut self) -> Result<()> {
        self.vm.kill()?;
        wait_for_vm_end(self.host, &*self.progress, &self.record.serial_log)?;
        self.remove_leftovers();
        Ok(())
    }
}
