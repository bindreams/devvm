//! The VZ backend against the backend contract, and what only it does, on an Apple-silicon Mac on macOS 27 or later.
//! Every test joins the `vz_group` test group (see `test_groups/shared.rs`) and holds `vz_slot`. The machines run the
//! helper `DEVVM_VZ_HELPER` names (signed as a release is) and boot clones of the installed bundle `DEVVM_MACOS_BUNDLE`
//! names.
//!
//! macOS shuts a macOS guest down only from inside, so the properties of `Machine::shutdown` do not run here.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Instant;

use zip::write::SimpleFileOptions;

use crate::Dirs;
use crate::ErrorKind;
use crate::backend::contract::{self, ContractTarget, KillsOnDrop};
use crate::backend::qemu::sidecar::sidecar_tests::{Counting, sha_of, zip_with};
use crate::backend::vz::control::TWO_VM_LIMIT;
use crate::backend::vz::install::{HELPER, HelperEntry, LazyHelper};
use crate::backend::vz::storage::{AUX, DISK, HARDWARE};
use crate::backend::{AwaitGoneOutcome, Backend, Check, Machine, MachineRecord, MachineSpec, Storage, end_machine};
use crate::config::ConfigFile;
use crate::contain::{Lifetime, VmProcess};
use crate::host;
use crate::instance::record::InstanceId;
use crate::progress::Progress;
use crate::store::fetch::Fetcher;
use crate::store::layers::layers_tests::{key, request};
use crate::store::layers::{Built, ChainLease, LayerStore};
use crate::test_groups::macos_vms::{
    open_serial_log, pid_of, record_used, refuse_other_macos_vms, vm_processes, wait_for_earlier_vms,
};
use crate::test_groups::{Group, MACOS_BUNDLE_VAR, vz_group};
use crate::test_harness::VZ;
use crate::test_support::fixtures::{ChannelProgress, stderr_progress, unicode_home};
use crate::test_support::qemu::helper_at;
use crate::test_support::qemu::{ScratchRun, scratch_run};
use crate::test_support::qemu_dir::{VZ_HELPER_VAR, vz_helper_path_from_env};
use crate::test_support::vz::{backend_with, spec_in};
use crate::vm_suite::backend::files_in_run;

mod guest;

skuld::default_labels!(VZ);

// Fixtures ============================================================================================================

/// Held by every test: macOS allows two running macOS VMs, so the suite runs one test at a time and starts each once
/// the VMs of earlier tests have ended.
struct Slot;

#[skuld::fixture(scope = test, serial = VZ, labels = [VZ])]
fn vz_slot(#[fixture(vz_group)] _group: &Group, #[fixture(alone)] _alone: &Alone) -> Result<Slot, String> {
    wait_for_earlier_vms()?;
    Ok(Slot)
}

/// No other program's macOS VM ran on the host when the suite started its first VM.
struct Alone;

#[skuld::fixture(scope = process, serial = VZ, labels = [VZ])]
fn alone(#[fixture(vz_group)] _group: &Group) -> Result<Alone, String> {
    refuse_other_macos_vms()?;
    Ok(Alone)
}

/// The helper the machines run and the bundle their layer is cloned from.
struct Inputs {
    helper: PathBuf,
    bundle: PathBuf,
}

#[skuld::fixture(scope = process, labels = [VZ])]
fn inputs(#[fixture(vz_group)] _group: &Group) -> Result<Inputs, String> {
    let helper = vz_helper_path_from_env()
        .ok_or_else(|| format!("the group needs {VZ_HELPER_VAR} to name a signed devvm-vz-helper"))?;
    let bundle = std::env::var_os(MACOS_BUNDLE_VAR)
        .map(PathBuf::from)
        .ok_or_else(|| format!("the group needs {MACOS_BUNDLE_VAR} to name a bundle with macOS 27 installed"))?;
    Ok(Inputs { helper, bundle })
}

// The target ==========================================================================================================

/// A backend that hands the serial log of every machine launched through it to `vz_slot`'s wait.
struct Recording {
    inner: Arc<dyn Backend>,
}

