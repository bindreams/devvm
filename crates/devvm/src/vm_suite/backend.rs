//! The QEMU backend against the contract every backend meets, and against QEMU's own behaviour.
//!
//! Most of these machines run firmware only, on an empty qcow2: no guest OS boots, so they need the sidecar and the host's hypervisor and
//! nothing else. A firmware-only machine does not end on `system_powerdown` (the `POWERDOWN` event arrives, the process
//! stays), so the contract functions that wait for a graceful end run on [`QemuGuestTarget`], which boots Ubuntu.

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::fixture::{VmEngine, vm_engine};
use super::os::Watch;
use super::waits::ANSWER_BOUND;
use crate::access::keys::InstanceKeys;
use crate::backend::contract::{self, ContractTarget};
use crate::backend::qemu::backend::QemuBackend;
use crate::backend::qemu::qmp::{Qmp, QmpEndpoint};
use crate::backend::qemu::sidecar::QemuInstall;
use crate::backend::qemu::storage::QemuStorage;
use crate::backend::{
    AwaitEndOutcome, AwaitGoneOutcome, Backend, Check, DeviceProfile, DiskBus, Endpoint, FileClaim, Firmware, Machine,
    MachineRecord, MachineSpec, Media, MediaKind, NetModel, RequestBounds, SerialPort, Storage, Video,
};
use crate::contain::{Lifetime, VmProcess};
use crate::engine::Engine;
use crate::engine::keys::target_for;
use crate::engine::ready::connect_ready;
use crate::guest::linux::LinuxGuest;
use crate::guest::{GuestOs, SeedKeys, SeedSpec};
use crate::host::{self, HoldOutcome, Host, ProcessWatch};
use crate::instance::name::InstanceName;
use crate::instance::record::InstanceId;
use crate::media::{SeedFile, write_cidata_image};
use crate::recipe::Recipe;
use crate::store::layers::layers_tests::{key, request};
use crate::store::layers::{Built, ChainLease, LayerStore};
use crate::test_groups::{Group, unicode_socket_dir, vm_group};
use crate::test_support::fixtures::stderr_progress;
use crate::test_support::fixtures::{MemoryProgress, UNICODE_DIR, unicode_home};
use crate::test_support::host::{NO_GUEST_RESET, WINDOWS_11};
use crate::test_support::qemu::{ScratchRun, assert_unicode_socket_path, lazy_at, qemu_sidecar, scratch_run};
use crate::{Arch, BuildOptions, Error, ErrorKind, Network, Result};

#[cfg(windows)]
#[path = "backend_windows.rs"]
mod backend_windows;

// The target ==========================================================================================================

/// What a test needs to know of each machine it launched through a [`QemuTarget`], by instance. Of an instance launched
/// twice, only the last launch is kept.
#[derive(Default)]
struct Watches {
    /// Gives how the process ended after it is gone: a success for an exit with 0, a failure otherwise.
    processes: Mutex<HashMap<InstanceId, Arc<Watch>>>,
    /// Where the control socket is: every launch has its own, so it is known only from the machine's record.
    endpoints: Mutex<HashMap<InstanceId, QmpEndpoint>>,
}

impl Watches {
    /// Panics when the launched process cannot be watched (or this host watches none), or the watch is on another
    /// process than the record's.
    fn launched(&self, id: InstanceId, record: &MachineRecord) {
        self.endpoints
            .lock()
            .unwrap()
            .insert(id, QmpEndpoint::from_record(&record.control));
        self.processes.lock().unwrap().remove(&id);
        let pid = record.process.pid;
        let Some(watch) = Watch::new(pid).unwrap_or_else(|e| panic!("cannot watch the launched QEMU {pid}: {e}"))
        else {
            panic!("this host cannot watch a process, so the VM suite cannot tell how a machine ended");
        };
        // A watch stays on the process it was armed on, so the record's identity, checked after arming, is the watched
        // process's.
        let recorded = VmProcess::attach(&record.process)
            .unwrap_or_else(|e| panic!("cannot check the identity of the launched QEMU {pid}: {e}"));
        assert!(
            recorded.is_some(),
            "the launched QEMU {pid} ended before it was watched"
        );
        self.processes.lock().unwrap().insert(id, Arc::new(watch));
    }

    /// Waits for the process of `id`'s last launch to exit and returns how it ended; `None` when `id` was not launched
    /// here. The wait holds no lock, so a slow exit does not stall other launches.
    fn exit_status(&self, id: InstanceId) -> Option<ExitStatus> {
        let watch = self.processes.lock().unwrap().get(&id).cloned();
        watch.map(|watch| watch.exit_status())
    }
}

