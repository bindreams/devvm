use super::Engine;
use crate::access::boot_log::BootLog;
use crate::access::session::RETRY_PAUSE;
use crate::access::{BootWait, Deadline, Keepalive, SshSession, SshTarget, VmExit, is_worth_another_try};
use crate::backend::MachineRecord;
use crate::exit::ExitStatus;
use crate::guest::{GuestOs, Readiness};
use crate::instance::name::InstanceName;
use crate::progress::{Progress, Task, Total};
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;

/// Connects to the guest at `target` and waits until its boot has finished. The wait ends when the guest is
/// ready, when the VM process of `machine` exits, when the serial log shows that the boot cannot finish
/// ([`DeadEnd`](crate::access::boot_log::DeadEnd)), or when the engine's boot bound passes, whichever comes first; a
/// failure names what was awaited and the serial log. The returned session is past its boot phase.
///
/// A boot that finished with recoverable problems is reported on the progress channel and is still a success.
pub(crate) fn connect_ready(
    engine: &Engine,
    guest: &dyn GuestOs,
    name: &InstanceName,
    target: &SshTarget,
    machine: &MachineRecord,
) -> Result<SshSession> {
    naming_the_serial_log(target, || {
        let task = waiting_for_ssh(engine, "starting", name);
        let wait = boot_wait(engine, guest, target)?;
        let vm = engine.vm_exit(machine).map_err(|e| awaiting_ssh(e, target))?;
        let session = await_boot(&**engine.progress(), guest, &described(name), target, &vm, &wait)?;
        task.finish();
        Ok(session)
    })
}

/// Connects to the guest at `target`, which `who` names, and waits until its boot has finished, or `vm` or `wait` has
/// ended. The returned session is past its boot phase. A boot that finished with recoverable problems is a
/// warning and a success.
pub(crate) fn await_boot(
    progress: &dyn Progress,
    guest: &dyn GuestOs,
    who: &str,
    target: &SshTarget,
    vm: &VmExit,
    wait: &BootWait,
) -> Result<SshSession> {
    let session = connect(progress, target, vm, wait)?;
    ready_session(progress, guest, who, target, vm, wait, session)
}

/// How a message names the instance `name`.
fn described(name: &InstanceName) -> String {
    format!("instance {name}")
}

/// The result of `wait`, a wait for the guest at `target` that the boot bound ends. Any failure of it names the guest's
/// serial log: a guest that did not take its seed answers with the wrong host key or refuses the client key.
fn naming_the_serial_log(target: &SshTarget, wait: impl FnOnce() -> Result<SshSession>) -> Result<SshSession> {
    wait().map_err(|error| error.of_guest(&target.serial_log))
}

/// The status of a wait for the guest to answer.
pub(crate) const WAITING_FOR_SSH: &str = "waiting for SSH";

/// The task of a wait for the guest of `name` to answer, `verb`-ing it.
fn waiting_for_ssh<'a>(engine: &'a Engine, verb: &str, name: &InstanceName) -> Task<'a> {
    let task = engine.progress().task(format!("{verb} {name}"), Total::Unknown);
    task.status(WAITING_FOR_SSH);
    task
}

/// The wait for the boot of `guest`, just launched at `target`, within the engine's boot bound from now. The launch
/// emptied the serial log, so all of it is this boot's.
fn boot_wait(engine: &Engine, guest: &dyn GuestOs, target: &SshTarget) -> Result<BootWait> {
    let bound = Deadline::start(engine.boot_bound())?;
    let log = BootLog::new(&target.serial_log, guest.dead_end_of());
    Ok(BootWait::watching(bound, log, engine.progress().clone()))
}

/// A connection to the guest at `target` for its boot wait, which `vm` and `wait` end.
fn connect(progress: &dyn Progress, target: &SshTarget, vm: &VmExit, wait: &BootWait) -> Result<SshSession> {
    SshSession::connect(target, Keepalive::STANDARD, vm.clone(), Some(wait.clone()), progress)
}

/// [`await_boot`] on `session`, already connected.
fn ready_session(
    progress: &dyn Progress,
    guest: &dyn GuestOs,
    who: &str,
    target: &SshTarget,
    vm: &VmExit,
    wait: &BootWait,
    session: SshSession,
) -> Result<SshSession> {
    past_boot(
        session,
        vm,
        wait,
        || connect(progress, target, vm, wait),
        |session| wait_ready(progress, guest, who, session),
    )
}

