//! A QEMU process as a `Machine`: launched frozen, resumed, found again by identity, reached over QMP.
//!
//! QEMU's output goes to `qemu.log` in the instance directory. The file is quoted in errors when the process has exited
//! and is never parsed: a healthy guest reset writes WHPX error lines to it.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::args::guest_port;
use super::qmp::{Qmp, QmpEndpoint, VmEnd};
use crate::access::{RequestError, WaitError};
use crate::backend::{
    AwaitEndOutcome, Endpoint, FileClaim, KillOutcome, Machine, MachineExit, MachineRecord, PRINTED_NOTHING,
    RequestBounds, SshEndpoint, check_status, directory_of,
};
use crate::contain::VmProcess;
use crate::host::{Host, ProcessWatch, read_from};
use crate::progress::Progress;
use crate::{Arch, Error, ErrorKind, Result};

#[cfg(test)]
#[path = "machine_tests.rs"]
mod machine_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "machine_frozen_tests.rs"]
mod machine_frozen_tests;

/// The run states in which a guest powers down on request, or is already going.
const POWERDOWN_STATES: &[&str] = &["running", "suspended", "shutdown"];

/// Why a machine launched with `-no-reboot` is not reset.
const NO_REBOOT_REFUSAL: &str = "cannot reset the VM: it runs with -no-reboot, under which QEMU exits at a reset \
                                 instead of resetting the guest";

/// What QEMU wrote to its standard output and error: `qemu.log` in the instance directory.
pub(super) fn qemu_log(dir: &Path) -> PathBuf {
    dir.join("qemu.log")
}

/// The text `log` holds from byte `from` on, trimmed: one launch's output, since every launch in a directory appends to
/// the file. Only that part is read ([`read_from`]).
pub(crate) fn printed_since(log: &Path, from: u64) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&read_from(log, from)?).trim().to_owned())
}

/// The note that stands for a log that could not be read.
pub(crate) fn unreadable_log(e: &std::io::Error) -> String {
    format!("(it could not be read: {e})")
}

pub(super) struct QemuMachine {
    vm: VmProcess,
    record: MachineRecord,
    /// The record's claim: the file whose identity says the control socket is this machine's (`Qmp::connect`).
    claim: FileClaim,
    /// The forwards this machine was launched with; their host ports are read back once it runs.
    forwards: Vec<Endpoint>,
    endpoint: QmpEndpoint,
    /// The process, so that a session blocked on a dead QEMU wakes.
    process: Arc<dyn ProcessWatch>,
    /// Where QEMU's output goes: `launch` was given the directory, `attach` has only the record's serial log.
    log: PathBuf,
    /// Where this launch's output begins in `log`, which every launch in a directory appends to: `launch` knows it, and
    /// an attached machine does not, so it starts at 0.
    log_from: u64,
    /// What the guest is, for the host to say whether it can reset one; `None` for a machine found with `attach`, which
    /// asks QEMU.
    arch: Option<Arch>,
    host: &'static dyn Host,
    progress: Arc<dyn Progress>,
    /// Found with `attach`: already running, and not this process's to contain.
    attached: bool,
    /// Whether QEMU has been let run: a frozen machine has no control socket yet.
    resumed: bool,
    /// The session a powerdown was acknowledged on, for the wait for the end.
    powering_down: Option<Qmp>,
}

