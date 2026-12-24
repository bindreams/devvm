//! The VZ backend: launches `devvm-vz-helper` frozen from a `MachineSpec`, one helper per macOS VM, and finds it again
//! from a record. The helper's run directory names, its claim and the sweep are QEMU's ([`QmpEndpoint`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::checks::{macos_27, vz_checks};
use super::control::{Provision, Request};
use super::ending;
use super::install::LazyHelper;
use super::machine::{Helper, Launched, VzInstall, VzMachine, helper_log, wait_for_vm_end, wait_for_vm_end_by};
use super::storage::{DISK, VzStorage};
use crate::backend::qemu::backend::{abandon_launch, log_length};
use crate::backend::qemu::qmp::{QmpEndpoint, Reservation};
use crate::backend::{
    AwaitGoneOutcome, Backend, Check, Endpoint, Machine, MachineRecord, MachineSpec, MediaFormat, MediaKind,
    SerialPort, Storage, check_machine_spec, directory_of,
};
use crate::contain::{VmCommand, VmProcess};
use crate::host::{Hold, Host, ProcessWatch};
use crate::progress::Progress;
use crate::{Arch, Error, ErrorKind, Network, Result};

#[cfg(test)]
#[path = "backend_tests.rs"]
mod backend_tests;

/// The helper, as errors name it, each with its own article.
pub(super) const PROGRAM: &str = "VZ helper";

pub(crate) struct VzBackend {
    helper: Arc<LazyHelper>,
    storage: Arc<VzStorage>,
    host: &'static dyn Host,
    /// Where control sockets go (`Dirs::run`), as for QEMU, whose sweep covers both.
    run: Result<PathBuf>,
    progress: Arc<dyn Progress>,
}

impl VzBackend {
    pub(crate) fn new(
        helper: Arc<LazyHelper>,
        storage: Arc<VzStorage>,
        host: &'static dyn Host,
        run: Result<PathBuf>,
        progress: Arc<dyn Progress>,
    ) -> VzBackend {
        VzBackend {
            helper,
            storage,
            host,
            run,
            progress,
        }
    }

    fn run(&self) -> Result<&Path> {
        self.run.as_deref().map_err(Error::clone)
    }

    /// Everything of a launch after its names are reserved, up to the frozen helper and its watch.
    fn start(
        &self,
        spec: &MachineSpec,
        mode: &Mode,
        helper: &Path,
        endpoint: &QmpEndpoint,
        hold: Box<dyn Hold>,
        started: &mut Option<VmProcess>,
    ) -> Result<Started> {
        let command = VmCommand {
            args: helper_args(spec, mode, endpoint.path())?,
            clear_env: false,
            env: Vec::new(),
            cwd: Some(spec.dir.clone()),
            holds: vec![Arc::<dyn Hold>::from(hold)],
        };
        // Every launch in a directory appends to its log: this one's output begins where the file ends now.
        let log = helper_log(&spec.dir);
        let log_from = log_length(&log)?;
        let vm = started.insert(VmProcess::spawn_frozen(
            self.host,
            helper,
            command,
            spec.lifetime,
            &log,
        )?);
        let process = vm.record()?;
        let watch = self.host.watch_process(vm.id())?;
        Ok(Started {
            process,
            watch,
            log,
            log_from,
        })
    }
}

/// What a launched helper does with its bundle.
#[derive(Clone, Debug)]
pub(super) enum Mode {
    /// The first run of a freshly installed bundle gives the guest `provision`'s account.
    Run {
        provision: Option<Provision>,
    },
    Install {
        ipsw: PathBuf,
    },
}

impl Mode {
    /// The request that starts the VM in this mode.
    fn start(&self) -> Request {
        match self {
            Mode::Run { provision } => Request::Start {
                provision: provision.clone(),
            },
            Mode::Install { .. } => Request::Start { provision: None },
        }
    }
}

/// What a successful `start` knows of the process.
pub(super) struct Started {
    pub process: cosca::identity::ProcessIdRecord,
    pub watch: Arc<dyn ProcessWatch>,
    pub log: PathBuf,
    /// Where this launch's output begins in `log`.
    pub log_from: u64,
}

/// `NotSupported` for a network a macOS guest cannot be given.
fn check_vz_network(network: Network) -> Result<()> {
    if network == Network::None {
        return Err(Error::new(
            ErrorKind::NotSupported,
            "macOS guests do not support network: none yet (https://github.com/bindreams/devvm/issues/251)",
        ));
    }
    Ok(())
}

