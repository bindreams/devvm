//! The VZ backend against the backend contract, and what only it does, on an Apple-silicon Mac on macOS 27 or later.
//! Every test joins the `vz_group` test group (see `test_groups/shared.rs`) and holds `vz_slot`. The machines run the
//! helper `DEVVM_VZ_HELPER` names (signed as a release is) and boot clones of the installed bundle `DEVVM_MACOS_BUNDLE`
//! names.
//!
//! macOS shuts a macOS guest down only from inside, so the properties of `Machine::shutdown` do not run here.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::ErrorKind;
use crate::backend::contract::{self, ContractTarget, KillsOnDrop};
use crate::backend::vz::backend::VzBackend;
use crate::backend::vz::control::TWO_VM_LIMIT;
use crate::backend::vz::storage::{AUX, DISK, HARDWARE};
use crate::backend::{Backend, Check, Detail, Machine, MachineRecord, MachineSpec, Storage};
use crate::contain::{Lifetime, VmProcess};
use crate::host;
use crate::instance::record::InstanceId;
use crate::store::layers::layers_tests::{key, request};
use crate::store::layers::{Built, ChainLease, LayerStore};
use crate::test_groups::macos_vms::{pid_of, record_used, refuse_other_macos_vms, vm_processes, wait_for_earlier_vms};
use crate::test_groups::{Group, MACOS_BUNDLE_VAR, vz_group};
use crate::test_harness::VZ;
use crate::progress::Progress;
use crate::test_support::fixtures::{ChannelProgress, stderr_progress, unicode_home};
use crate::test_support::qemu::{ScratchRun, scratch_run};
use crate::test_support::qemu_dir::{VZ_HELPER_VAR, vz_helper_path_from_env};
use crate::test_support::vz::{backend_over, spec_in};
use crate::vm_suite::backend::files_in_run;

skuld::default_labels!(VZ);

// Fixtures ============================================================================================================

/// Held by every test: macOS allows two running macOS VMs, so the suite runs one test at a time and starts each once
/// the VMs of earlier tests have let go of their disks.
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

/// A [`VzBackend`] that hands the disks of every machine launched through it to `vz_slot`'s wait.
struct Recording {
    inner: VzBackend,
}

/// Opens the disks of the machine of `spec` for `vz_slot` to wait on: its VM may hold them after the test.
fn record_disks(spec: &MachineSpec) {
    let mut disks = [spec.disk.clone(), spec.dir.join(AUX)]
        .into_iter()
        .map(|path| {
            let file = File::open(&path).unwrap_or_else(|e| panic!("cannot open {}: {e}", path.display()));
            (path, file)
        })
        .collect();
    record_used(&mut disks);
}

impl Backend for Recording {
    fn launch(&self, spec: &MachineSpec) -> crate::Result<Box<dyn Machine>> {
        let machine = self.inner.launch(spec)?;
        record_disks(spec);
        Ok(machine)
    }

    fn attach(&self, rec: &MachineRecord) -> crate::Result<Box<dyn Machine>> {
        self.inner.attach(rec)
    }

    fn storage(&self) -> &dyn Storage {
        self.inner.storage()
    }

    fn sweep(&self, warn: &mut dyn FnMut(String)) {
        self.inner.sweep(warn);
    }

    fn checks(&self, detail: Detail) -> Vec<Check> {
        self.inner.checks(detail)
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
    /// The size of every instance disk.
    disk_size: Option<u64>,
    /// The runtime directory of this target's machines: its own, so a sweep of it sees no other test's files.
    run: ScratchRun,
}

impl VzTarget {
    /// Machines that boot the installed bundle.
    fn new(inputs: &Inputs) -> VzTarget {
        VzTarget::over(inputs, &inputs.bundle, None, stderr_progress())
    }

    /// Machines over a layer of three small files under `root`, which boots nothing: for the properties of storage,
    /// whose check reads every file of the layer store.
    fn small(inputs: &Inputs, root: &Path) -> VzTarget {
        let bundle = root.join("small-bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        for name in [DISK, AUX, HARDWARE] {
            std::fs::write(bundle.join(name), name).unwrap();
        }
        VzTarget::over(inputs, &bundle, Some(1 << 20), stderr_progress())
    }

