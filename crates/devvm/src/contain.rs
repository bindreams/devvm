//! VM processes: found again by identity (PID plus start token), never by a bare PID.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use cosca::error::RecordErrorKind;
use cosca::identity::{Liveness, ProcessId, ProcessIdRecord};

use crate::host::{HeldFile, Host};
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "contain_tests.rs"]
pub(crate) mod contain_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "contain_frozen_tests.rs"]
mod contain_frozen_tests;

#[cfg(all(test, windows))]
#[path = "contain_windows_tests.rs"]
mod contain_windows_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "contain_macos_tests.rs"]
pub(crate) mod contain_macos_tests;

#[cfg(all(test, not(any(windows, target_os = "macos"))))]
#[path = "contain_linux_tests.rs"]
mod contain_linux_tests;

/// How long a VM process may live relative to the devvm process that started it. The lifetime is the permission and
/// `VmProcess::release` the switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lifetime {
    /// Dies with its owner. Windows: the OS kills it (a kill-on-close job). macOS: its owner kills it when dropping it;
    /// one whose owner dies otherwise (a kill, Ctrl-C, its terminal closing) runs on until the next devvm command, which
    /// reaps it by its record before anything else. `release` refuses it.
    DiesWithOwner,
    /// May outlive its owner: detached, with no inherited stdio, and `release` disarms its containment once its
    /// record is written.
    OutlivesOwner,
}

/// A VM's process. It is always reached through its recorded identity, so a recycled PID is never mistaken for it.
///
/// A VM this process starts goes `Frozen` (it exists, nothing of it has run), `Running` (still contained: it dies with
/// this process as its lifetime says) and `Released` (containment disarmed: it outlives this process). Dropping a frozen
/// or running one kills it; dropping a released or foreign one leaves it alone.
pub(crate) struct VmProcess {
    /// Read when the process was started or found; every later act on the process opens it by this.
    id: ProcessId,
    state: State,
}

enum State {
    Frozen(cosca::SuspendedChild, Lifetime),
    Running(cosca::Child, Lifetime),
    /// Started by this process, containment disarmed.
    Released,
    /// A process this one did not spawn (or no longer owns).
    Foreign,
}

/// Waits for the process `id` names to exit, until `deadline` if there is one: whether it has. A process that is gone
/// has exited.
fn wait_for_exit(id: ProcessId, deadline: Option<Instant>) -> Result<bool> {
    let waiting = |e: cosca::error::Error| cosca_error(&format!("cannot wait for the VM process {}", id.pid()), e);
    match cosca::Process::open(id).map_err(waiting)? {
        Some(process) => match deadline {
            Some(deadline) => process.wait_timeout(deadline.saturating_duration_since(Instant::now())),
            None => process.wait().map(|()| true),
        }
        .map_err(waiting),
        None => Ok(true),
    }
}

/// Kills the process `id` names and waits for it to exit through one handle, so a kill that landed is never reported
/// as failed, and a wait that fails after it is a failed wait. A process that is gone is `Ok`, and so is one whose id now
/// names another process: `Process::open` checks the start token, so the kill is by recorded identity.
fn kill_and_wait(id: ProcessId) -> Result<()> {
    let killing = |e: cosca::error::Error| cosca_error(&format!("cannot kill the VM process {}", id.pid()), e);
    let Some(process) = cosca::Process::open(id).map_err(killing)? else {
        return Ok(());
    };
    process.kill().map_err(killing)?;
    process
        .wait()
        .map_err(|e| cosca_error(&format!("cannot wait for the VM process {} to exit", id.pid()), e))
}

/// A cosca failure as an `Io` error that says `context` and keeps the failure as its source. The message holds the
/// whole failure, causes and cleanup included: cosca's `Display` says one layer only.
pub(crate) fn cosca_error(context: &str, source: cosca::error::Error) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("{context}: {}", cosca::error::Report::new(&source)),
    )
    .with_source(source)
}

/// How a VM process is held before it runs, on every host: Windows and macOS offer it, Linux refuses it.
const SUSPEND: cosca::SuspendMode = cosca::SuspendMode::StartSuspended;

/// How a failed frozen spawn is reported: a host that cannot freeze a process is `NotSupported`, anything else `Io`.
pub(crate) fn frozen_spawn_error(error: cosca::error::Error) -> Error {
    match &error {
        // cosca names the refused mode in `op`.
        cosca::error::Error::Unsupported {
            op,
            platform,
            detail,
            source,
        } if *op == format!("spawn_suspended_with(SuspendMode::{SUSPEND:?})") => {
            let text = format!(
                "VMs cannot start on {platform} hosts in this version of devvm ({detail}{})",
                caused_by(source)
            );
            Error::new(ErrorKind::NotSupported, text).with_source(error)
        }
        _ => cosca_error("cannot start the VM process frozen", error),
    }
}