/// Opens the serial log of the machine of `spec` for `vz_slot` to wait on: its VM may outlive the test.
fn record_serial_log(spec: &MachineSpec) {
    record_used(&mut vec![open_serial_log(&spec.serial_log)]);
}

impl Backend for Recording {
    fn launch(&self, spec: &MachineSpec) -> crate::Result<Box<dyn Machine>> {
        let machine = self.inner.launch(spec)?;
        record_serial_log(spec);
        Ok(machine)
    }

    fn attach(&self, rec: &MachineRecord) -> crate::Result<Box<dyn Machine>> {
        self.inner.attach(rec)
    }

    fn await_gone(&self, rec: &MachineRecord) -> crate::Result<()> {
        self.inner.await_gone(rec)
    }

    fn await_gone_by(&self, rec: &MachineRecord, deadline: Instant) -> crate::Result<AwaitGoneOutcome> {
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

    fn check_available(&self) -> crate::Result<()> {
        self.inner.check_available()
    }

    fn check_network(&self, network: crate::Network) -> crate::Result<()> {
        self.inner.check_network(network)
    }

    fn checks(&self) -> Vec<Check> {
        self.inner.checks()
    }

    fn can_save_memory(&self) -> bool {
        self.inner.can_save_memory()
    }
}

struct VzTarget {
    backend: Arc<Recording>,
    helper: PathBuf,
    /// The bundle the parent layer is cloned from.
    bundle: PathBuf,
    /// The runtime directory of this target's machines: its own, so a sweep of it sees no other test's files.
    run: ScratchRun,
}

impl VzTarget {
    /// Machines that boot the installed bundle.
    fn new(inputs: &Inputs) -> VzTarget {
        VzTarget::over(inputs, &inputs.bundle, stderr_progress())
    }

    /// Machines that boot the installed bundle with the helper `helper` resolves.
    fn with_helper(inputs: &Inputs, helper: Arc<LazyHelper>) -> VzTarget {
        VzTarget::running(inputs, helper, &inputs.bundle, stderr_progress())
    }

    /// Machines over a layer of three small files under `root`, which boots nothing: for the properties of storage,
    /// whose check reads every file of the layer store.
    fn small(inputs: &Inputs, root: &Path) -> VzTarget {
        let bundle = root.join("small-bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        for name in [DISK, AUX, HARDWARE] {
            std::fs::write(bundle.join(name), name).unwrap();
        }
        VzTarget::over(inputs, &bundle, stderr_progress())
    }

    fn over(inputs: &Inputs, bundle: &Path, progress: Arc<dyn Progress>) -> VzTarget {
        VzTarget::running(inputs, helper_at(&inputs.helper), bundle, progress)
    }

    fn running(inputs: &Inputs, helper: Arc<LazyHelper>, bundle: &Path, progress: Arc<dyn Progress>) -> VzTarget {
        let run = scratch_run();
        VzTarget {
            backend: Arc::new(Recording {
                inner: Arc::new(backend_with(helper, run.path(), progress)),
            }),
            helper: inputs.helper.clone(),
            bundle: bundle.to_path_buf(),
            run,
        }
    }
}

impl ContractTarget for VzTarget {
    fn backend(&self) -> Arc<dyn Backend> {
        self.backend.clone()
    }

