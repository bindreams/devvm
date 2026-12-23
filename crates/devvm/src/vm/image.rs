//! Images, and the VMs started from them.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use cosca::identity::ProcessIdRecord;

use crate::access::sftp::Sftp;
use crate::access::{SshSession, is_not_started};
use crate::backend::Machine;
use crate::contain::Lifetime;
use crate::engine::Engine;
use crate::engine::keys::read_record;
use crate::exit::{ExitStatus, Output};
use crate::guest::GuestOs;
use crate::host::Unavailable;
use crate::instance::dir::{OpExclusive, OpHeld, OpShared};
use crate::instance::name::InstanceName;
use crate::instance::record::InstanceRecord;
use crate::instance::registry::{NewInstance, Owned};
use crate::progress::{extend_copy, keep_copy};
use crate::recipe::{Flattened, Recipe};
use crate::store::fetch::LazyHttp;
use crate::store::layers::{ChainLease, Clock};
use crate::vm::{Guest, Handle, Instance, Started, ops, remove_leftovers, remove_ssh_entry, warn_for};
use crate::{Arch, BuildOptions, Command, Error, ErrorKind, GuestKind, Result, StartOptions};

#[cfg(test)]
#[path = "image_tests.rs"]
mod image_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "image_frozen_tests.rs"]
mod image_frozen_tests;

#[cfg(all(test, windows))]
#[path = "image_windows_tests.rs"]
mod image_windows_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "image_macos_tests.rs"]
mod image_macos_tests;

#[cfg(all(test, not(any(windows, target_os = "macos"))))]
#[path = "image_linux_tests.rs"]
mod image_linux_tests;

/// The CPUs and memory of a guest whose recipe sets none: an instance's, and a Windows base build's.
pub(crate) const DEFAULT_CPUS: u32 = 2;
pub(crate) const DEFAULT_MEMORY: u64 = 4 << 30;

/// [`copy_serial_log`], with the last lines of the copy added to the error, or those of the original when no copy was
/// made of it.
pub(crate) fn keep_serial_log(
    logs: &Path,
    clock: &dyn Clock,
    serial: &Path,
    last: &mut Option<PathBuf>,
    warn: &mut dyn FnMut(&str),
    error: Error,
) -> Error {
    let error = copy_serial_log(logs, clock, serial, last, warn, error);
    let named = error.serial_log().unwrap_or(serial).to_owned();
    error.with_log_tail("the serial log", &named)
}

/// `error` of the guest whose serial log is `serial`: the log copied to `logs` ([`keep_copy`]) and the error's path set
/// to the copy. A copy that fails is told in the error, which keeps its first failure. The error for a log that is not
/// there is returned as it is, and no file is made.
///
/// `last` is the copy an earlier call made of the log of the same launch, or `None`, and is set to the one the error
/// names. It is brought up to date ([`extend_copy`]), so the failures of a launch share a copy; one that cannot be is
/// left for a new one.
///
/// Call it while no one can remove or replace `serial`: for an instance's log, under its op lock.
fn copy_serial_log(
    logs: &Path,
    clock: &dyn Clock,
    serial: &Path,
    last: &mut Option<PathBuf>,
    warn: &mut dyn FnMut(&str),
    error: Error,
) -> Error {
    let extended = last.take().filter(|copy| matches!(extend_copy(copy, serial), Ok(true)));
    let copy = match extended {
        Some(copy) => Ok(Some(copy)),
        None => keep_copy(logs, clock, serial, warn),
    };
    match copy {
        Ok(Some(copy)) => {
            *last = Some(copy.clone());
            error.with_serial_log(copy)
        }
        Ok(None) => error,
        Err(e) => error.with_step(format_args!("the serial log was not kept: {e}")),
    }
}

/// [`keep_serial_log`] or [`copy_serial_log`].
type KeepLog = fn(&Path, &dyn Clock, &Path, &mut Option<PathBuf>, &mut dyn FnMut(&str), Error) -> Error;

/// A built image: the layers a VM starts from. While the handle lives, garbage collection keeps those layers.
pub struct Image {
    engine: Arc<Engine>,
    /// The layers a VM starts from, root first.
    pub(crate) chain: ChainLease,
    guest: GuestKind,
    arch: Arch,
    cpus: u32,
    memory: u64,
    disk: Option<u64>,
}

