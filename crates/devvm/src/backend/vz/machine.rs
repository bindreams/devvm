//! A `devvm-vz-helper` process as a `Machine`: launched frozen, resumed by a `start` over its control socket, found
//! again by identity.
//!
//! The helper's output goes to `vz-helper.log` in the instance directory; it is quoted in errors when the helper has
//! exited.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::backend::{PROGRAM, Started};
use super::control::{Request, Session, installed, started, usb_attached};
use super::ending;
use crate::access::RequestError;
use crate::backend::qemu::machine::{printed_since, unreadable_log};
use crate::backend::qemu::qmp::QmpEndpoint;
use crate::backend::{
    AwaitEndOutcome, Endpoint, FileClaim, KillOutcome, MACOS_PROCESS_END_BOUND, Machine, MachineExit, MachineRecord,
    PRINTED_NOTHING, RequestBounds, SshEndpoint, directory_of, process_remains,
};
use crate::contain::VmProcess;
use crate::host::watch::RETRY;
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

/// Waits until the VM that writes `serial_log` has ended, by the file's lock (see `devvm_vz_helper::protocol`), however
/// long that takes. A file that is not there was never a VM's.
pub(super) fn wait_for_vm_end(host: &'static dyn Host, progress: &dyn Progress, serial_log: &Path) -> Result<()> {
    let Some(mut lock) = FileLock::open_existing_with_host(host, serial_log)? else {
        return Ok(());
    };
    lock.lock(Mode::Exclusive, &end_of_vm(serial_log), &mut |message| {
        progress.message(message)
    })
}

/// [`wait_for_vm_end`] given up on at `deadline`: whether the VM has ended. A deadline that has passed already still
/// looks once.
pub(super) fn wait_for_vm_end_by(
    host: &'static dyn Host,
    progress: &dyn Progress,
    serial_log: &Path,
    deadline: Instant,
) -> Result<bool> {
    let Some(mut lock) = FileLock::open_existing_with_host(host, serial_log)? else {
        return Ok(true);
    };
    lock.lock_while(
        Mode::Exclusive,
        &end_of_vm(serial_log),
        &mut |message| progress.message(message),
        // The OS has no lock wait with a limit, so this looks again after each pause.
        Some(&mut || {
            let passed = Instant::now() >= deadline;
            if !passed {
                std::thread::sleep(RETRY);
            }
            Ok(passed)
        }),
    )
}

/// What a wait for the VM that writes `serial_log` is said to wait for.
fn end_of_vm(serial_log: &Path) -> String {
    format!("the VM that writes {} to end", serial_log.display())
}

/// A helper process and its control socket: what a run and an install share.
pub(super) struct Helper {
    vm: VmProcess,
    record: MachineRecord,
    /// The record's claim: the file whose identity says the control socket is this machine's.
    claim: FileClaim,
    endpoint: QmpEndpoint,
    /// The process, so that a session blocked on a dead helper wakes.
    process: Arc<dyn ProcessWatch>,
    log: PathBuf,
    /// Where this launch's output begins in `log`. `None` for a helper that another process launched: which part is its
    /// own is not known.
    log_from: Option<u64>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
}

/// A helper this process launched, frozen: resuming it sends `start`.
pub(super) struct Launched {
    pub helper: Helper,
    pub start: Request,
}

impl Helper {
    /// The helper `vm` that `started` watches, whose `claim` is the record's.
    pub(super) fn launched(
        vm: VmProcess,
        started: Started,
        record: MachineRecord,
        claim: FileClaim,
        host: &'static dyn Host,
        progress: Arc<dyn Progress>,
    ) -> Helper {
        Helper {
            endpoint: QmpEndpoint::from_record(&record.control),
            process: started.watch,
            log: started.log,
            log_from: Some(started.log_from),
            vm,
            record,
            claim,
            host,
            progress,
        }
    }

    /// Lets the frozen helper run and sends it `start` over a new session, which it returns.
    fn resume_with(&mut self, start: &Request) -> Result<Session> {
        self.vm.resume()?;
        self.send(start)
    }

    /// Sends `request` over a new session, which it returns. A connect that fails is explained only once the helper has
    /// exited: a live one (another launch's claim) is not waited for.
    fn send(&self, request: &Request) -> Result<Session> {
        let connected = Session::connect(self.host, &self.endpoint, &self.claim, &self.process, &*self.progress);
        let mut session = match connected {
            Ok(session) => session,
            Err(e) if self.process.has_exited()? => return Err(self.explain(e)),
            Err(e) => return Err(e),
        };
        session.send(request).map_err(|e| self.explain(e))?;
        Ok(session)
    }