impl QemuMachine {
    /// A machine this process just launched, frozen. `process` watches `vm`'s process.
    #[allow(
        clippy::too_many_arguments,
        reason = "each is a different fact about the launch; a struct would only rename them"
    )]
    pub(super) fn launched(
        vm: VmProcess,
        process: Arc<dyn ProcessWatch>,
        record: MachineRecord,
        claim: FileClaim,
        forwards: Vec<Endpoint>,
        log: PathBuf,
        log_from: u64,
        arch: Arch,
        host: &'static dyn Host,
        progress: Arc<dyn Progress>,
    ) -> QemuMachine {
        QemuMachine {
            endpoint: QmpEndpoint::from_record(&record.control),
            process,
            log,
            log_from,
            arch: Some(arch),
            vm,
            record,
            claim,
            forwards,
            host,
            progress,
            attached: false,
            resumed: false,
            powering_down: None,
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
    ) -> Result<QemuMachine> {
        let log = qemu_log(directory_of(&record.serial_log, "the machine's serial log")?);
        Ok(QemuMachine {
            endpoint: QmpEndpoint::from_record(&record.control),
            process,
            log,
            log_from: 0,
            arch: None,
            forwards: record.ssh.iter().map(|e| e.endpoint).collect(),
            vm,
            record,
            claim,
            host,
            progress,
            attached: true,
            resumed: true,
            powering_down: None,
        })
    }

    /// A session with QEMU, given up on at `deadline`, which the session has too. `ConnectionLost` means QEMU is gone or
    /// going.
    fn open(&self, deadline: Option<Instant>) -> std::result::Result<Qmp, WaitError> {
        Qmp::connect_until(
            self.host,
            &self.endpoint,
            &self.claim,
            &self.process,
            &*self.progress,
            deadline,
        )
    }

    /// A session with `deadline`, with a VM that acts on a powerdown request.
    fn open_for_powerdown(&self, deadline: Option<Instant>) -> std::result::Result<Qmp, WaitError> {
        let mut qmp = self.open(deadline)?;
        qmp.require_state(POWERDOWN_STATES, "shut the VM down", &self.record.serial_log)?;
        Ok(qmp)
    }

    fn connect(&self) -> Result<Qmp> {
        self.open(None).map_err(|e| self.explain(e.into()))
    }

    /// `error` with what the process left behind, when the error means QEMU is gone: only a closed control socket
    /// (`ConnectionLost`) is a QEMU on its way out, so this waits for the exit before it reads the log. Any other error
    /// is about the connection and says nothing of the process, which may be alive. A failed wait is named after the
    /// session's loss.
    fn explain(&self, error: Error) -> Error {
        if error.kind() != ErrorKind::ConnectionLost {
            return error;
        }
        if let Err(wait) = self.vm.wait() {
            return error
                .with_step_naming(&wait, |wait| format!("waiting for QEMU to exit failed ({wait})"))
                .with_serial_log(&self.record.serial_log);
        }
        self.exited(error)
    }

    /// What QEMU printed in this launch, for an error: its text, or a note in brackets when it printed nothing or the
    /// file cannot be read.
    fn output(&self) -> String {
        match printed_since(&self.log, self.log_from) {
            Ok(text) if text.is_empty() => PRINTED_NOTHING.to_owned(),
            Ok(text) => text,
            Err(e) => unreadable_log(&e),
        }
    }

    /// `error` as QEMU's exit (`ConnectionLost`), [with its output](QemuMachine::with_output).
    fn exited(&self, error: Error) -> Error {
        self.with_output(error.with_context(ErrorKind::ConnectionLost, "QEMU exited"))
    }

    /// `error` of a QEMU that has exited, with the serial log and, as its tail, all that QEMU printed in this launch.
    fn with_output(&self, error: Error) -> Error {
        let mut error = error.with_serial_log(&self.record.serial_log);
        error.append_tail(&format!("QEMU's output ({})", self.log.display()), &self.output());
        error
    }

    /// `Unavailable` for a machine launched with `-no-reboot`, which a reset would end.
    fn refuse_no_reboot(&self) -> Result<()> {
        if self.record.no_reboot {
            return Err(Error::new(ErrorKind::Unavailable, NO_REBOOT_REFUSAL));
        }
        Ok(())
    }

    /// `Internal` for a machine that was never resumed: its control socket does not exist, so asking it anything
    /// would wait for ever.
    fn require_resumed(&self, what: &str) -> Result<()> {
        if self.resumed {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Internal,
                format!("cannot {what}: the machine was launched but never resumed"),
            ))
        }
    }

    /// Sends the powerdown request, after `before_send`; the session it was acknowledged on.
    fn power_down(
        &self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<Qmp, RequestError> {
        let mut qmp = self.open_for_powerdown(bounds.sent).map_err(RequestError::NotSent)?;
        before_send();
        qmp.system_powerdown(bounds.answered)?;
        Ok(qmp)
    }

    /// Reads the session until the guest is down, the session is lost or `deadline` passes. The process says which it is:
    /// QEMU gone, or still running.
    ///
    /// Without the session of a request, a new one is opened, and the VM may be stopped already. A session that cannot
    /// be opened, for any reason, is no error: the caller's wait for the process is then all there is, and a VM that
    /// QEMU has stopped goes unnoticed. A warning says so unless the opening ended in silence
    /// ([`WaitError::is_silence`]).
    fn await_shutdown(&mut self, deadline: Option<Instant>) -> Result<()> {
        // The session, and with it the lock, is gone when this returns: the files are deleted after it.
        let end = if let Some(mut session) = self.powering_down.take() {
            session.set_deadline(deadline);
            session.wait_for_end()
        } else if self.resumed {
            match self.open(deadline) {
                Ok(mut session) => session.wait_for_end_from_now(),
                Err(e) => {
                    if !e.is_silence() {
                        let cause = Error::from(e);
                        self.progress.warn(&format!(
                            "cannot see whether QEMU has stopped the VM ({}); going by its process alone",
                            cause.message()
                        ));
                    }
                    return Ok(());
                }
            }
        } else {
            return Ok(());
        };
        match end {
            Ok(VmEnd::Exited) => Ok(()),
            Ok(VmEnd::Paused(state)) => Err(Error::new(
                ErrorKind::Unavailable,
                format!("the VM stopped ({state}) while it was shutting down"),
            )
            .with_serial_log(&self.record.serial_log)),
            Err(e) if e.is_silence() => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// [`check_status`] of QEMU. One that someone ends politely by a signal exits with success, and is not told apart
    /// from one whose guest powered off.
    fn check_status(&self) -> Result<Result<()>> {
        check_status(&self.vm, "QEMU", |error| self.with_output(error))
    }

    /// Whether the process has exited, or does by `deadline`; `None` is no limit.
    fn wait_for_exit(&self, deadline: Option<Instant>) -> Result<bool> {
        match deadline {
            Some(deadline) => self.vm.wait_until(deadline),
            None => self.vm.wait().map(|()| true),
        }
    }

    fn remove_leftovers(&self) {
        let mut warn = |text: String| self.progress.warn(&text);
        self.record.remove_leftovers(self.host, &mut warn);
    }

    /// The loopback address QEMU bound for `endpoint`'s forward, from the forwards `info usernet` listed.
    fn address_of(endpoint: Endpoint, forwards: &[super::ports::Forward]) -> Result<SocketAddr> {
        let guest = guest_port(endpoint)?;
        forwards
            .iter()
            .find(|forward| forward.guest == guest)
            .map(|forward| SocketAddr::from((Ipv4Addr::LOCALHOST, forward.host)))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Internal,
                    format!("QEMU lists no forward to guest port {guest}: {forwards:?}"),
                )
            })
    }
}