/// A [`QemuBackend`] that keeps a [`Watch`] of every machine launched through it, so that how it ended is known after the
/// process is gone (a graceful end exits 0, a kill does not).
struct Observing {
    inner: QemuBackend,
    watches: Arc<Watches>,
}

impl Backend for Observing {
    fn launch(&self, spec: &MachineSpec) -> Result<Box<dyn Machine>> {
        let machine = self.inner.launch(spec)?;
        self.watches.launched(spec.id, &machine.record());
        Ok(machine)
    }

    fn attach(&self, rec: &MachineRecord) -> Result<Box<dyn Machine>> {
        self.inner.attach(rec)
    }

    fn await_gone(&self, rec: &MachineRecord) -> Result<()> {
        self.inner.await_gone(rec)
    }

    fn await_gone_by(&self, rec: &MachineRecord, deadline: Instant) -> Result<AwaitGoneOutcome> {
        self.inner.await_gone_by(rec, deadline)
    }

    fn take_failure(&self, rec: &MachineRecord) -> Option<crate::Error> {
        self.inner.take_failure(rec)
    }

    fn storage(&self) -> &dyn Storage {
        self.inner.storage()
    }

    fn sweep(&self, warn: &mut dyn FnMut(String)) {
        self.inner.sweep(warn);
    }

    fn check_available(&self) -> Result<()> {
        self.inner.check_available()
    }

    fn check_network(&self, network: Network) -> Result<()> {
        self.inner.check_network(network)
    }

    fn checks(&self) -> Vec<Check> {
        self.inner.checks()
    }

    fn can_save_memory(&self) -> bool {
        self.inner.can_save_memory()
    }
}

fn backend_over(bin: &Path, host: &'static dyn Host, run: &Path) -> QemuBackend {
    let install = lazy_at(bin);
    let storage = Arc::new(QemuStorage::new(install.clone(), host));
    QemuBackend::new(install, storage, host, Ok(run.to_path_buf()), stderr_progress())
}

/// A spec for a firmware-only machine in `dir`, of the host's architecture on the host's accelerator.
fn spec_in(dir: &Path, id: InstanceId, lifetime: Lifetime) -> MachineSpec {
    let accel = host::current()
        .accelerator(Arch::host())
        .unwrap_or_else(|e| panic!("the VM tests need the host's hypervisor: {e}; {}", vm_group::OPT_OUT));
    MachineSpec {
        id,
        dir: dir.to_path_buf(),
        arch: Arch::host(),
        accel,
        cpus: 1,
        memory: 512 << 20,
        network: Network::Nat,
        disk: dir.join("disk.img"),
        media: Vec::new(),
        profile: DeviceProfile {
            disk: DiskBus::Virtio,
            net: NetModel::Virtio,
            video: Video::None,
            serial: SerialPort::Uart,
            no_reboot: false,
        },
        firmware: None,
        forwards: vec![Endpoint::Normal],
        serial_log: dir.join("serial.log"),
        lifetime,
    }
}

struct QemuTarget {
    backend: Arc<Observing>,
    install: Arc<QemuInstall>,
    watches: Arc<Watches>,
    /// The runtime directory of this target's machines: its own, so a sweep of it sees no other test's files.
    run: ScratchRun,
}

impl QemuTarget {
    fn new(install: &Arc<QemuInstall>) -> QemuTarget {
        QemuTarget::on(install, host::current())
    }

    fn on(install: &Arc<QemuInstall>, host: &'static dyn Host) -> QemuTarget {
        let watches = Arc::new(Watches::default());
        let run = scratch_run();
        QemuTarget {
            backend: Arc::new(Observing {
                inner: backend_over(&install.bin, host, run.path()),
                watches: watches.clone(),
            }),
            install: install.clone(),
            watches,
            run,
        }
    }

    /// The control socket of the machine last launched from `spec`.
    fn endpoint(&self, spec: &MachineSpec) -> QmpEndpoint {
        self.watches.endpoints.lock().unwrap()[&spec.id].clone()
    }