    /// `error` with what the helper printed in this launch, when the error means the helper closed the session
    /// (`ConnectionLost`): this waits for the exit before it reads the log. Any other error says nothing of the
    /// process, which may be alive.
    fn explain(&self, error: Error) -> Error {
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
        self.with_output(error.with_context(ErrorKind::ConnectionLost, format!("the {PROGRAM} exited")))
    }

    /// `error` of a helper that has exited, with the serial log and what the helper printed in this launch; the helper
    /// log's path when this launch's part of it is unknown.
    fn with_output(&self, error: Error) -> Error {
        let mut error = error.with_serial_log(&self.record.serial_log);
        let Some(log_from) = self.log_from else {
            return error.with_step(format_args!("its output is in {}", self.log.display()));
        };
        let output = match printed_since(&self.log, log_from) {
            Ok(text) if text.is_empty() => PRINTED_NOTHING.to_owned(),
            Ok(text) => text,
            Err(e) => unreadable_log(&e),
        };
        error.append_tail(&format!("the {PROGRAM}'s output ({})", self.log.display()), &output);
        error
    }

    /// Waits for the helper's exit. The inner error is that its VM failed, or that the helper did not say how it ended
    /// ([`ending`]): what the guest still had to write may be lost. The outer one is that the wait failed.
    fn check_ending(&self) -> Result<Result<()>> {
        // The status is not looked at: only the process that launched the helper is told it.
        self.vm.wait_for_status()?;
        let serial_log = &self.record.serial_log;
        Ok(match ending::read(&ending::ending_file(serial_log), &*self.progress) {
            Some(ended) => ended.map_err(|error| error.with_serial_log(serial_log)),
            None => Err(self.with_output(Error::new(
                ErrorKind::Io,
                format!("the {PROGRAM} ended without saying how"),
            ))),
        })
    }

    /// The helper exits once its VM has stopped; this returns once its VM's process has exited too
    /// ([`wait_for_vm_end`]). A VM that failed is an error at once ([`Helper::check_ending`]), its process and the
    /// leftovers left to [`Helper::kill`].
    fn await_end(&mut self) -> Result<()> {
        self.check_ending()??;
        self.await_process_end(None).map(drop)
    }

    /// [`Helper::await_end`], which gives macOS `bound` from the helper's exit to end its process for the VM; one that
    /// remains then is [`process_remains`].
    fn await_end_within(&mut self, bound: Duration) -> Result<()> {
        self.check_ending()??;
        if self.await_process_end(Some(Instant::now() + bound))? {
            Ok(())
        } else {
            Err(process_remains(&self.record.serial_log))
        }
    }

    fn await_end_by(&mut self, deadline: Instant) -> Result<AwaitEndOutcome> {
        if !self.vm.wait_until(deadline)? {
            return Ok(AwaitEndOutcome::StillRunning);
        }
        if let Err(failure) = self.check_ending()? {
            return Ok(AwaitEndOutcome::Failed(failure));
        }
        Ok(if self.await_process_end(Some(deadline))? {
            AwaitEndOutcome::Ended
        } else {
            AwaitEndOutcome::ProcessRemains
        })
    }

    /// Kills the helper, which ends its VM, and waits for its VM's process until `deadline`.
    fn kill(&mut self, deadline: Option<Instant>) -> Result<KillOutcome> {
        self.vm.kill()?;
        Ok(if self.await_process_end(deadline)? {
            KillOutcome::Ended
        } else {
            KillOutcome::ProcessRemains
        })
    }

    /// Waits until `deadline` (`None` is no limit) for macOS's process for the VM of this helper, which has exited; whether
    /// that has ended. The leftovers then go.
    fn await_process_end(&self, deadline: Option<Instant>) -> Result<bool> {
        let serial_log = &self.record.serial_log;
        let ended = match deadline {
            None => wait_for_vm_end(self.host, &*self.progress, serial_log).map(|()| true)?,
            Some(deadline) => wait_for_vm_end_by(self.host, &*self.progress, serial_log, deadline)?,
        };
        if ended {
            self.record
                .remove_leftovers(self.host, &mut |text: String| self.progress.warn(&text));
        }
        Ok(ended)
    }
}

/// A helper running a bundle's VM.
pub(crate) struct VzMachine {
    helper: Helper,
    /// `None` for a machine found with `attach`: already running, and not this process's to contain.
    launch: Option<Launch>,
}

/// What only a machine this process launched has.
struct Launch {
    /// The helper's relay serves these once it runs.
    forwards: Vec<Endpoint>,
    start: Request,
}