    fn parent_layer(&self, store: &LayerStore) -> ChainLease {
        store
            .build(&request(key(1)), None, |staging| {
                for name in [DISK, AUX, HARDWARE] {
                    host::current()
                        .clone_file(&self.bundle.join(name), &staging.dir.path().join(name))
                        .unwrap_or_else(|e| panic!("cannot clone {name} of {}: {e}", self.bundle.display()));
                }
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

    fn launch_elsewhere(&self, spec: &MachineSpec) -> crate::Result<MachineRecord> {
        let args = [
            self.helper.display().to_string(),
            spec.dir.display().to_string(),
            spec.id.to_string(),
            self.run.path().display().to_string(),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = crate::test_support::helper::command("vz-launcher", &args)
            .output()
            .expect("the launcher should run");
        record_serial_log(spec);
        assert!(
            output.status.success(),
            "the launcher failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "the launcher printed no machine record ({e}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        }))
    }

    fn shutdown_elsewhere(&self, _record: &MachineRecord) -> crate::Result<()> {
        unreachable!("the suite runs no property of shutdown: a macOS guest shuts down from inside")
    }

    /// The helper draws the machine's identifier when it first starts the VM.
    fn has_run(&self, spec: &MachineSpec) -> bool {
        spec.dir.join("machine-id.bin").exists()
    }

    fn ended_gracefully(&self, _spec: &MachineSpec) -> bool {
        false
    }

    fn leftover_files(&self) -> Vec<PathBuf> {
        files_in_run(self.run.path())
    }

    /// The layer's: a macOS layer is installed at its instances' size.
    fn disk_size(&self) -> Option<u64> {
        None
    }

    fn concurrent_machines(&self) -> u32 {
        2
    }

    fn shuts_down(&self) -> bool {
        false
    }
}

// The contract ========================================================================================================

#[skuld::test]
fn vz_launch_reports_a_live_process_and_loopback_endpoints(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::launch_reports_a_live_process_and_loopback_endpoints(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_a_frozen_machine_has_not_run_and_kill_leaves_nothing(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_frozen_machine_has_not_run_and_kill_leaves_nothing(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_a_spec_the_contract_refuses_is_refused_and_leaves_nothing(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_spec_the_contract_refuses_is_refused_and_leaves_nothing(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_a_running_machine_leaves_no_leftovers_after_kill(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_running_machine_leaves_no_leftovers_after_kill_or_shutdown(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_a_released_machine_outlives_its_launcher_and_attach_finds_it(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::a_released_machine_outlives_its_launcher_and_attach_finds_it(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_kill_returns_only_after_the_process_has_exited(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::kill_returns_only_after_the_process_has_exited(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_attach_to_a_dead_machine_fails(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::attach_to_a_dead_machine_fails(&VzTarget::new(inputs), home);
}

#[skuld::test]
fn vz_storage_writes_only_into_staging(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::storage_writes_only_into_staging(&VzTarget::small(inputs, home), home);
}

#[skuld::test]
fn vz_concurrent_launches_get_distinct_processes_and_endpoints(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    contract::concurrent_launches_get_distinct_processes_and_endpoints(&VzTarget::new(inputs), home);
}

// VZ only =============================================================================================================

#[skuld::test]
fn a_third_vz_launch_fails_unavailable_with_the_two_vm_message_and_leaves_no_process_or_leftovers(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = VzTarget::new(inputs);
    let world = contract::world(&target, home);
    let specs: Vec<MachineSpec> = (0..3).map(|n| contract::prepared(&target, &world, home, n)).collect();
    let backend = target.backend();
    let mut running: Vec<Box<dyn Machine>> = specs[..2].iter().map(|spec| backend.launch(spec).unwrap()).collect();
    let records: Vec<MachineRecord> = running.iter().map(|machine| machine.record()).collect();
    let _released: Vec<_> = records.iter().map(KillsOnDrop).collect();
    for machine in &mut running {
        machine.resume().unwrap();
    }

    let before = contract::leftovers_before(&target);
    let mut third = backend.launch(&specs[2]).unwrap();
    let record = third.record();
    let _third = KillsOnDrop(&record);
    let error = third.resume().expect_err("a third macOS VM started");
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains(TWO_VM_LIMIT), "{error}");

    // As the engine does with a machine that did not resume.
    third.kill(None).unwrap();
    assert!(
        !contract::is_running(&record),
        "the refused machine's helper still runs"
    );
    contract::assert_no_leftovers(&target, &before, "the refused start");
    for machine in &mut running {
        machine.kill(None).unwrap();
    }
}

/// devvm's own build of the helper, as a release ships it: zipped, pinned by its hash, downloaded and unpacked.
#[skuld::test]
fn a_pinned_helper_is_downloaded_and_unpacked_and_runs_a_vm(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let zip = zip_with(
        &[(format!("bin/{HELPER}"), std::fs::read(&inputs.helper).unwrap())],
        |_| SimpleFileOptions::default().unix_permissions(0o755),
    );
    let entry = HelperEntry {
        version: "0.1.0".to_owned(),
        url: "https://example.test/devvm-vz-helper.zip".to_owned(),
        sha256: sha_of(&zip),
    };
    let dirs = Dirs::under(&home.join("devvm"));
    let progress = stderr_progress();
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), Counting::serving(zip), progress.clone()));
    let helper = Arc::new(LazyHelper::new(
        dirs.clone(),
        Arc::new(ConfigFile::new(&dirs)),
        fetcher,
        progress,
        host::current(),
        Ok(Some(entry)),
    ));
    let unpacked = helper.get().unwrap();
    assert!(unpacked.starts_with(dirs.vz_helper()), "{}", unpacked.display());

    contract::a_running_machine_leaves_no_leftovers_after_kill_or_shutdown(
        &VzTarget::with_helper(inputs, helper),
        &home.join("machines"),
    );
}

#[skuld::test]
fn a_killed_helper_is_found_dead_by_record_and_its_leftovers_removed(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = VzTarget::new(inputs);
    let world = contract::world(&target, home);
    let spec = contract::prepared(&target, &world, home, 0);
    let before = contract::leftovers_before(&target);
    // Launched elsewhere, so that the helper is not this process's child and nothing here reaps it.
    let record = target.launch_elsewhere(&spec).unwrap();
    let _released = KillsOnDrop(&record);
    let helper = VmProcess::attach(&record.process)
        .unwrap()
        .expect("the released helper runs");

    let status = Command::new("kill")
        .args(["-KILL", &record.process.pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill: {status}");
    helper.wait().unwrap();

    let error = target.backend().attach(&record).err().expect("the helper is dead");
    assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
    assert!(
        !contract::new_leftovers(&target, &before).is_empty(),
        "a killed helper leaves its control socket"
    );
    let mut warnings = Vec::new();
    record.remove_leftovers(host::current(), &mut |warning| warnings.push(warning));
    assert!(warnings.is_empty(), "{warnings:?}");
    contract::assert_no_leftovers(&target, &before, "removing a dead machine's leftovers");
}

// The end of a machine ================================================================================================

/// How a test ends a machine.
#[derive(Clone, Copy)]
enum EndPath {
    /// `Machine::kill`.
    Kill,
    /// The helper is killed by a signal, then `Machine::await_end` of a guest that shut down, as the file that a helper
    /// leaves says.
    AwaitEnd,
    /// The helper is killed by a signal, then [`end_machine`], which a holder of the instance's op lock calls, finds no
    /// machine.
    EndMachine,
}

/// A process held stopped (`SIGSTOP`) and let go (`SIGCONT`) when this drops, if not before and if it still runs.
struct Stopped(u32);

impl Stopped {
    fn new(pid: u32) -> Stopped {
        signal("STOP", pid);
        Stopped(pid)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-CONT".to_owned(), self.0.to_string()])
            .stderr(Stdio::null())
            .status();
    }
}

fn signal(name: &str, pid: u32) {
    let status = Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -{name} {pid}: {status}");
}

/// The pids of the framework's VM processes.
fn vm_pids() -> Vec<u32> {
    vm_processes().iter().map(|line| pid_of(line)).collect()
}

/// The end of a machine returns once its VM's process has exited, which a stopped (`SIGSTOP`) VM process does only once
/// let go: a third macOS VM started right after the end starts. The test lets the process go when devvm says it waits
/// for it.
fn the_end_of_a_machine_waits_for_its_vm_process(inputs: &Inputs, home: &Path, end: EndPath) {
    let (progress, said) = ChannelProgress::new();
    let target = VzTarget::over(inputs, &inputs.bundle, progress);
    let world = contract::world(&target, home);
    let specs: Vec<MachineSpec> = (0..3).map(|n| contract::prepared(&target, &world, home, n)).collect();
    let backend = target.backend();

    let (record, vm) = launch_with_vm(&target, &specs[0]);
    let _first = KillsOnDrop(&record);
    let mut second = backend.launch(&specs[1]).unwrap();
    let second_record = second.record();
    let _second = KillsOnDrop(&second_record);
    second.resume().unwrap();

    let _held = Stopped::new(vm);
    let _waits = let_go_when_waited(said, &record.serial_log, vm);
    match end {
        EndPath::Kill => drop(backend.attach(&record).unwrap().kill(None).unwrap()),
        EndPath::AwaitEnd => {
            let mut first = backend.attach(&record).unwrap();
            kill_helper(&record);
            let ending = record.serial_log.with_file_name("vz-ending.json");
            std::fs::write(ending, "{\"event\":\"stopped\"}\n").unwrap();
            first.await_end().unwrap();
        }
        EndPath::EndMachine => {
            kill_helper(&record);
            let mut warnings = Vec::new();
            end_machine(&*backend, &record, host::current(), None, &mut |warning| {
                warnings.push(warning)
            })
            .unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    let mut third = backend.launch(&specs[2]).unwrap();
    let third_record = third.record();
    let _third = KillsOnDrop(&third_record);
    third
        .resume()
        .expect("a macOS VM started right after another's end, with one more running");
    third.kill(None).unwrap();
    second.kill(None).unwrap();
}

#[skuld::test]
fn kill_returns_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, EndPath::Kill);
}

#[skuld::test]
fn await_end_returns_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, EndPath::AwaitEnd);
}

#[skuld::test]
fn end_machine_returns_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, EndPath::EndMachine);
}

/// Contract of both ways a `stop` finds a VM whose helper crashed: a wait for the end fails, and a machine that is gone
/// says nothing.
#[skuld::test]
fn a_helper_killed_by_a_signal_leaves_a_failed_wait_and_a_machine_whose_end_is_not_known(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = VzTarget::new(inputs);
    let world = contract::world(&target, home);
    let spec = contract::prepared(&target, &world, home, 0);
    let (record, _vm) = launch_with_vm(&target, &spec);
    let _released = KillsOnDrop(&record);
    let mut machine = target.backend().attach(&record).unwrap();
    kill_helper(&record);

    let error = machine.await_end().expect_err("the helper said nothing");

    assert!(error.message().contains("ended without saying how"), "{error}");
    machine.kill(None).unwrap();
    let failure = target.backend().take_failure(&record);
    assert!(failure.is_none(), "{failure:?}");
}

// A lookup ============================================================================================================

/// A lookup (what `devvm list`, `ssh` and `exec` run) of a machine whose helper has exited finds no machine at once: it
/// does not wait for the VM's process, which is still ending.
#[skuld::test]
fn a_lookup_during_the_end_of_a_machine_finds_no_machine_without_waiting_for_its_vm_process(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let (progress, said) = ChannelProgress::new();
    let target = VzTarget::over(inputs, &inputs.bundle, progress.clone());
    let world = contract::world(&target, home);
    let spec = contract::prepared(&target, &world, home, 0);
    let (record, vm) = launch_with_vm(&target, &spec);
    let _first = KillsOnDrop(&record);
    let held = Stopped::new(vm);
    let waits = let_go_when_waited(said, &record.serial_log, vm);
    kill_helper(&record);

    let found = target.backend().find(&record).unwrap();
    progress.message(LOOKED);

    assert!(found.is_none(), "a machine whose helper has exited was found");
    assert!(!waits.join().unwrap(), "the lookup waited for the VM's process");
    drop(held);
}

/// A start in the directory of a machine whose helper has exited, while that machine's VM process still ends, waits for
/// that process and starts. A lookup of the ended machine meanwhile finds no machine, does not wait, and does not fail
/// the start.
#[skuld::test]
fn a_lookup_during_a_start_neither_waits_nor_fails_the_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let (progress, said) = ChannelProgress::new();
    let target = VzTarget::over(inputs, &inputs.bundle, progress.clone());
    let world = contract::world(&target, home);
    let spec = contract::prepared(&target, &world, home, 0);
    let backend = target.backend();
    let (ended, vm) = launch_with_vm(&target, &spec);
    let _ended = KillsOnDrop(&ended);
    let held = Stopped::new(vm);
    kill_helper(&ended);

    let starting = std::thread::spawn({
        let backend = backend.clone();
        move || start(&*backend, &spec)
    });
    // The start waits for the stopped VM process, which holds the serial log.
    says_it_waits(&said, &ended.serial_log);
    let waits = let_go_when_waited(said, &ended.serial_log, vm);
    let found = backend.find(&ended).unwrap();
    progress.message(LOOKED);
    drop(held);
    let (mut next, started) = starting.join().unwrap();

    started.expect("the start failed");
    assert!(found.is_none(), "a machine whose helper has exited was found");
    assert!(!waits.join().unwrap(), "the lookup waited for the VM's process");
    next.kill(None).unwrap();
}

/// A start while another process holds the machine's serial log, with no record that names its VM (the user cleared it
/// by hand), says it waits for that VM and starts once the lock is released.
#[skuld::test]
fn a_start_while_another_process_holds_the_serial_log_says_it_waits_and_starts_once_it_is_released(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    let (progress, said) = ChannelProgress::new();
    let target = VzTarget::over(inputs, &inputs.bundle, progress.clone());
    let world = contract::world(&target, home);
    let spec = contract::prepared(&target, &world, home, 0);
    let held = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&spec.serial_log)
        .unwrap();
    held.lock().unwrap();

    let serial_log = spec.serial_log.clone();
    let backend = target.backend();
    let starting = std::thread::spawn(move || {
        let mut machine = backend.launch(&spec).unwrap();
        progress.message(LAUNCHED);
        let started = machine.resume();
        (machine, started)
    });
    says_it_waits(&said, &serial_log);
    drop(held);
    let (mut machine, started) = starting.join().unwrap();

    started.expect("the start failed");
    machine.kill(None).unwrap();
}

// Helpers =============================================================================================================

/// What a test says once its lookup has returned; it ends [`let_go_when_waited`]'s watch.
const LOOKED: &str = "the test's lookup returned";

/// What a test says once its start has launched the machine: a start that never waits says nothing else first.
const LAUNCHED: &str = "the test's start launched the machine";

/// Launches the machine of `spec` and resumes it, as a start does. The machine is returned whether or not it resumed.
fn start(backend: &dyn Backend, spec: &MachineSpec) -> (Box<dyn Machine>, crate::Result<()>) {
    let mut machine = backend.launch(spec).unwrap();
    let started = machine.resume();
    (machine, started)
}

/// Returns once devvm `said` it waits for the VM that writes `serial_log`, and fails the test if the start went on
/// ([`LAUNCHED`]) without saying so.
fn says_it_waits(said: &Receiver<String>, serial_log: &Path) {
    let serial_log = serial_log.display().to_string();
    for text in said {
        assert_ne!(
            text, LAUNCHED,
            "the start went on without waiting for the VM that writes {serial_log}"
        );
        if text.starts_with("waiting for") && text.contains(&serial_log) {
            return;
        }
    }
    panic!("devvm never said it waits for the VM that writes {serial_log}");
}

/// Launches the machine of `spec` elsewhere, so that its helper is not this process's child and a signal ends it.
/// Returns its record and its VM's process.
fn launch_with_vm(target: &VzTarget, spec: &MachineSpec) -> (MachineRecord, u32) {
    let before = vm_pids();
    let record = target.launch_elsewhere(spec).unwrap();
    let new: Vec<u32> = vm_pids().into_iter().filter(|pid| !before.contains(pid)).collect();
    let [vm] = new[..] else {
        panic!("not one new VM process for the machine: {new:?}")
    };
    (record, vm)
}

/// Kills the helper of the running machine `record` names, and waits for its exit.
fn kill_helper(record: &MachineRecord) {
    let helper = VmProcess::attach(&record.process).unwrap().expect("the helper runs");
    signal("KILL", record.process.pid);
    helper.wait().unwrap();
}

/// Watches what devvm `said` on a thread of its own, and lets the stopped VM process `vm` go (`SIGCONT`) when devvm says
/// it waits for the VM that writes `serial_log`. At [`LOOKED`] the thread returns whether devvm said so.
fn let_go_when_waited(said: Receiver<String>, serial_log: &Path, vm: u32) -> JoinHandle<bool> {
    let serial_log = serial_log.display().to_string();
    std::thread::spawn(move || {
        let mut waited = false;
        for text in said {
            if text == LOOKED {
                break;
            }
            if text.starts_with("waiting for") && text.contains(&serial_log) {
                waited = true;
                signal("CONT", vm);
            }
        }
        waited
    })
}