/// Refuses the VM process `pid`, contained by `got`, when the host's detach needs it `required`.
pub(crate) fn check_containment(required: Option<cosca::Containment>, got: cosca::Containment, pid: u32) -> Result<()> {
    match required {
        Some(required) if required != got => Err(Error::new(
            ErrorKind::Io,
            format!("cannot start the VM: cosca contained its process {pid} by {got}, not by {required}"),
        )),
        _ => Ok(()),
    }
}

/// What a VM process is started with besides its program. The rest (argv[0], stdio, handles, containment, the
/// console) is [`VmProcess::spawn_frozen`]'s.
pub(crate) struct VmCommand {
    pub(crate) args: Vec<OsString>,
    /// Start from an empty environment instead of this process's.
    pub(crate) clear_env: bool,
    pub(crate) env: Vec<(OsString, OsString)>,
    pub(crate) cwd: Option<PathBuf>,
    /// The holds the process keeps until it exits. This process's own references to them go once the process has them.
    pub(crate) holds: Vec<Arc<dyn HeldFile>>,
}

/// Off Windows a VM process has its holds at consecutive descriptors from this one, the first after stdio, in the order
/// of [`VmCommand::holds`].
const FIRST_HOLD_FD: i32 = 3;

impl VmProcess {
    /// Starts the program at `program` frozen: the process exists and has an identity, and has not run. Record the
    /// identity (`record`), then `resume`. Dropping a frozen `VmProcess` kills the process, so it never runs. A process
    /// that cosca contained otherwise than the host's detach needs ([`check_containment`]) is refused here, while it is
    /// still frozen, and never runs.
    ///
    /// The process is always contained and is apart from devvm's terminal (the host's detach). Stdin is null, and
    /// stdout and stderr are appended to the file `log`, which is created. Windows: it inherits none of this process's
    /// handles or pipes. macOS: it inherits every descriptor of this process that is not close-on-exec (those this
    /// process inherited, or that non-Rust code opened).
    ///
    /// If this process dies while the VM is frozen, the VM never runs. Windows: its job kills it, or, inside another
    /// cosca process's tree (`Delegated`), that process does. macOS: it stays frozen, in a session of its own, until it
    /// is killed by its record. After `resume`, how the VM dies with this process is [`Lifetime::DiesWithOwner`]'s.
    /// Both lifetimes start alike; `release` is what lets an `OutlivesOwner` VM outlive its owner.
    ///
    /// `program` is the absolute path of the executable, and argv[0]; `command` gives the rest of the arguments, the
    /// environment and the working directory. Naming the executable is what gives Windows' handle guarantee.
    ///
    /// Linux gets `NotSupported`.
    pub(crate) fn spawn_frozen(
        host: &dyn Host,
        program: &Path,
        command: VmCommand,
        lifetime: Lifetime,
        log: &Path,
    ) -> Result<VmProcess> {
        if !program.is_absolute() {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("the VM program {} is not an absolute path", program.display()),
            ));
        }
        let VmCommand {
            args,
            clear_env,
            env,
            cwd,
            holds,
        } = command;
        let mut cmd = cosca::Command::new();
        cmd.arg(program).args(args);
        if clear_env {
            cmd.env_clear();
        }
        cmd.envs(env);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let giving = |e| Error::io(ErrorKind::Io, "cannot give the VM process a hold", e);
        for (descriptor, hold) in (FIRST_HOLD_FD..).zip(&holds) {
            hold.pass_to_spawn(&mut cmd, descriptor).map_err(giving)?;
        }
        cmd.executable(program).contain();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot open the VM log {}", log.display()), e))?;
        cmd.fd(cosca::Fd::STDIN, cosca::Stdio::null())
            .and_then(|cmd| cmd.fd(cosca::Fd::STDOUT, cosca::Stdio::from_file(file)))
            .and_then(|cmd| cmd.fd(cosca::Fd::STDERR, cosca::Stdio::merge(cosca::Fd::STDOUT)))
            .map_err(|e| cosca_error("cannot set up the VM process's stdio", e))?;
        let required = host.detach(&mut cmd)?;
        let frozen = cmd.spawn_suspended_with(SUSPEND).map_err(frozen_spawn_error)?;
        // Dropping `frozen` kills the process, so a refused one, or one without an identity, never runs.
        check_containment(required, frozen.containment(), frozen.pid())?;
        let Some(id) = frozen.id() else {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "cannot start the VM: the OS refused the identity of the VM process {}",
                    frozen.pid()
                ),
            ));
        };
        for hold in holds {
            hold.share_with(id).map_err(giving)?;
        }
        Ok(VmProcess {
            id,
            state: State::Frozen(frozen, lifetime),
        })
    }

    /// Lets a frozen process run; it stays contained. A failed resume leaves no process running. `Internal` unless the
    /// process is frozen.
    pub(crate) fn resume(&mut self) -> Result<()> {
        let pid = self.id().pid();
        let Some((frozen, lifetime)) = self.take_frozen() else {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("cannot resume the VM process {pid}: it is not frozen"),
            ));
        };
        let child = frozen
            .resume()
            .map_err(|e| cosca_error(&format!("cannot resume the VM process {pid}"), e))?;
        self.state = State::Running(child, lifetime);
        Ok(())
    }

    /// Disarms the containment of a resumed process: it now outlives this one. `Internal` unless the process is
    /// running and contained, so a release before `resume`, or a second one, is a mistake; `Internal` too for a VM
    /// started `DiesWithOwner`, whose lifetime does not allow it. The lifetime is the permission, `release` the switch.
    /// A disarm the OS refuses is an error, and the process stays contained.
    pub(crate) fn release(&mut self) -> Result<()> {
        let id = self.id();
        match &self.state {
            State::Running(_, Lifetime::OutlivesOwner) => {}
            State::Running(_, Lifetime::DiesWithOwner) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!(
                        "cannot release the VM process {}: it was started DiesWithOwner, so it must not outlive \
                         its owner",
                        id.pid()
                    ),
                ));
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!(
                        "cannot release the VM process {}: it is not running under this process's containment",
                        id.pid()
                    ),
                ));
            }
        }
        let State::Running(child, lifetime) = std::mem::replace(&mut self.state, State::Released) else {
            unreachable!("checked just above");
        };
        // The child comes back still armed, so the state stays `Running`.
        child.detach().map_err(|(child, e)| {
            self.state = State::Running(child, lifetime);
            cosca_error(&format!("cannot release the VM process {}", id.pid()), e)
        })
    }

    fn take_frozen(&mut self) -> Option<(cosca::SuspendedChild, Lifetime)> {
        if !matches!(self.state, State::Frozen(..)) {
            return None;
        }
        // What is left behind is the identity alone: if the resume fails nothing of the process is still held.
        let left = State::Foreign;
        match std::mem::replace(&mut self.state, left) {
            State::Frozen(frozen, lifetime) => Some((frozen, lifetime)),
            _ => unreachable!("checked just above"),
        }
    }

    /// The process `record` names, if it is still running. `None` when it has exited, when the PID now belongs to
    /// another process, or when the record was written on another boot or platform: it names nothing that exists
    /// now. An error when liveness cannot be established, including a record this build cannot read: it may name a
    /// process that still runs.
    pub(crate) fn attach(record: &ProcessIdRecord) -> Result<Option<VmProcess>> {
        let id = match ProcessId::try_from(record) {
            Ok(id) => id,
            Err(error) => return refused_record(record.pid, error),
        };
        match id.is_alive() {
            Liveness::Alive => Ok(Some(VmProcess {
                id,
                state: State::Foreign,
            })),
            Liveness::Dead => Ok(None),
            Liveness::Unknown => Err(unknown_liveness(id)),
        }
    }

    pub(crate) fn id(&self) -> ProcessId {
        self.id
    }

    /// The persistable identity of this process. Valid while the process is still frozen.
    pub(crate) fn record(&self) -> Result<ProcessIdRecord> {
        let id = self.id();
        id.to_record()
            .map_err(|e| cosca_error(&format!("cannot record the VM process {}", id.pid()), e))
    }

    /// Blocks until the process has exited, with no time limit.
    pub(crate) fn wait(&self) -> Result<()> {
        wait_for_exit(self.id(), None).map(drop)
    }

    /// [`VmProcess::wait`] that gives up at `deadline`: whether the process has exited. A deadline that has passed still
    /// looks once.
    pub(crate) fn wait_until(&self, deadline: Instant) -> Result<bool> {
        wait_for_exit(self.id(), Some(deadline))
    }

    /// Waits for the exit and returns its status, `None` when this process holds no running child of it: the OS tells a
    /// status only to the process that started it.
    pub(crate) fn wait_for_status(&self) -> Result<Option<std::process::ExitStatus>> {
        match &self.state {
            State::Running(child, _) => child
                .wait()
                .map(Some)
                .map_err(|e| cosca_error(&format!("cannot wait for the VM process {}", self.id().pid()), e)),
            State::Frozen(..) | State::Released | State::Foreign => self.wait().map(|()| None),
        }
    }

    /// The exit status of the process if it has exited, `None` while it runs: std's `Child::try_wait`. It reads the
    /// status from the child this process started, so an exit that this process did not see through its own handle
    /// cannot be told from here: `Internal` for a frozen process, for a released one and for one found with `attach`.
    pub(crate) fn try_wait(&self) -> Result<Option<std::process::ExitStatus>> {
        let id = self.id();
        match &self.state {
            State::Running(child, _) => child.try_wait().map_err(|e| {
                cosca_error(
                    &format!("cannot read the exit status of the VM process {}", id.pid()),
                    e,
                )
            }),
            State::Frozen(..) | State::Released | State::Foreign => Err(Error::new(
                ErrorKind::Internal,
                format!(
                    "cannot read the exit status of the VM process {}: this process holds no running child of it",
                    id.pid()
                ),
            )),
        }
    }

    /// Kills the process and returns only after it has exited. A frozen process never runs. An already-dead process
    /// is `Ok`.
    pub(crate) fn kill(&mut self) -> Result<()> {
        let id = self.id();
        match &self.state {
            State::Frozen(..) => {
                // Killed by identity first, so that a failure is seen: dropping a frozen child kills it too, but
                // discards how that went.
                let killed = kill_and_wait(id);
                self.state = State::Foreign;
                killed
            }
            // `kill_tree` returns once the root has exited.
            State::Running(child, _) => child
                .kill_tree()
                .map_err(|e| cosca_error(&format!("cannot kill the VM process {}", id.pid()), e)),
            State::Released | State::Foreign => kill_and_wait(id),
        }
    }
}