    /// [`ContractTarget::launch_elsewhere`]: the launcher is given `spec`'s directory and id, and `more` after the run
    /// directory.
    fn launch_with(&self, spec: &MachineSpec, more: &[&Path]) -> Result<MachineRecord> {
        let mut args = vec![
            self.install.bin.display().to_string(),
            spec.dir.display().to_string(),
            spec.id.to_string(),
            self.run.path().display().to_string(),
        ];
        args.extend(more.iter().map(|path| path.display().to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = crate::test_support::helper::command("qemu-launcher", &args)
            .output()
            .expect("the launcher should run");
        assert!(
            output.status.success(),
            "the launcher failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let record: MachineRecord = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "the launcher printed no machine record ({e}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        });
        self.watches.launched(spec.id, &record);
        Ok(record)
    }

    /// The machine `n` under `root`, its disk made by the backend's own storage over a layer.
    fn prepared(&self, root: &Path, n: u32, edit: impl FnOnce(&mut MachineSpec)) -> (MachineSpec, ChainLease) {
        let world = crate::store::layers::layers_tests::env(root);
        let parent = self.parent_layer(&world.store);
        let mut spec = self.spec(root, n);
        edit(&mut spec);
        std::fs::create_dir_all(&spec.dir).unwrap();
        self.backend
            .storage()
            .create_instance_disk(parent.tip().dir(), &spec.disk, Some(1 << 20))
            .unwrap();
        (spec, parent)
    }
}

impl ContractTarget for QemuTarget {
    fn backend(&self) -> Arc<dyn Backend> {
        self.backend.clone()
    }

    /// A layer holding an empty qcow2 and the UEFI variables template of the host's architecture: firmware boots, finds
    /// nothing to boot, and waits.
    fn parent_layer(&self, store: &LayerStore) -> ChainLease {
        store
            .build(&request(key(1)), None, |staging| {
                self.backend
                    .storage()
                    .create_blank_disk(1 << 20, Arch::host(), staging.dir)?;
                Ok(Built::default())
            })
            .unwrap()
    }

    fn spec(&self, root: &Path, n: u32) -> MachineSpec {
        spec_in(
            &root.join(format!("machine-{n}")),
            InstanceId::random(),
            Lifetime::OutlivesOwner,
        )
    }

    fn launch_elsewhere(&self, spec: &MachineSpec) -> Result<MachineRecord> {
        self.launch_with(spec, &[])
    }

    fn shutdown_elsewhere(&self, record: &MachineRecord) -> Result<()> {
        let output = crate::test_support::helper::command(
            "qemu-shutdown",
            &[
                &self.install.bin.display().to_string(),
                &serde_json::to_string(record).unwrap(),
                &self.run.path().display().to_string(),
            ],
        )
        .output()
        .expect("the shutdown helper should run");
        if output.status.success() {
            Ok(())
        } else {
            Err(crate::Error::new(
                ErrorKind::Internal,
                format!(
                    "the shutdown helper failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                ),
            ))
        }
    }

    fn ended_gracefully(&self, spec: &MachineSpec) -> bool {
        self.watches.exit_status(spec.id).is_some_and(|status| status.success())
    }

    fn has_run(&self, spec: &MachineSpec) -> bool {
        self.endpoint(spec).path().exists() || std::fs::metadata(&spec.serial_log).is_ok_and(|log| log.len() > 0)
    }

    fn leftover_files(&self) -> Vec<PathBuf> {
        files_in_run(self.run.path())
    }
}

/// What the runtime directory `run` (which must exist) holds, but for the `runtime.lock` that stays there for good.
pub(crate) fn files_in_run(run: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(run)
        .unwrap_or_else(|e| panic!("cannot list {}: {e}", run.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.file_name().is_some_and(|name| name != "runtime.lock"))
        .collect()
}

/// Helper `qemu-launcher <qemu bin> <instance dir> <instance id> <run dir> [<keys dir>]`: launches an `OutlivesOwner`
/// machine, resumes and releases it, prints its record and exits, leaving the machine running. The disk was made by the
/// test. With a keys directory the machine is a [`guest_spec_in`] guest's; without, firmware only.
pub(crate) fn qemu_launcher(args: &[String]) {
    let backend = backend_over(Path::new(&args[0]), host::current(), Path::new(&args[3]));
    let (dir, id) = (Path::new(&args[1]), args[2].parse().expect("the instance id"));
    let spec = match args.get(4) {
        None => spec_in(dir, id, Lifetime::OutlivesOwner),
        Some(keys) => {
            let keys = InstanceKeys::read(Path::new(keys)).expect("the keys the test wrote");
            guest_spec_in(dir, id, Lifetime::OutlivesOwner, &keys)
        }
    };
    let mut machine = backend.launch(&spec).expect("the machine should launch");
    machine.resume().expect("the machine should resume");
    machine.release().expect("the machine should release");
    println!("{}", serde_json::to_string(&machine.record()).unwrap());
}

/// Helper `qemu-shutdown <qemu bin> <machine record json> <run dir>`: attaches to the machine and shuts it down.
pub(crate) fn qemu_shutdown(args: &[String]) {
    let backend = backend_over(Path::new(&args[0]), host::current(), Path::new(&args[2]));
    let record: MachineRecord = serde_json::from_str(&args[1]).expect("the argument is a machine record");
    let mut machine = backend.attach(&record).expect("the machine should be attachable");
    contract::shut_down(&mut *machine).expect("the machine should shut down");
}

// The contract on a guest =============================================================================================

/// The processors and memory of a guest the contract boots.
const GUEST_CPUS: u32 = 2;
const GUEST_MEMORY: u64 = 2 << 30;

/// The name the contract's machines have in the guest and in the errors of the wait for it.
const GUEST_NAME: &str = "contract";

/// A spec for a machine that boots the Ubuntu layer in `dir`: a seed that lets in the holder of `keys`. The seed is
/// written into `dir`, which must exist.
fn guest_spec_in(dir: &Path, id: InstanceId, lifetime: Lifetime, keys: &InstanceKeys) -> MachineSpec {
    let seed_dir = dir.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let seed = LinuxGuest
        .instance_seed(
            host::current(),
            &SeedSpec {
                hostname: GUEST_NAME.to_owned(),
                dir: seed_dir,
                instance_id: id,
                keys: SeedKeys {
                    client_public: keys.client_public.clone(),
                    host_private: keys.host_private.clone(),
                    host_public: keys.host_public.clone(),
                },
            },
        )
        .expect("the seed image");
    MachineSpec {
        cpus: GUEST_CPUS,
        memory: GUEST_MEMORY,
        media: vec![seed.media],
        profile: LinuxGuest.device_profile(Arch::host()),
        ..spec_in(dir, id, lifetime)
    }
}

/// A [`QemuTarget`] whose machines boot Ubuntu from the engine's base layer, so that they honour a powerdown. The
/// keys of every machine are files in the test's directory, which the launcher process reads too.
struct QemuGuestTarget {
    qemu: QemuTarget,
    engine: Arc<Engine>,
    keys: InstanceKeys,
    keys_dir: PathBuf,
    /// The recipe file's directory; the base recipe resolves relative paths against it.
    home: PathBuf,
}

impl QemuGuestTarget {
    /// Connects to the guest's `sshd` under the engine's boot bound and waits for cloud-init to finish: the guest then
    /// has `systemd-logind` listening for the power key.
    fn await_record(&self, record: &MachineRecord) -> Result<()> {
        let name = InstanceName::parse(GUEST_NAME)?;
        let target = target_for(&name, record, &self.keys)?;
        connect_ready(&self.engine, &LinuxGuest, &name, &target, record).map(drop)
    }

    fn new(install: &Arc<QemuInstall>, vm: &VmEngine, home: &Path) -> QemuGuestTarget {
        let keys = InstanceKeys::generate().unwrap();
        let keys_dir = home.join("keys");
        let warnings = keys.write(host::current(), &keys_dir).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        QemuGuestTarget {
            qemu: QemuTarget::new(install),
            engine: vm.engine.clone(),
            keys,
            keys_dir,
            home: home.to_path_buf(),
        }
    }
}

impl ContractTarget for QemuGuestTarget {
    fn backend(&self) -> Arc<dyn Backend> {
        self.qemu.backend()
    }

    /// The Ubuntu base: built into the engine's store the first time in a test process, and found there afterwards.
    fn parent_layer(&self, _store: &LayerStore) -> ChainLease {
        let recipe = Recipe::parse("from: ubuntu-24.04\nsteps: []\n", &self.home.join("r.devvm.yaml")).unwrap();
        self.engine.build(&recipe, &BuildOptions::default()).unwrap().chain
    }

    fn spec(&self, root: &Path, n: u32) -> MachineSpec {
        guest_spec_in(
            &root.join(format!("machine-{n}")),
            InstanceId::random(),
            Lifetime::OutlivesOwner,
            &self.keys,
        )
    }

    /// The layer holds a guest, which the 1 MiB disk of the firmware-only machines is too small for.
    fn disk_size(&self) -> Option<u64> {
        None
    }

    fn launch_elsewhere(&self, spec: &MachineSpec) -> Result<MachineRecord> {
        self.qemu.launch_with(spec, &[&self.keys_dir])
    }

    /// Waits here for the guest, so that the other process never sends the powerdown to one that cannot act on it.
    fn shutdown_elsewhere(&self, record: &MachineRecord) -> Result<()> {
        self.await_record(record)?;
        self.qemu.shutdown_elsewhere(record)
    }

    fn ended_gracefully(&self, spec: &MachineSpec) -> bool {
        self.qemu.ended_gracefully(spec)
    }

    fn has_run(&self, spec: &MachineSpec) -> bool {
        self.qemu.has_run(spec)
    }

    fn leftover_files(&self) -> Vec<PathBuf> {
        self.qemu.leftover_files()
    }

    fn await_booted(&self, machine: &dyn Machine) -> Result<()> {
        self.await_record(&machine.record())
    }
}

#[skuld::test]
fn vm_qemu_guest_shutdown_stops_the_process(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(vm_engine)] vm: &VmEngine,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::shutdown_stops_the_process(&QemuGuestTarget::new(install, vm, home), home);
}

#[skuld::test]
fn vm_qemu_guest_shutdown_from_another_process_stops_the_machine(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(vm_engine)] vm: &VmEngine,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::shutdown_from_another_process_stops_the_machine(&QemuGuestTarget::new(install, vm, home), home);
}

#[skuld::test]
fn vm_qemu_guest_a_released_machine_outlives_its_launcher_and_attach_finds_it(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(vm_engine)] vm: &VmEngine,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_released_machine_outlives_its_launcher_and_attach_finds_it(
        &QemuGuestTarget::new(install, vm, home),
        home,
    );
}

/// A kill and a shutdown of a running guest each leave no `<16 hex>.sock`, `.sock.lock` or `.sock.hold`.
#[skuld::test]
fn vm_qemu_guest_shutdown_removes_the_socket_lock_and_claim_files(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(vm_engine)] vm: &VmEngine,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_running_machine_leaves_no_leftovers_after_kill_or_shutdown(
        &QemuGuestTarget::new(install, vm, home),
        home,
    );
}