    fn over(inputs: &Inputs, bundle: &Path, disk_size: Option<u64>, progress: Arc<dyn Progress>) -> VzTarget {
        let run = scratch_run();
        VzTarget {
            backend: Arc::new(Recording {
                inner: backend_over(&inputs.helper, run.path(), progress),
            }),
            helper: inputs.helper.clone(),
            bundle: bundle.to_path_buf(),
            disk_size,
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
        record_disks(spec);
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

    fn disk_size(&self) -> Option<u64> {
        self.disk_size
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
    third.kill().unwrap();
    assert!(
        !contract::is_running(&record),
        "the refused machine's helper still runs"
    );
    contract::assert_no_leftovers(&target, &before, "the refused start");
    for machine in &mut running {
        machine.kill().unwrap();
    }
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
enum End {
    /// `Machine::kill`.
    Kill,
    /// The helper is killed by a signal, then `Machine::await_end`.
    AwaitEnd,
    /// The helper is killed by a signal, then `Backend::attach` finds no machine.
    Attach,
}

/// A process held stopped (`SIGSTOP`) and let go (`SIGCONT`) when this drops, if not before.
struct Stopped(u32);

impl Stopped {
    fn new(pid: u32) -> Stopped {
        signal("STOP", pid);
        Stopped(pid)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        signal("CONT", self.0);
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
fn the_end_of_a_machine_waits_for_its_vm_process(inputs: &Inputs, home: &Path, end: End) {
    let (progress, said) = ChannelProgress::new();
    let target = VzTarget::over(inputs, &inputs.bundle, None, progress);
    let world = contract::world(&target, home);
    let specs: Vec<MachineSpec> = (0..3).map(|n| contract::prepared(&target, &world, home, n)).collect();
    let backend = target.backend();

    let before = vm_pids();
    // Launched elsewhere, so that the helper is not this process's child and a signal ends it for every `End`.
    let record = target.launch_elsewhere(&specs[0]).unwrap();
    let _first = KillsOnDrop(&record);
    let new: Vec<u32> = vm_pids().into_iter().filter(|pid| !before.contains(pid)).collect();
    let [vm] = new[..] else {
        panic!("not one new VM process for the first machine: {new:?}")
    };
    let mut second = backend.launch(&specs[1]).unwrap();
    let second_record = second.record();
    let _second = KillsOnDrop(&second_record);
    second.resume().unwrap();

    let _held = Stopped::new(vm);
    let serial_log = record.serial_log.display().to_string();
    std::thread::spawn(move || {
        for text in said {
            if text.starts_with("waiting for") && text.contains(&serial_log) {
                signal("CONT", vm);
                return;
            }
        }
    });
    let kill_helper = || {
        let helper = VmProcess::attach(&record.process)
            .unwrap()
            .expect("the first helper runs");
        signal("KILL", record.process.pid);
        helper.wait().unwrap();
    };
    match end {
        End::Kill => backend.attach(&record).unwrap().kill().unwrap(),
        End::AwaitEnd => {
            let mut first = backend.attach(&record).unwrap();
            kill_helper();
            first.await_end().unwrap();
        }
        End::Attach => {
            kill_helper();
            let error = backend.attach(&record).err().expect("the helper is dead");
            assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
        }
    }

    let mut third = backend.launch(&specs[2]).unwrap();
    let third_record = third.record();
    let _third = KillsOnDrop(&third_record);
    third
        .resume()
        .expect("a macOS VM started right after another's end, with one more running");
    third.kill().unwrap();
    second.kill().unwrap();
}

#[skuld::test]
fn kill_returns_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, End::Kill);
}

#[skuld::test]
fn await_end_returns_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, End::AwaitEnd);
}

#[skuld::test]
fn attach_finds_no_machine_once_the_vm_process_has_exited_so_another_vm_can_start(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(unicode_home)] home: &Path,
) {
    the_end_of_a_machine_waits_for_its_vm_process(inputs, home, End::Attach);
}