/// The contract of a VZ launch on `spec`, checked before anything starts: `NotSupported` naming what the helper cannot
/// run. The helper runs an arm64 macOS VM from the bundle that holds `disk`, with NAT, raw disks only, and SSH relayed
/// to the guest's port 22.
pub(crate) fn check_vz_spec(spec: &MachineSpec) -> Result<()> {
    check_machine_spec(spec)?;
    let refuse = |what: String| Err(Error::new(ErrorKind::NotSupported, what));
    if spec.arch != Arch::Arm64 {
        return refuse(format!("macOS guests are arm64, not {}", spec.arch.as_str()));
    }
    check_vz_network(spec.network)?;
    if spec.forwards.contains(&Endpoint::Elevated) {
        return refuse("a macOS guest has no elevated SSH endpoint: it elevates with sudo".to_owned());
    }
    if spec.profile.serial != SerialPort::Uart {
        return refuse("a macOS guest logs its own serial port; it has no virtio-serial log".to_owned());
    }
    if spec.firmware.is_some() {
        return refuse("a macOS guest boots from its own NVRAM; it takes no firmware".to_owned());
    }
    for media in &spec.media {
        if media.kind != MediaKind::Disk || media.format != MediaFormat::Raw {
            return refuse(format!(
                "a macOS guest takes only raw disks, not {} as a {:?} of format {}",
                media.path.display(),
                media.kind,
                media.format.name()
            ));
        }
    }
    if spec.disk.file_name() != Some(DISK.as_ref()) {
        return Err(Error::new(
            ErrorKind::Internal,
            format!(
                "a macOS guest's disk is its bundle's {DISK}, not {}",
                spec.disk.display()
            ),
        ));
    }
    Ok(())
}

/// The helper's command line for `spec` in `mode`, controlled through `control`: the disk's directory is the bundle.
pub(super) fn helper_args(spec: &MachineSpec, mode: &Mode, control: &Path) -> Result<Vec<OsString>> {
    let bundle = directory_of(&spec.disk, "the instance disk")?;
    let mut args: Vec<OsString> = vec![
        "--control".into(),
        control.into(),
        "--bundle".into(),
        bundle.into(),
        "--cpus".into(),
        spec.cpus.to_string().into(),
        "--memory".into(),
        (spec.memory >> 20).to_string().into(),
        "--serial-log".into(),
        spec.serial_log.clone().into(),
        "--ending".into(),
        ending::ending_file(&spec.serial_log).into(),
    ];
    if let Mode::Install { ipsw } = mode {
        debug_assert!(
            spec.media.is_empty() && spec.forwards.is_empty(),
            "an install attaches nothing"
        );
        args.extend(["install".into(), "--ipsw".into(), ipsw.into()]);
        return Ok(args);
    }
    args.push("run".into());
    if !spec.forwards.is_empty() {
        args.push("--relay".into());
    }
    for media in &spec.media {
        // The helper reads a trailing `,ro` as read-only; devvm names no file that way.
        debug_assert!(!media.path.as_os_str().as_encoded_bytes().ends_with(b",ro"));
        let mut disk: OsString = media.path.clone().into();
        if media.readonly {
            disk.push(",ro");
        }
        args.extend(["--disk".into(), disk]);
    }
    Ok(args)
}

impl VzBackend {
    /// [`Backend::launch`], whose first start gives the guest the account `provision` names: a freshly installed
    /// bundle's.
    pub(crate) fn launch_provisioned(&self, spec: &MachineSpec, provision: Provision) -> Result<Box<dyn Machine>> {
        let mode = Mode::Run {
            provision: Some(provision),
        };
        let launched = self.launch_helper(spec, &mode)?;
        Ok(Box::new(VzMachine::launched(launched, spec.forwards.clone())))
    }

    /// Starts the helper frozen to install macOS from the restore image `ipsw` into the bundle of `spec.disk`, an empty
    /// file of the disk's size. Refuses as [`Backend::launch`] does.
    pub(crate) fn launch_install(&self, spec: &MachineSpec, ipsw: &Path) -> Result<VzInstall> {
        let mode = Mode::Install { ipsw: ipsw.to_owned() };
        self.launch_helper(spec, &mode).map(VzInstall::new)
    }