impl Machine for QemuMachine {
    fn record(&self) -> MachineRecord {
        self.record.clone()
    }

    fn serial_log(&self) -> &Path {
        &self.record.serial_log
    }

    /// Lets QEMU run, waits for its control socket (the greeting proves QEMU finished initialising, so the forwards are
    /// bound) and reads the ports it chose. Fails with the contents of `qemu.log` when the process exits first. The
    /// `info usernet` read is made with no forwards too: it is the main-loop command [`Machine::resume`] promises.
    fn resume(&mut self) -> Result<()> {
        if self.attached {
            return Err(Error::new(
                ErrorKind::Internal,
                "a machine found with attach already runs and cannot be resumed",
            ));
        }
        self.vm.resume()?;
        self.resumed = true;
        let mut qmp = self.connect()?;
        let listed = qmp.forwarded_ports().map_err(|e| self.explain(e))?;
        let mut ssh = Vec::new();
        for endpoint in &self.forwards {
            ssh.push(SshEndpoint {
                endpoint: *endpoint,
                addr: QemuMachine::address_of(*endpoint, &listed)?,
            });
        }
        self.record.ssh = ssh;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        if self.attached { Ok(()) } else { self.vm.release() }
    }

    /// The status, with what QEMU printed in this launch when it failed: the account of why it ended. The log is read
    /// only then, and is empty in the output when QEMU printed nothing.
    fn try_wait(&self) -> Result<Option<MachineExit>> {
        let Some(status) = self.vm.try_wait()? else {
            return Ok(None);
        };
        let output = if status.success() {
            String::new()
        } else {
            printed_since(&self.log, self.log_from).unwrap_or_else(|e| unreadable_log(&e))
        };
        Ok(Some(MachineExit { status, output }))
    }