impl Image {
    /// The image whose layers are `chain`, built for `arch`, with the defaults `flat` declares.
    pub(crate) fn from_chain(engine: Arc<Engine>, chain: ChainLease, flat: &Flattened, arch: Arch) -> Image {
        Image {
            engine,
            chain,
            guest: flat.guest,
            arch,
            cpus: flat.resources.cpus.unwrap_or(DEFAULT_CPUS),
            memory: flat.resources.memory.unwrap_or(DEFAULT_MEMORY),
            disk: flat.resources.disk,
        }
    }

    /// Starts a VM that lives as long as the returned handle: it dies with this process and is destroyed when the
    /// handle is dropped. Returns once the guest answers over SSH.
    pub fn start(&self, opts: &StartOptions) -> Result<Vm> {
        self.start_vm(None, opts, Lifetime::DiesWithOwner)
    }

    /// Creates the instance `name`, starts its VM and returns once the guest answers over SSH. The VM and the instance
    /// stay until `Instance::remove`, whether or not this process lives on. A failure removes what it made, except a
    /// VM already released for the hand-over: the reaper takes that one.
    pub fn up(&self, name: &str, opts: &StartOptions) -> Result<Instance> {
        self.up_with(name, opts, &mut || {})
    }

    /// `up`, running `after_disarm` once the machine's containment is disarmed and before the owner marker is flipped.
    pub(crate) fn up_with(&self, name: &str, opts: &StartOptions, after_disarm: &mut dyn FnMut()) -> Result<Instance> {
        let name = InstanceName::parse(name)?;
        self.start_vm(Some(name), opts, Lifetime::OutlivesOwner)?
            .hand_over(after_disarm)
    }

    /// `start` with an instance name (`None`: an unnamed one) and a given VM lifetime. `OutlivesOwner` is `up`: the VM
    /// is handed over (`Vm::hand_over`) once it is ready, and only then outlives this process.
    pub(crate) fn start_vm(&self, name: Option<InstanceName>, opts: &StartOptions, lifetime: Lifetime) -> Result<Vm> {
        let owned = self.create_owned(name, opts)?;
        // From here on the handle cleans up after any failure.
        let mut vm = Vm {
            instance: Some(Instance {
                engine: self.engine.clone(),
                handle: Handle::Owned(owned),
            }),
            machine: Mutex::new(None),
            session: Mutex::new(None),
            kept: Mutex::new(None),
        };
        let started = {
            // Released before `vm` drops, which takes it to destroy the instance, and the serial log with it.
            let op = vm.instance().dir().op_exclusive()?;
            vm.kept(&op, vm.instance().start_with(&op, lifetime))?
        };
        let Started { machine, session } = started.ok_or_else(|| {
            Error::new(
                ErrorKind::Internal,
                format!("the new instance {} is already running", vm.name()),
            )
        })?;
        *vm.machine.lock().unwrap_or_else(PoisonError::into_inner) = Some(machine);
        *vm.session.get_mut().unwrap_or_else(PoisonError::into_inner) = Some(session);
        Ok(vm)
    }

    /// Creates an instance called `name`, not started, that stays until it is removed.
    pub fn create(&self, name: &str, opts: &StartOptions) -> Result<Instance> {
        let name = InstanceName::parse(name)?;
        let dir = self.create_owned(Some(name), opts)?.make_ownerless(&mut || Ok(()))?;
        Ok(Instance {
            engine: self.engine.clone(),
            handle: Handle::Open(dir),
        })
    }

    /// A new instance on this image, owned by this process.
    fn create_owned(&self, name: Option<InstanceName>, opts: &StartOptions) -> Result<Owned> {
        let backend = self.engine.backends().for_guest(self.guest)?;
        let created_from = std::env::current_dir()
            .map_err(|e| Error::io(ErrorKind::Io, "cannot tell which directory this command runs in", e))?;
        // The chain is already leased by this handle; the guard keeps garbage collection out until the record names it.
        let guard = self.engine.store()?.begin_record()?;
        self.engine.registry().create(
            NewInstance {
                name,
                chain: &self.chain,
                guest: self.guest,
                arch: self.arch,
                disk_size: self.disk,
                cpus: opts.cpus.unwrap_or(self.cpus),
                memory: opts.memory.unwrap_or(self.memory),
                network: opts.network,
                created_from,
                created: self.engine.clock().now(),
                storage: backend.storage(),
            },
            &guard,
        )
    }
}

impl Recipe {
    /// Builds the image this recipe describes. See [`Engine::build`].
    pub fn build(&self, opts: &BuildOptions) -> Result<Image> {
        Engine::from_env_stderr(Arc::new(LazyHttp::new()))?.build(self, opts)
    }
}

