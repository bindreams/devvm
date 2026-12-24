//! The QEMU backend: launches QEMU frozen from a `MachineSpec` and finds it again from a record.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::args::{ArchFiles, LaunchPaths, build_args};
use super::checks::{check_available, qemu_check};
use super::machine::{QemuMachine, qemu_log};
use super::qmp::{QmpEndpoint, Reservation};
use super::sidecar::{LazyInstall, QemuInstall};
use super::storage::QemuStorage;
use super::sweep::sweep_run_dir;
use crate::backend::{
    AwaitGoneOutcome, Backend, Check, FileClaim, Machine, MachineRecord, MachineSpec, Storage, remove_files,
};
use crate::contain::{VmCommand, VmProcess};
use crate::host::{HeldFile, Hold, Host, is_absent, remove_tree};
use crate::progress::Progress;
use crate::{Error, ErrorKind, Network, Result};

#[cfg(test)]
#[path = "backend_tests.rs"]
mod backend_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "backend_frozen_tests.rs"]
mod backend_frozen_tests;

pub(crate) struct QemuBackend {
    install: Arc<LazyInstall>,
    storage: Arc<QemuStorage>,
    host: &'static dyn Host,
    /// Where control sockets go (`Dirs::run`): the user's alone, and short, because a socket path is limited
    /// (`Host::socket_path_max`). It fails only when asked for, so an engine builds on a host that cannot name it and
    /// only a launch or a sweep says so.
    run: Result<PathBuf>,
    progress: Arc<dyn Progress>,
}

impl QemuBackend {
    pub(crate) fn new(
        install: Arc<LazyInstall>,
        storage: Arc<QemuStorage>,
        host: &'static dyn Host,
        run: Result<PathBuf>,
        progress: Arc<dyn Progress>,
    ) -> QemuBackend {
        QemuBackend {
            install,
            storage,
            host,
            run,
            progress,
        }
    }
}

impl QemuBackend {
    pub(super) fn host(&self) -> &'static dyn Host {
        self.host
    }

    /// The runtime directory, or why the host cannot name it.
    pub(super) fn run(&self) -> Result<&Path> {
        self.run.as_deref().map_err(Error::clone)
    }

    /// Everything of a launch after its names are reserved, up to the frozen process and its watch. `hold` goes to the
    /// frozen process, which keeps it, unused, until it exits or is killed; the launch's own copy never outlives the
    /// spawn.
    fn start(
        &self,
        spec: &MachineSpec,
        install: &QemuInstall,
        endpoint: &QmpEndpoint,
        hold: Box<dyn Hold>,
        started: &mut Option<VmProcess>,
    ) -> Result<(MachineRecordParts, Arc<dyn crate::host::ProcessWatch>)> {
        let paths = LaunchPaths::resolve(spec, endpoint.path().to_path_buf(), &install.share)?;
        let args = build_args(spec, &paths)?;

        // An earlier run may have left files in the working directory; QEMU starts in an empty one.
        let cwd = spec.dir.join("qemu-cwd");
        remove_tree(&cwd).map_err(|e| Error::io(ErrorKind::Io, format!("cannot clear {}", cwd.display()), e))?;
        std::fs::create_dir_all(&cwd)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", cwd.display()), e))?;

        let tool = install.tool(&ArchFiles::of(spec.arch).system);
        let command = VmCommand {
            args,
            clear_env: true,
            env: install.environment(self.host.system_dirs().as_ref())?,
            cwd: Some(cwd),
            // The build stays in the cache for as long as this QEMU runs, whether or not this devvm does.
            holds: std::iter::once(Arc::<dyn Hold>::from(hold) as Arc<dyn HeldFile>)
                .chain(install.hold.clone())
                .collect(),
        };
        // Every launch in a directory appends to its `qemu.log`: this one's output begins where the file ends now.
        let log = qemu_log(&spec.dir);
        let log_from = log_length(&log)?;
        let vm = started.insert(VmProcess::spawn_frozen(self.host, &tool, command, spec.lifetime, &log)?);
        let process = vm.record()?;
        let watch = self.host.watch_process(vm.id())?;
        Ok((MachineRecordParts { process, log, log_from }, watch))
    }
}

/// `error`, after the frozen `program` of a launch that failed (`vm`, if it was spawned) has been killed and the files
/// it could have made are removed. A process that cannot be killed is named in the error: it is still there, frozen,
/// and its files stay.
pub(crate) fn abandon_launch(
    host: &dyn Host,
    progress: &dyn Progress,
    vm: Option<&mut VmProcess>,
    endpoint: &QmpEndpoint,
    claim: &FileClaim,
    error: Error,
    program: &str,
) -> Error {
    if let Some(vm) = vm
        && let Err(kill) = vm.kill()
    {
        return unkilled(error, &kill, program);
    }
    // Only this launch's own files: nobody else draws its name while its claim file is there.
    remove_files(host, &endpoint.launch_files(), Some(claim), &mut |message| {
        progress.warn(&message)
    });
    error
}