/// What follows from the identity layer refusing the record of process `pid`. A record from another boot or platform
/// names nothing that exists now: `None`. A record that cannot be checked is an error, not "not running", which would
/// let a second VM start on a disk the first may still hold; so is a host that cannot read its own boot session, which
/// says nothing of the record.
pub(crate) fn refused_record(pid: u32, error: cosca::error::Error) -> Result<Option<VmProcess>> {
    use cosca::error::Error::IdentityRecord;
    match &error {
        IdentityRecord {
            kind: RecordErrorKind::ForeignBootSession | RecordErrorKind::ForeignPlatform,
            ..
        } => Ok(None),
        IdentityRecord {
            kind: kind @ RecordErrorKind::ScopeUnreadable,
            detail,
            source,
        } => {
            let text = format!(
                "cannot check the VM process {pid}: {kind}: {detail}{}",
                caused_by(source)
            );
            Err(Error::new(ErrorKind::Io, text).with_source(error))
        }
        IdentityRecord { kind, .. } => {
            let text = format!("{} ({})", record_fault(*kind), cosca::error::Report::new(&error));
            Err(Error::new(ErrorKind::ProcessRecord, text).with_source(error))
        }
        _ => Err(cosca_error(&format!("cannot restore the VM process {pid}"), error)),
    }
}