/// Whether this host can run VMs; what is missing otherwise. An engine that cannot be made (an unreadable
/// `config.yaml`, or `Internal` for a backend table of this build that names a guest kind twice) is what is missing.
pub fn availability() -> std::result::Result<(), Unavailable> {
    Engine::from_env_stderr(Arc::new(LazyHttp::new()))
        .map_err(|e| Unavailable {
            missing: e.message().to_owned(),
        })?
        .availability()
}

/// A VM that lives as long as this handle. Dropping it kills the machine and destroys the instance; if the instance is
/// busy or the destruction fails, a warning names it and the next devvm command finishes the removal.
pub struct Vm {
    /// `None` once handed over (`hand_over`): nothing is left to clean up.
    instance: Option<Instance>,
    machine: Mutex<Option<Box<dyn Machine>>>,
    /// The connection that found the guest ready, which every operation uses; `None` until the start has finished. A
    /// reboot replaces it with the one that found the new boot ready. A reboot that failed leaves `None`: the old
    /// connection may still look alive while it is to the old boot. An operation connects again for a session that is
    /// `None` or no longer alive, and once more when the session it found cannot open a channel (`on_session`).
    session: Mutex<Option<SshSession>>,
    /// The copy of the serial log made last ([`keep_serial_log`]) and the process of the launch whose log it is; locked
    /// while one is made.
    kept: Mutex<Option<(ProcessIdRecord, PathBuf)>>,
}

impl Vm {
    pub(crate) fn instance(&self) -> &Instance {
        self.instance.as_ref().expect("a live Vm has its instance")
    }

    pub(crate) fn name(&self) -> &str {
        self.instance().name()
    }

    /// The handover of `up`: disarms the machine's containment, then makes the instance ownerless, so VM and instance
    /// stay until `rm`. `after_disarm` runs between the two steps. If either fails, the VM is killed or (when it was
    /// already released) left for the reaper, which takes it by its recorded identity.
    pub(crate) fn hand_over(mut self, after_disarm: &mut dyn FnMut()) -> Result<Instance> {
        let instance = self.instance.take();
        let machine = self.machine.get_mut().unwrap_or_else(PoisonError::into_inner).take();
        let (engine, owned, mut machine) = match (instance, machine) {
            (
                Some(Instance {
                    engine,
                    handle: Handle::Owned(owned),
                }),
                Some(machine),
            ) => (engine, owned, machine),
            (
                Some(
                    instance @ Instance {
                        handle: Handle::Owned(_),
                        ..
                    },
                ),
                machine,
            ) => {
                // Nothing was handed over: the drop of `self` still cleans up what this process owns.
                self.instance = Some(instance);
                *self.machine.get_mut().unwrap_or_else(PoisonError::into_inner) = machine;
                return Err(Error::new(ErrorKind::Internal, "this VM has no machine running"));
            }
            // An instance this process does not own is not this handle's to destroy.
            (Some(_), _) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "this VM's instance is not owned by this process",
                ));
            }
            (None, _) => return Err(Error::new(ErrorKind::Internal, "this VM was already handed over")),
        };
        let dir = owned.make_ownerless(&mut || {
            machine.release()?;
            after_disarm();
            Ok(())
        })?;
        Ok(Instance {
            engine,
            handle: Handle::Open(dir),
        })
    }
}

impl Drop for Vm {
    /// Kills the machine and removes the instance. The kill returns once the VM has ended ([`Machine::kill`]): a macOS
    /// VM's process may outlive its helper.
    fn drop(&mut self) {
        let Some(instance) = self.instance.as_ref() else {
            return;
        };
        let dir = instance.dir();
        let progress = instance.engine.progress();
        let machine = self.machine.get_mut().unwrap_or_else(PoisonError::into_inner).take();
        let dead = match machine {
            Some(mut machine) => {
                if let Err(e) = machine.kill() {
                    progress.warn(&format!(
                        "instance {} could not be removed: its VM could not be killed ({}); the next devvm command \
                         retries",
                        dir.name(),
                        e.message()
                    ));
                    return;
                }
                Some(machine.record())
            }
            None => None,
        };
        let engine = &instance.engine;
        // Without the op lock the record stays, but the dead machine's files go all the same.
        let leftovers_only = || {
            if let Some(dead) = &dead {
                remove_leftovers(engine, dir, dead);
            }
        };
        match dir.try_op_exclusive() {
            Ok(Some(op)) => {
                if let Some(dead) = &dead
                    && let Err(e) = dir.retire_machine(&op, dead, engine.host(), &mut warn_for(engine, dir))
                {
                    progress.warn(&format!(
                        "instance {} still has a record naming its dead VM ({}); the next devvm command clears it",
                        dir.name(),
                        e.message()
                    ));
                }
                remove_ssh_entry(engine, dir);
                if let Err(e) = dir.destroy(op) {
                    progress.warn(&format!(
                        "instance {} could not be removed ({}); the next devvm command retries",
                        dir.name(),
                        e.message()
                    ));
                }
            }
            Ok(None) => {
                leftovers_only();
                progress.warn(&format!(
                    "instance {} is busy with another devvm command and was not removed; the next devvm command \
                     removes it",
                    dir.name()
                ));
            }
            // Already removed by someone else.
            Err(e) if e.kind() == ErrorKind::NotFound => leftovers_only(),
            Err(e) => {
                leftovers_only();
                progress.warn(&format!(
                    "instance {} could not be removed ({}); the next devvm command retries",
                    dir.name(),
                    e.message()
                ));
            }
        }
    }
}