/// The error of a launch that failed (`error`) while its frozen `program` could not be killed (`kill`).
fn unkilled(error: Error, kill: &Error, program: &str) -> Error {
    error.with_step_naming(kill, |kill| {
        format!("the frozen {program} could not be killed either ({kill}) and is still running")
    })
}

/// How long the file `log` is, 0 when it is not there. A link is followed: the process appends to the file it leads to.
pub(crate) fn log_length(log: &Path) -> Result<u64> {
    match std::fs::metadata(log) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if is_absent(&e) => Ok(0),
        Err(e) => Err(Error::io(
            ErrorKind::Io,
            format!("cannot look at the VM log {}", log.display()),
            e,
        )),
    }
}

/// What a successful `start` knows of the process.
struct MachineRecordParts {
    process: cosca::identity::ProcessIdRecord,
    log: PathBuf,
    /// Where this launch's output begins in `log`.
    log_from: u64,
}

impl Backend for QemuBackend {
    /// Starts QEMU frozen, in an empty private working directory, with nothing in its environment but `SystemRoot` and
    /// a `PATH` of System32 and its own `bin`. Its output goes to `<instance>/qemu.log`. Resolving the sidecar here is
    /// the only place a launch can download it.
    ///
    /// The socket and claim file are reserved by `QmpEndpoint::reserve` and recorded in the machine's record. A host
    /// that cannot name or use the runtime directory fails the launch before anything is downloaded.
    fn launch(&self, spec: &MachineSpec) -> Result<Box<dyn Machine>> {
        let run = self.run()?;
        QmpEndpoint::prepare_run_dir(self.host, run)?;
        let install = self.install.get()?;
        let Reservation { endpoint, claim, hold } = QmpEndpoint::reserve(self.host, run, &*self.progress)?;
        let mut vm = None;
        match self.start(spec, &install, &endpoint, hold, &mut vm) {
            Ok((parts, watch)) => {
                let record = MachineRecord {
                    process: parts.process,
                    control: endpoint.path().display().to_string(),
                    ssh: Vec::new(),
                    serial_log: spec.serial_log.clone(),
                    leftovers: endpoint.launch_files().to_vec(),
                    claim: Some(claim.clone()),
                    no_reboot: spec.profile.no_reboot,
                };
                Ok(Box::new(QemuMachine::launched(
                    vm.expect("a started launch has its process"),
                    watch,
                    record,
                    claim,
                    spec.forwards.clone(),
                    parts.log,
                    parts.log_from,
                    spec.arch,
                    self.host,
                    self.progress.clone(),
                )))
            }
            Err(error) => Err(abandon_launch(
                self.host,
                &*self.progress,
                vm.as_mut(),
                &endpoint,
                &claim,
                error,
                "QEMU",
            )),
        }
    }

    /// A record without a claim is refused: a session is only made against a machine's own files, which the claim says.
    fn attach(&self, record: &MachineRecord) -> Result<Box<dyn Machine>> {
        let Some(claim) = record.claim.clone() else {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("the record of the machine at {} has no claim file", record.control),
            ));
        };
        let Some(vm) = VmProcess::attach(&record.process)? else {
            return Err(Error::new(
                ErrorKind::NotFound,
                format!("no machine is running as process {}", record.process.pid),
            ));
        };
        let watch = self.host.watch_process(vm.id())?;
        Ok(Box::new(QemuMachine::attached(
            vm,
            watch,
            record.clone(),
            claim,
            self.host,
            self.progress.clone(),
        )?))
    }

    /// Nothing to wait for: QEMU's process is the whole machine.
    fn await_gone(&self, _record: &MachineRecord) -> Result<()> {
        Ok(())
    }

    fn await_gone_by(&self, _record: &MachineRecord, _deadline: Instant) -> Result<AwaitGoneOutcome> {
        Ok(AwaitGoneOutcome::Gone)
    }

    /// Never known: the OS tells QEMU's exit status only to the process that launched it.
    fn take_failure(&self, _record: &MachineRecord) -> Option<Error> {
        None
    }

    fn storage(&self) -> &dyn Storage {
        &*self.storage
    }

    fn sweep(&self, warn: &mut dyn FnMut(String)) {
        sweep_run_dir(self.host, self.run(), warn);
    }

    fn check_available(&self) -> Result<()> {
        check_available(&self.install)
    }

    fn check_network(&self, _network: Network) -> Result<()> {
        Ok(())
    }

    fn checks(&self) -> Vec<Check> {
        vec![qemu_check(&self.install)]
    }

    /// WHPX does not support saving a running machine's memory.
    fn can_save_memory(&self) -> bool {
        false
    }
}