/// Asks `ready`, which returns once a guest's boot has finished, over `session`, whose wait is `wait`, and returns the
/// session past its boot phase. A guest that restarts during its boot ends the connection: `ready` is then asked again
/// over a new connection of `reconnect`, which reaches the new boot, after the connection retry's pause: a guest that
/// answers and drops the connection at once would otherwise be asked in a tight loop. Any other failure ends it.
pub(crate) fn past_boot(
    mut session: SshSession,
    vm: &VmExit,
    wait: &BootWait,
    reconnect: impl Fn() -> Result<SshSession>,
    ready: impl Fn(&SshSession) -> Result<()>,
) -> Result<SshSession> {
    loop {
        match ready(&session) {
            Ok(()) => {
                session.lift_deadline();
                return Ok(session);
            }
            Err(e)
                if e.kind() == ErrorKind::ConnectionLost
                    && is_worth_another_try(&e)
                    && !wait.deadline().has_passed()
                    && !vm.has_ended() =>
            {
                std::thread::sleep(RETRY_PAUSE);
                session = reconnect()?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// How a read of the boot id went, once the command ran.
pub(crate) enum ReadBootIdOutcome {
    Id(String),
    /// The command ended with a status other than 0, or printed no id.
    CommandFailed(Error),
}

impl ReadBootIdOutcome {
    /// The boot id; a command that failed is its error.
    pub(crate) fn into_id(self) -> Result<String> {
        match self {
            ReadBootIdOutcome::Id(id) => Ok(id),
            ReadBootIdOutcome::CommandFailed(error) => Err(error),
        }
    }
}

/// The boot id of the guest `session` is connected to. An error is a read that could not run (`connection-lost`,
/// `no-exit-status`, `io`).
pub(crate) fn read_boot_id(guest: &dyn GuestOs, session: &SshSession) -> Result<ReadBootIdOutcome> {
    let command = guest.command_line(&guest.boot_id_command())?;
    let output = session.exec_collect(command.clone())?;
    if output.status != ExitStatus::Code(0) {
        return Ok(ReadBootIdOutcome::CommandFailed(Error::new(
            ErrorKind::Io,
            format!(
                "reading the guest's boot id with `{command}` ended with {:?}: {}",
                output.status,
                output.stderr_lossy().trim()
            ),
        )));
    }
    let id = output.stdout_lossy().trim().to_owned();
    if id.is_empty() {
        return Ok(ReadBootIdOutcome::CommandFailed(Error::new(
            ErrorKind::Io,
            format!("reading the guest's boot id with `{command}` printed no boot id"),
        )));
    }
    Ok(ReadBootIdOutcome::Id(id))
}

/// After the guest of `machine` was reset: connects until the guest reports a boot id other than `old_id`, each read
/// on a new connection (one that reached the old guest cannot see the new boot), then waits until its boot has
/// finished. A read that fails because the connection was lost, or whose command ended with a status other than 0 or
/// printed no id, counts as one that still says `old_id`: the guest is going down or its `sshd` restarts. Any other
/// failed read fails the reboot at once.
///
/// The wait ends as [`connect_ready`]'s does, except that the serial log, which goes on from the old boot, does not end
/// it. A failure also names the last failed read. Each unsuccessful read is followed by the connection retry's pause.
pub(crate) fn reconnect_after_reset(
    engine: &Engine,
    guest: &dyn GuestOs,
    name: &InstanceName,
    target: &SshTarget,
    machine: &MachineRecord,
    old_id: &str,
) -> Result<SshSession> {
    let progress = &**engine.progress();
    naming_the_serial_log(target, || {
        let task = waiting_for_ssh(engine, "restarting", name);
        let wait = BootWait::from(Deadline::start(engine.boot_bound())?);
        let vm = engine.vm_exit(machine).map_err(|e| awaiting_ssh(e, target))?;
        let mut last_failed_read: Option<Error> = None;
        loop {
            let session =
                connect(progress, target, &vm, &wait).map_err(|e| connect_failed(e, last_failed_read.as_ref()))?;
            last_failed_read = match read_boot_id(guest, &session) {
                Ok(ReadBootIdOutcome::Id(id)) if id != old_id => {
                    let session = ready_session(progress, guest, &described(name), target, &vm, &wait, session)?;
                    task.finish();
                    return Ok(session);
                }
                Ok(ReadBootIdOutcome::Id(_)) => None,
                Ok(ReadBootIdOutcome::CommandFailed(e)) => Some(e),
                Err(e) if e.kind() == ErrorKind::ConnectionLost => Some(e),
                Err(e) => return Err(e),
            };
            if wait.deadline().has_passed() {
                return Err(boot_id_unchanged(
                    target,
                    old_id,
                    wait.deadline(),
                    last_failed_read.as_ref(),
                ));
            }
            // The read is asked again, paced as a connection retry is: a guest that answers at once with "not yet" (a
            // Windows guest's session 0 does, with 126) would otherwise be asked in a tight loop.
            std::thread::sleep(RETRY_PAUSE);
        }
    })
}

/// The failure of a connect after a reset, `error`, naming the read of the boot id before it that failed, if any.
pub(super) fn connect_failed(error: Error, last_failed_read: Option<&Error>) -> Error {
    match last_failed_read {
        Some(read) => error.with_step_naming(read, |read| {
            format!("the last read of the boot id failed ({read}) as well")
        }),
        None => error,
    }
}

/// The failure of a boot id that stayed `old_id` (or could not be read, `last_failed_read`) until `bound` passed.
pub(super) fn boot_id_unchanged(
    target: &SshTarget,
    old_id: &str,
    bound: &Deadline,
    last_failed_read: Option<&Error>,
) -> Error {
    let error = Error::new(
        ErrorKind::ConnectionLost,
        format!(
            "waiting for the boot id of {} to differ from {old_id}: it did not happen within {}",
            target.addr,
            crate::access::session::humanly(bound.limit()),
        ),
    );
    match last_failed_read {
        Some(read) => error.with_step_naming(read, |read| format!("the last read failed ({read})")),
        None => error,
    }
}

/// The guest's readiness wait on `session`, reporting a boot that finished with problems.
fn wait_ready(progress: &dyn Progress, guest: &dyn GuestOs, who: &str, session: &SshSession) -> Result<()> {
    if let Readiness::Degraded(what) = guest.wait_ready(session)? {
        progress.warn(&format!("{who}: the boot finished with problems: {what}"));
    }
    Ok(())
}

fn awaiting_ssh(error: Error, target: &SshTarget) -> Error {
    let kind = error.kind();
    error.with_context(kind, format!("waiting for SSH on {} to answer", target.addr))
}