// Helpers =============================================================================================================

fn is_running(record: &MachineRecord) -> bool {
    VmProcess::attach(&record.process).unwrap().is_some()
}

/// The watch of the machine's process, as a session needs one.
fn watch_of(record: &MachineRecord) -> Arc<dyn ProcessWatch> {
    let vm = VmProcess::attach(&record.process)
        .unwrap()
        .expect("the machine's process runs");
    host::current().watch_process(vm.id()).unwrap()
}

/// A QMP session with the machine of `record`.
fn session_of(record: &MachineRecord) -> Qmp {
    let endpoint = QmpEndpoint::from_record(&record.control);
    let claim = record.claim.as_ref().expect("a QEMU machine has a claim");
    Qmp::connect(
        host::current(),
        &endpoint,
        claim,
        &watch_of(record),
        &MemoryProgress::default(),
    )
    .unwrap()
}

/// The host port QEMU has bound for the machine's first forward, read over QMP.
fn forwarded_host_port(record: &MachineRecord) -> u16 {
    let mut qmp = session_of(record);
    qmp.forwarded_ports().unwrap()[0].host
}

fn run_state(record: &MachineRecord) -> String {
    let mut qmp = session_of(record);
    qmp.query_status().unwrap().state
}

// The contract ========================================================================================================