impl VzMachine {
    /// A machine this process just launched, frozen, whose relay serves `forwards`.
    pub(super) fn launched(launched: Launched, forwards: Vec<Endpoint>) -> VzMachine {
        VzMachine {
            helper: launched.helper,
            launch: Some(Launch {
                forwards,
                start: launched.start,
            }),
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
            helper: Helper {
                endpoint: QmpEndpoint::from_record(&record.control),
                process,
                log,
                log_from: None,
                vm,
                record,
                claim,
                host,
                progress,
            },
            launch: None,
        })
    }
}

impl VzMachine {
    /// Plugs the raw image `disk` into the running VM as a USB mass storage device, and returns once the VM has it. A
    /// path that is not UTF-8 is `NotSupported`: the protocol carries text. A disk the helper cannot attach is its
    /// error; a helper that has exited fails with its output.
    pub(crate) fn attach_usb(&mut self, disk: &Path) -> Result<()> {
        let Some(path) = disk.to_str() else {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!("the {PROGRAM} takes only UTF-8 paths, not {}", disk.display()),
            ));
        };
        let request = Request::AttachUsb { disk: path.to_owned() };
        let mut session = self.helper.send(&request)?;
        usb_attached(&mut || session.next()).map_err(|e| self.helper.explain(e))
    }
}

/// A helper launched to install macOS into a bundle ([`super::backend::VzBackend::launch_install`]), frozen until
/// [`VzInstall::run`].
pub(crate) struct VzInstall {
    helper: Helper,
    start: Request,
}

impl VzInstall {
    pub(super) fn new(launched: Launched) -> VzInstall {
        VzInstall {
            helper: launched.helper,
            start: launched.start,
        }
    }

    pub(crate) fn record(&self) -> MachineRecord {
        self.helper.record.clone()
    }

    /// Lets the helper run and installs, telling `report` each fraction done; returns once the install has finished and
    /// the helper and its VM's process have exited, the process within [`MACOS_PROCESS_END_BOUND`]. An install the helper
    /// fails is its error; a helper that exits first fails with its output.
    pub(crate) fn run(&mut self, report: &mut dyn FnMut(f64)) -> Result<()> {
        let mut session = self.helper.resume_with(&self.start)?;
        installed(&mut || session.next(), report).map_err(|e| self.helper.explain(e))?;
        drop(session);
        self.helper.await_end_within(MACOS_PROCESS_END_BOUND)
    }

    /// [`Helper::kill`].
    pub(crate) fn kill(&mut self, deadline: Option<Instant>) -> Result<KillOutcome> {
        self.helper.kill(deadline)
    }
}

impl Machine for VzMachine {
    fn record(&self) -> MachineRecord {
        self.helper.record.clone()
    }

    fn serial_log(&self) -> &Path {
        &self.helper.record.serial_log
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
        let mut session = self.helper.resume_with(&launch.start)?;
        let relay = started(&mut || session.next()).map_err(|e| self.helper.explain(e))?;
        let mut ssh = Vec::new();
        for endpoint in &launch.forwards {
            let Some(port) = relay.filter(|_| *endpoint == Endpoint::Normal) else {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("the {PROGRAM} relays no port for the {endpoint:?} endpoint"),
                ));
            };
            ssh.push(SshEndpoint {
                endpoint: *endpoint,
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            });
        }
        self.helper.record.ssh = ssh;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        match self.launch {
            Some(_) => self.helper.vm.release(),
            None => Ok(()),
        }
    }

    /// The status, with what the helper printed in this launch when it failed.
    fn try_wait(&self) -> Result<Option<MachineExit>> {
        let Some(status) = self.helper.vm.try_wait()? else {
            return Ok(None);
        };
        let output = match self.helper.log_from {
            Some(log_from) if !status.success() => {
                printed_since(&self.helper.log, log_from).unwrap_or_else(|e| unreadable_log(&e))
            }
            _ => String::new(),
        };
        Ok(Some(MachineExit { status, output }))
    }

    /// `NotSupported`: Virtualization.framework's stop request opens loginwindow's Shut Down dialog, which nothing
    /// headless answers. A macOS guest is shut down from inside ([`crate::guest::Shutdown::Command`]).
    fn request_shutdown(
        &mut self,
        _bounds: RequestBounds,
        _before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        Err(RequestError::not_sent(Error::new(
            ErrorKind::NotSupported,
            "a macOS VM has no power button devvm can press; the guest shuts itself down",
        )))
    }

    fn await_end(&mut self) -> Result<()> {
        self.helper.await_end()
    }

    fn await_end_by(&mut self, deadline: Instant) -> Result<AwaitEndOutcome> {
        self.helper.await_end_by(deadline)
    }

    fn kill(&mut self, deadline: Option<Instant>) -> Result<KillOutcome> {
        self.helper.kill(deadline)
    }
}