    /// Resets the guest inside this QEMU. Nothing is sent to the VM for a refusal: a machine launched with `-no-reboot`
    /// (QEMU exits at a reset instead of resetting the guest) and a host that cannot reset a guest are both refused
    /// first. A machine found with `attach` does not know its architecture, which the host needs, so it is refused for
    /// `-no-reboot` before it asks QEMU's `query-target`. A VM that is not running (paused, I/O error) is refused by name.
    fn reset(&mut self) -> Result<()> {
        self.require_resumed("reset the VM")?;
        let arch = match self.arch {
            Some(arch) => arch,
            None => {
                self.refuse_no_reboot()?;
                self.connect()?.target_arch().map_err(|e| self.explain(e))?
            }
        };
        self.host
            .guest_reset(arch)
            .map_err(|unavailable| Error::new(ErrorKind::Unavailable, unavailable.to_string()))?;
        self.refuse_no_reboot()?;
        let mut qmp = self.connect()?;
        qmp.require_state(&["running"], "reset the VM", &self.record.serial_log)
            .map_err(|e| self.explain(e.into()))?;
        qmp.system_reset().map_err(|e| self.explain(e))
    }

    /// Asks the guest to power down over a session that stays open for [`Machine::await_end`]. A VM that is paused is an
    /// error naming its state, because a paused VM ignores the request. A session lost under the request's reply is QEMU
    /// gone or going, which `await_end` confirms by the process. One lost before the request was sent asked nothing, so
    /// only QEMU's end makes it `Ok`.
    fn request_shutdown(
        &mut self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        self.require_resumed("shut the VM down")
            .map_err(RequestError::not_sent)?;
        match self.power_down(bounds, before_send) {
            Ok(session) => self.powering_down = Some(session),
            // A QEMU on its way out closes the socket before it exits.
            Err(RequestError::NotSent(WaitError::Failed(e))) if e.kind() == ErrorKind::ConnectionLost => {
                if !self.wait_for_exit(bounds.sent).map_err(RequestError::not_sent)? {
                    return Err(RequestError::NotSent(WaitError::OutOfTime(
                        e.with_context(ErrorKind::ConnectionLost, "QEMU still runs"),
                    )));
                }
            }
            Err(RequestError::Unanswered(e)) if e.is_silence() => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// A VM that QEMU stops while the guest shuts down (an I/O error) is an error naming its state: it would never end.
    fn await_end(&mut self) -> Result<()> {
        self.await_shutdown(None)?;
        self.check_status()??;
        self.remove_leftovers();
        Ok(())
    }

    fn await_end_by(&mut self, deadline: Instant) -> Result<AwaitEndOutcome> {
        self.await_shutdown(Some(deadline))?;
        if !self.vm.wait_until(deadline)? {
            return Ok(AwaitEndOutcome::StillRunning);
        }
        if let Err(failure) = self.check_status()? {
            return Ok(AwaitEndOutcome::Failed(failure));
        }
        self.remove_leftovers();
        Ok(AwaitEndOutcome::Ended)
    }

    /// `deadline` has nothing to end: QEMU has no process of the host's besides its own.
    fn kill(&mut self, _deadline: Option<Instant>) -> Result<KillOutcome> {
        // It holds the lock file, one of the files deleted below.
        self.powering_down = None;
        self.vm.kill()?;
        self.remove_leftovers();
        Ok(KillOutcome::Ended)
    }
}