#[skuld::test]
fn vm_qemu_launch_reports_a_live_process_and_loopback_endpoints(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::launch_reports_a_live_process_and_loopback_endpoints(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_a_frozen_machine_has_not_run_and_kill_leaves_nothing(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_frozen_machine_has_not_run_and_kill_leaves_nothing(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_a_spec_the_contract_refuses_is_refused_and_leaves_nothing(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_spec_the_contract_refuses_is_refused_and_leaves_nothing(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_a_released_machine_outlives_its_launcher_and_attach_finds_it(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_released_machine_outlives_its_launcher_and_attach_finds_it(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_kill_returns_only_after_the_process_has_exited(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::kill_returns_only_after_the_process_has_exited(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_attach_to_a_dead_machine_fails(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::attach_to_a_dead_machine_fails(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_storage_writes_only_into_staging(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::storage_writes_only_into_staging(&QemuTarget::new(install), home);
}

#[skuld::test]
fn vm_qemu_concurrent_launches_get_distinct_processes_and_endpoints(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::concurrent_launches_get_distinct_processes_and_endpoints(&QemuTarget::new(install), home);
}

// QEMU only ===========================================================================================================

/// A FAT image of one file at `home/name`, as the medium kind `kind`.
fn media_of(home: &Path, name: &str, kind: MediaKind, readonly: bool) -> Media {
    let files = [SeedFile {
        name: "a".to_owned(),
        bytes: b"1".to_vec(),
    }];
    write_cidata_image(host::current(), &files, kind, readonly, 0, &home.join(name)).unwrap()
}

#[skuld::test]
fn vm_qemu_a_usb_disk_is_attached_read_only_and_removable(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |spec| {
        spec.media = vec![
            media_of(home, "answer.img", MediaKind::UsbDisk, false),
            media_of(home, "seed.img", MediaKind::UsbDisk, true),
        ];
    });
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();

    let blocks = session_of(&machine.record()).query_block().unwrap();

    // The media are the drives `m0` (writable) and `m1` (read-only), in the order they were given.
    let block = |drive: &str| {
        blocks
            .iter()
            .find(|block| block.device == drive)
            .unwrap_or_else(|| panic!("no drive {drive} in {blocks:?}"))
    };
    for (drive, read_only) in [("m0", false), ("m1", true)] {
        assert!(block(drive).removable, "{drive} is not removable: {blocks:?}");
        let inserted = block(drive).inserted.as_ref().expect("the medium is inserted");
        assert_eq!(inserted.ro, read_only, "{drive}: {blocks:?}");
    }
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_a_killed_frozen_machine_leaves_no_socket_file_no_lock_file_and_no_serial_content(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();

    machine.kill(None).unwrap();

    assert_eq!(target.leftover_files(), Vec::<PathBuf>::new());
    assert!(!spec.serial_log.exists() || std::fs::metadata(&spec.serial_log).unwrap().len() == 0);
}

/// What a late `Vm::drop` of an earlier machine does must not touch the files of a later one.
#[skuld::test]
fn vm_qemu_deleting_an_earlier_machines_leftovers_leaves_the_next_launches_files(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut first = target.backend().launch(&spec).unwrap();
    let first_record = first.record();
    first.kill(None).unwrap();
    let mut second = target.backend().launch(&spec).unwrap();
    let second_record = second.record();
    assert_ne!(
        first_record.control, second_record.control,
        "a launch has its own control socket"
    );

    // The machine is frozen, so QEMU has not made its socket yet: only the files the launch made exist.
    let second_claim = second_record.claim.as_ref().expect("a QEMU machine has a claim");
    let existing: Vec<&PathBuf> = second_record.leftovers.iter().filter(|path| path.exists()).collect();
    assert!(existing.contains(&&second_claim.path), "the launch made its claim file");

    first_record.remove_leftovers(host::current(), &mut |message| panic!("{message}"));

    for path in existing {
        assert!(path.exists(), "{} was deleted", path.display());
    }
    second.kill(None).unwrap();
}

/// The hold is the proof of life: QEMU holds it from the spawn on, whether or not it ever ran, and the launcher's own
/// copy is gone.
#[skuld::test]
fn vm_qemu_a_launched_machine_holds_its_claim_until_it_is_dead(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    let record = machine.record();
    let claim = record.claim.clone().expect("a QEMU machine has a claim");
    let busy = |claim: &FileClaim| matches!(host::current().hold_existing(&claim.path), Ok(HoldOutcome::Busy));
    assert!(busy(&claim), "a frozen machine holds its claim");

    machine.resume().unwrap();
    assert!(busy(&claim), "a running machine holds its claim");
    let mut warnings = Vec::new();
    record.remove_leftovers(host::current(), &mut |text| warnings.push(text));
    assert_eq!(
        warnings,
        Vec::<String>::new(),
        "a live machine's files are not deleted, silently"
    );
    assert!(record.leftovers.iter().all(|path| path.exists()));

    machine.kill(None).unwrap();
    assert!(!claim.path.exists(), "the claim goes with the machine");
}

/// A released machine outlives its launcher, and so does the hold: the process that launched it holds nothing.
#[skuld::test]
fn vm_qemu_a_released_machine_still_holds_its_claim_after_its_launcher_has_exited(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let record = target.launch_elsewhere(&spec).unwrap();
    let claim = record.claim.clone().expect("a QEMU machine has a claim");

    assert!(matches!(
        host::current().hold_existing(&claim.path),
        Ok(HoldOutcome::Busy)
    ));

    let mut machine = target.backend().attach(&record).unwrap();
    machine.kill(None).unwrap();
    assert!(!claim.path.exists());
}

/// What the runner launches with when `XDG_RUNTIME_DIR` is unset: the host's default (`Host::run_dir_default`).
#[skuld::test]
fn vm_qemu_launches_in_the_default_runtime_directory(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let run = host::current().run_dir_default(&|_| None).unwrap();
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let backend = backend_over(&install.bin, host::current(), &run);
    let mut machine = backend.launch(&spec).unwrap();
    assert!(machine.record().control.starts_with(&run.display().to_string()));

    machine.resume().unwrap();

    assert!(is_running(&machine.record()));
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_start_failure_reports_qemu_log(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let missing = home.join("no-such-firmware.fd");
    let (spec, _parent) = target.prepared(home, 0, |spec| {
        spec.firmware = Some(Firmware {
            code: missing.clone(),
            vars: None,
        });
    });
    let mut machine = target.backend().launch(&spec).unwrap();

    let error = machine.resume().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(
        error.message().contains("no-such-firmware.fd"),
        "QEMU's own message: {error}"
    );
    assert!(error.message().contains("qemu.log"), "{error}");
    assert!(!is_running(&machine.record()), "QEMU exited");
}

#[skuld::test]
fn vm_qemu_launch_with_paths_under_space_and_non_ascii(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
    #[fixture(unicode_socket_dir)] _group: &Group,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    assert!(spec.disk.to_string_lossy().contains(UNICODE_DIR));
    let mut machine = target.backend().launch(&spec).unwrap();
    assert_unicode_socket_path(target.endpoint(&spec).path());

    machine.resume().unwrap();

    assert!(is_running(&machine.record()));
    assert!(machine.record().ssh[0].addr.ip().is_loopback());
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_a_running_machine_leaves_no_leftovers_after_kill(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let running = target.leftover_files();
    assert!(
        running.contains(&target.endpoint(&spec).path().to_path_buf()),
        "a running machine has its socket: {running:?}"
    );

    machine.kill(None).unwrap();

    assert!(!is_running(&machine.record()), "QEMU exited before kill returned");
    assert_eq!(target.leftover_files(), Vec::<PathBuf>::new(), "kill left files");
    // `ended_gracefully` is false for a process nobody watched too: the status must come from this one's watch.
    let status = target
        .watches
        .exit_status(spec.id)
        .expect("the machine's process was watched");
    assert!(
        !target.ended_gracefully(&spec),
        "a kill is not a graceful end: {status}"
    );
}

#[skuld::test]
fn vm_qemu_release_before_resume_is_internal_and_on_an_attached_machine_is_ok(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    assert_eq!(machine.release().unwrap_err().kind(), ErrorKind::Internal);

    machine.resume().unwrap();
    let mut attached = target.backend().attach(&machine.record()).unwrap();
    attached.release().expect("releasing an attached machine is Ok");
    assert_eq!(
        attached.resume().unwrap_err().kind(),
        ErrorKind::Internal,
        "it already runs"
    );
    attached.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_a_frozen_machine_cannot_be_reset_or_shut_down_and_does_not_hang(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();

    assert_eq!(machine.reset().unwrap_err().kind(), ErrorKind::Internal);
    assert_eq!(
        Error::from(machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap_err()).kind(),
        ErrorKind::Internal
    );
    machine.kill(None).unwrap();
}

// Reset ---------------------------------------------------------------------------------------------------------------

#[skuld::test]
fn vm_qemu_a_reset_of_a_no_reboot_machine_is_refused_and_leaves_it_running(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |spec| spec.profile.no_reboot = true);
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let record = machine.record();
    assert!(record.no_reboot);
    let mut attached = target.backend().attach(&record).unwrap();

    for (who, error) in [
        ("launched", machine.reset().unwrap_err()),
        ("attached", attached.reset().unwrap_err()),
    ] {
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{who}: {error}");
        assert!(error.message().contains("no-reboot"), "{who}: {error}");
    }

    assert!(is_running(&record), "nothing was sent that could end QEMU");
    assert_eq!(run_state(&record), "running");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_a_system_reset_that_reaches_a_no_reboot_qemu_reports_no_reboot_and_the_process_ends(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |spec| spec.profile.no_reboot = true);
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    // A record from before the flag existed does not say the machine cannot reset, so the request reaches QEMU.
    let record = MachineRecord {
        no_reboot: false,
        ..machine.record()
    };
    let mut attached = target.backend().attach(&record).unwrap();

    let error = attached.reset().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("no-reboot"), "{error}");
    assert!(!is_running(&record), "QEMU exits at its reset under -no-reboot");
    let status = target
        .watches
        .exit_status(spec.id)
        .expect("the machine's process was watched");
    assert!(status.success(), "and exits normally: {status}");
}

#[skuld::test]
fn vm_qemu_a_system_reset_without_no_reboot_keeps_the_process_and_its_forwards(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let before = machine.record();
    let port = before.ssh[0].addr;

    machine.reset().unwrap();

    let after = machine.record();
    assert_eq!(after.process, before.process, "the same process");
    assert!(is_running(&after));
    assert_eq!(after.ssh[0].addr, port);
    assert_eq!(
        SocketAddr::from(([127, 0, 0, 1], forwarded_host_port(&after))),
        port,
        "QEMU's forward is unchanged"
    );
    assert_eq!(run_state(&after), "running");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_a_machine_found_with_attach_can_be_reset(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let mut attached = target.backend().attach(&machine.record()).unwrap();

    attached.reset().unwrap();

    assert_eq!(run_state(&machine.record()), "running");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_reset_on_a_host_without_guest_reset_is_unavailable_naming_windows_11_and_leaves_the_machine_running(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::on(install, &NO_GUEST_RESET);
    // Under -no-reboot a reset that reached QEMU would end the process, so a running machine proves none was sent.
    let (spec, _parent) = target.prepared(home, 0, |spec| spec.profile.no_reboot = true);
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();

    let error = machine.reset().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert_eq!(error.message(), WINDOWS_11);
    assert!(is_running(&machine.record()), "no system_reset reached QEMU");
    assert_eq!(run_state(&machine.record()), "running");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_whpx_error_lines_in_qemu_log_are_not_a_failure(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    // What healthy resets write: QEMU keeps running.
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(spec.dir.join("qemu.log"))
        .unwrap();
    writeln!(log, "WHPX: Failed to set register 00002095, hr=c0350005").unwrap();
    writeln!(log, "failed to get xsave state: Input/output error").unwrap();
    log.flush().unwrap();

    machine.resume().unwrap();
    machine.reset().unwrap();

    assert!(is_running(&machine.record()));
    assert_eq!(run_state(&machine.record()), "running");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_shutdown_of_a_paused_machine_fails_naming_the_state_and_returns(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let record = machine.record();
    session_of(&record).stop().unwrap();

    let error = Error::from(machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap_err());

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("paused"), "{error}");
    assert_eq!(error.serial_log(), Some(spec.serial_log.as_path()), "{error}");
    assert!(is_running(&record), "the process is alive until the test kills it");
    machine.kill(None).unwrap();
}

/// The firmware finds nothing to boot and does not act on the power button, so QEMU still runs when it is killed.
#[skuld::test]
fn vm_qemu_a_machine_killed_after_it_took_the_request_to_shut_down_has_failed(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let record = machine.record();
    machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap();
    VmProcess::attach(&record.process)
        .unwrap()
        .expect("QEMU runs on after the request")
        .kill()
        .unwrap();

    let outcome = machine.await_end_by(Instant::now() + ANSWER_BOUND).unwrap();

    let AwaitEndOutcome::Failed(error) = outcome else {
        panic!("a killed QEMU is taken for one whose guest powered off: {outcome:?}");
    };
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(
        error
            .message()
            .starts_with("the VM failed as it ended: QEMU ended with "),
        "{error}"
    );
    assert_eq!(error.serial_log(), Some(spec.serial_log.as_path()), "{error}");
    machine.kill(None).unwrap();
}

/// The machine has no session from a request, so the wait opens one, and QEMU tells it that the VM is paused.
#[skuld::test]
fn vm_qemu_the_wait_for_the_end_of_a_paused_machine_fails_naming_the_state(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let record = machine.record();
    session_of(&record).stop().unwrap();

    // A wait that goes by the process alone answers `StillRunning`, at the deadline.
    let error = machine
        .await_end_by(Instant::now() + ANSWER_BOUND)
        .expect_err("a paused VM never ends");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("the VM stopped (paused)"), "{error}");
    assert_eq!(error.serial_log(), Some(spec.serial_log.as_path()), "{error}");
    assert!(is_running(&record), "the process is alive until the test kills it");
    machine.kill(None).unwrap();
}

#[skuld::test]
fn vm_qemu_reset_of_a_paused_machine_fails_naming_the_state_and_returns(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    session_of(&machine.record()).stop().unwrap();

    let error = machine.reset().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("paused"), "{error}");
    machine.kill(None).unwrap();
}