impl Vm {
    /// Runs `f` with an SFTP session to the guest, over the connection that found it ready, under the shared op lock
    /// that keeps `stop`, `remove` and `reboot` from ending the machine while `f` uses it.
    pub(crate) fn with_sftp<T>(&self, f: impl FnOnce(&Sftp) -> Result<T>) -> Result<T> {
        let op = self.instance().dir().op_shared()?;
        self.kept(
            &op,
            self.reached(&op)
                .and_then(|(_, session)| f(&self.on_session(&op, &session, SshSession::sftp)?)),
        )
    }

    /// Shuts the guest down ([`ops::shut_down`]) and returns once its process has exited, under the exclusive op lock.
    /// The VM is not running afterwards, and the handle can no longer run anything. A shutdown that fails leaves the
    /// machine for the drop to kill: it is never forced here.
    pub(crate) fn shutdown(&self) -> Result<()> {
        let op = self.instance().dir().op_exclusive()?;
        self.kept(&op, self.shut_down(&op))
    }

    fn shut_down(&self, op: &OpExclusive) -> Result<()> {
        let instance = self.instance();
        let dir = instance.dir();
        let mut slot = self.machine.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(machine) = slot.as_mut() else {
            return Err(Error::new(ErrorKind::Internal, "this VM is no longer running"));
        };
        // A connection to a guest that shuts down is of no further use.
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let record = read_record(&instance.engine, dir, op)?;
        let guest = instance.engine.guests().os(record.guest)?;
        ops::shut_down(&instance.engine, dir, op, &*guest, &mut **machine)?;
        let dead = slot.take().expect("the machine was just shut down").record();
        dir.retire_machine(op, &dead, instance.engine.host(), &mut warn_for(&instance.engine, dir))
    }

    fn rebooted(&self, op: &OpExclusive) -> Result<()> {
        let instance = self.instance();
        let session = ops::reboot(&instance.engine, instance.dir(), op);
        // After a failed reboot the old session can still look alive while it points at the old boot: drop it.
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session.as_ref().ok().cloned();
        session.map(drop)
    }

    /// `result` of an operation that still holds `op`, with the serial log an error names copied beside the run's log
    /// and its end added ([`keep_serial_log`]).
    fn kept<T>(&self, op: &impl OpHeld, result: Result<T>) -> Result<T> {
        result.map_err(|error| self.keep_with(op, error, keep_serial_log))
    }

    /// `error` of an operation that still holds `_op`, through `keep` when it names this VM's serial log: the log goes
    /// with the instance, and the error is read after it. Under the lock no other command removes the instance or puts
    /// another in its place.
    fn keep_with(&self, _op: &impl OpHeld, error: Error, keep: KeepLog) -> Error {
        let instance = self.instance();
        let engine = &instance.engine;
        let serial = instance.dir().serial_log();
        if error.serial_log() != Some(&serial) {
            return error;
        }
        // Each launch empties the log, and another command can have launched the instance since the last copy. A launch
        // that is not known shares no copy.
        let launch = instance.dir().record().ok().and_then(|record| record.machine);
        let launch = launch.map(|recorded| recorded.machine.process);
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let mut last = kept.take().and_then(|(of, copy)| (Some(of) == launch).then_some(copy));
        let error = keep(
            &engine.dirs().logs(),
            &**engine.clock(),
            &serial,
            &mut last,
            &mut |warning| engine.progress().warn(warning),
            error,
        );
        *kept = launch.zip(last);
        error
    }