    /// Starts the helper frozen in the instance directory, in `mode`; resuming it sends `mode`'s start. Refuses
    /// first, starting nothing: what the helper cannot run ([`check_vz_spec`]), a host older than macOS 27
    /// (`Unavailable`). Resolving the helper here may download it. Waits for any VM still writing the serial log
    /// ([`wait_for_vm_end`]) so the helper's lock does not block unseen, and then forgets how that VM ended, so that
    /// what is read later is this helper's.
    fn launch_helper(&self, spec: &MachineSpec, mode: &Mode) -> Result<Launched> {
        check_vz_spec(spec)?;
        macos_27(&self.host.macos_version())?;
        wait_for_vm_end(self.host, &*self.progress, &spec.serial_log)?;
        ending::forget(&ending::ending_file(&spec.serial_log))?;
        let run = self.run()?;
        QmpEndpoint::prepare_run_dir(self.host, run)?;
        let helper = self.helper.get()?;
        let Reservation { endpoint, claim, hold } = QmpEndpoint::reserve(self.host, run, &*self.progress)?;
        let mut vm = None;
        match self.start(spec, mode, &helper, &endpoint, hold, &mut vm) {
            Ok(started) => {
                let record = MachineRecord {
                    process: started.process.clone(),
                    control: endpoint.path().display().to_string(),
                    ssh: Vec::new(),
                    serial_log: spec.serial_log.clone(),
                    leftovers: endpoint.launch_files().to_vec(),
                    claim: Some(claim.clone()),
                    no_reboot: spec.profile.no_reboot,
                };
                Ok(Launched {
                    helper: Helper::launched(
                        vm.expect("a started launch has its process"),
                        started,
                        record,
                        claim,
                        self.host,
                        self.progress.clone(),
                    ),
                    start: mode.start(),
                })
            }
            Err(error) => Err(abandon_launch(
                self.host,
                &*self.progress,
                vm.as_mut(),
                &endpoint,
                &claim,
                error,
                PROGRAM,
            )),
        }
    }
}

impl VzBackend {
    /// [`Backend::launch`] as the VZ machine itself, which can take a disk while it runs ([`VzMachine::attach_usb`]).
    pub(crate) fn launch_vz(&self, spec: &MachineSpec) -> Result<VzMachine> {
        let launched = self.launch_helper(spec, &Mode::Run { provision: None })?;
        Ok(VzMachine::launched(launched, spec.forwards.clone()))
    }
}

impl Backend for VzBackend {
    /// [`VzBackend::launch_helper`] to run the bundle's VM.
    fn launch(&self, spec: &MachineSpec) -> Result<Box<dyn Machine>> {
        Ok(Box::new(self.launch_vz(spec)?))
    }

    /// A record without a claim is refused: a session is only made against a machine's own files, which the claim says.
    /// `NotFound` once the helper has exited, though its VM's process may still be ending ([`Backend::await_gone`]).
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
        Ok(Box::new(VzMachine::attached(
            vm,
            watch,
            record.clone(),
            claim,
            self.host,
            self.progress.clone(),
        )?))
    }

    /// Waits for the VM's process, which outlives the helper ([`wait_for_vm_end`]).
    fn await_gone(&self, record: &MachineRecord) -> Result<()> {
        wait_for_vm_end(self.host, &*self.progress, &record.serial_log)
    }

    fn await_gone_by(&self, record: &MachineRecord, deadline: Instant) -> Result<AwaitGoneOutcome> {
        let gone = wait_for_vm_end_by(self.host, &*self.progress, &record.serial_log, deadline)?;
        Ok(if gone {
            AwaitGoneOutcome::Gone
        } else {
            AwaitGoneOutcome::ProcessRemains
        })
    }

    /// What the helper left ([`ending`]).
    fn take_failure(&self, record: &MachineRecord) -> Option<Error> {
        ending::take(&ending::ending_file(&record.serial_log), &*self.progress)?.err()
    }

    fn storage(&self) -> &dyn Storage {
        &*self.storage
    }

    /// Nothing: the helper's files are in the run directory QEMU's machines share, which the QEMU backend sweeps (every
    /// engine has it; the sweep covers both backends' launches, which are named alike). One sweep per reap.
    fn sweep(&self, _warn: &mut dyn FnMut(String)) {}

    /// Always `Ok`: a Mac that cannot run macOS guests still runs Linux and Windows guests.
    fn check_available(&self) -> Result<()> {
        Ok(())
    }

    fn check_network(&self, network: Network) -> Result<()> {
        check_vz_network(network)
    }

    fn checks(&self) -> Vec<Check> {
        vz_checks(&self.helper, self.host)
    }

    /// The helper does not save a running machine's memory.
    fn can_save_memory(&self) -> bool {
        false
    }
}