/// `: <the cause and its causes>`, or nothing without one.
fn caused_by(source: &Option<std::sync::Arc<cosca::error::Error>>) -> String {
    source
        .as_deref()
        .map(|cause| format!(": {}", cosca::error::Report::new(cause)))
        .unwrap_or_default()
}

/// Why a record cannot be checked, for the person who has to deal with it.
fn record_fault(kind: RecordErrorKind) -> &'static str {
    match kind {
        RecordErrorKind::UnknownVersion => "the VM's process record has a format this devvm does not read",
        RecordErrorKind::InvalidPid => "the VM's process record holds a pid that cannot name a process",
        RecordErrorKind::MissingBootSession
        | RecordErrorKind::MissingPidNamespace
        | RecordErrorKind::MissingTokenKind => {
            "the VM's process record lacks what is needed to check the process against it"
        }
        RecordErrorKind::ForeignTokenKind => {
            "the VM's process record holds another kind of process token than this host's"
        }
        RecordErrorKind::ForeignPidNamespace => "the VM's process record was made in another pid namespace",
        _ => "the VM's process record cannot be checked here",
    }
}

pub(crate) fn unknown_liveness(id: ProcessId) -> Error {
    Error::new(
        ErrorKind::Io,
        format!(
            "cannot tell whether the VM process {} is running: the OS refused the query",
            id.pid()
        ),
    )
}