    /// The guest and the session for one operation, which holds `op`.
    fn reached(&self, op: &OpShared) -> Result<(Arc<dyn GuestOs>, SshSession)> {
        let instance = self.instance();
        let record = read_record(&instance.engine, instance.dir(), op)?;
        let guest = instance.engine.guests().os(record.guest)?;
        let cached = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|session| session.is_alive())
            .cloned();
        let session = match cached {
            Some(session) => session,
            None => self.connect_and_cache(&record, op)?,
        };
        Ok((guest, session))
    }

    /// A new connection to the guest `record` names, which becomes the cached session: the one stored last stays.
    fn connect_and_cache(&self, record: &InstanceRecord, op: &OpShared) -> Result<SshSession> {
        let instance = self.instance();
        let fresh = ops::reach(&instance.engine, instance.dir(), record, op)?.1;
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(fresh.clone());
        Ok(fresh)
    }

    /// Runs `attempt` on `session`. A cached session may have ended unseen, so an `attempt` that fails before anything
    /// of it reached the guest ([`is_not_started`]) is run once more on a new connection, which replaces the cached
    /// one. Any other failure is the result: a command that was sent is never run again. When the new connection cannot
    /// be made, the result is that failure, kind kept, with the first one named after it. `op` is the lock `reached`
    /// was given.
    fn on_session<T>(
        &self,
        op: &OpShared,
        session: &SshSession,
        mut attempt: impl FnMut(&SshSession) -> Result<T>,
    ) -> Result<T> {
        match attempt(session) {
            Err(first) if is_not_started(&first) => match self.reconnect(op) {
                Ok(fresh) => attempt(&fresh),
                Err(failed) => {
                    Err(failed.with_step_naming(&first, |first| format!("the first attempt failed: {first}")))
                }
            },
            result => result,
        }
    }

    /// A new connection to the guest, which becomes the cached session. A failure leaves no cached session. Each
    /// operation that failed makes its own, as a server may limit the sessions of one connection.
    fn reconnect(&self, op: &OpShared) -> Result<SshSession> {
        // Cleared before anything can fail, so a stale session is not left cached.
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let instance = self.instance();
        let record = read_record(&instance.engine, instance.dir(), op)?;
        self.connect_and_cache(&record, op)
    }

    /// Runs `attempt` on the guest and its session ([`Vm::on_session`]) under the shared op lock, and keeps the serial
    /// log of a failure.
    fn on_guest<T>(
        &self,
        mut attempt: impl FnMut(&OpShared, &Arc<dyn GuestOs>, &SshSession) -> Result<T>,
    ) -> Result<T> {
        let op = self.instance().dir().op_shared()?;
        self.kept(
            &op,
            self.reached(&op)
                .and_then(|(guest, session)| self.on_session(&op, &session, |session| attempt(&op, &guest, session))),
        )
    }

    /// Runs `cmd` in the guest, writing its output to `out` and `err` as it arrives. As [`Instance::run_to`].
    pub fn run_to(&self, cmd: &Command, out: &mut dyn Write, err: &mut dyn Write) -> Result<ExitStatus> {
        let engine = &self.instance().engine;
        self.on_guest(|op, guest, session| {
            // A warning is one line, so it names the log and holds no lines of it.
            let warn = &|lost| {
                engine
                    .progress()
                    .warn(self.keep_with(op, lost, copy_serial_log).message())
            };
            ops::run_to(&**guest, session, cmd, &mut *out, &mut *err, warn)
        })
    }
}

impl Guest for Vm {
    fn run(&self, cmd: &Command) -> Result<Output> {
        self.on_guest(|op, guest, session| {
            let mut output = ops::run(&**guest, session, cmd)?;
            output.loss = output.loss.map(|lost| self.keep_with(op, lost, keep_serial_log));
            Ok(output)
        })
    }

    fn reboot(&self) -> Result<()> {
        let op = self.instance().dir().op_exclusive()?;
        self.kept(&op, self.rebooted(&op))
    }

    fn copy_in(&self, src: &Path, dest: &str) -> Result<()> {
        let engine = &self.instance().engine;
        self.on_guest(|_, guest, session| ops::copy_in(engine, guest, session, src, dest))
    }

    fn copy_out(&self, src: &str, dest: &Path) -> Result<()> {
        let engine = &self.instance().engine;
        self.on_guest(|_, guest, session| ops::copy_out(engine, guest, session, src, dest))
    }
}
