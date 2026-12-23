//! The backend contract: properties every `Backend` must have, as functions a backend's own tests call with a
//! [`ContractTarget`]. The fake backend runs them here; the QEMU and VZ backends run the same ones.
//!
//! The machine properties start a frozen process, which Windows and macOS can do, so a backend's tests run them there
//! only.
#![cfg_attr(
    not(any(windows, target_os = "macos")),
    allow(
        dead_code,
        reason = "the machine properties run only where a process can be spawned frozen"
    )
)]

use std::collections::{BTreeMap, HashSet};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use crate::backend::{
    AwaitEndOutcome, Backend, Machine, MachineRecord, MachineSpec, Patch, RequestBounds, Storage, Video,
};
use crate::contain::VmProcess;
use crate::host::Accel;
use crate::store::layers::layers_tests::{Env, env, key, request};
use crate::store::layers::{Built, ChainLease, LayerStore};
use crate::{Arch, ErrorKind};

/// Presses the power button of `machine` and waits for its end, however long that takes.
pub(crate) fn shut_down(machine: &mut dyn Machine) -> crate::Result<()> {
    machine.request_shutdown(RequestBounds::NONE)?;
    assert_eq!(machine.await_end(None)?, AwaitEndOutcome::Ended);
    Ok(())
}

pub(crate) trait ContractTarget {
    fn backend(&self) -> Arc<dyn Backend>;

    /// A published layer for instance disks to sit on.
    fn parent_layer(&self, store: &LayerStore) -> ChainLease;

    /// The `n`th machine under `root`; its lifetime is `OutlivesOwner`. Its disk does not exist yet.
    fn spec(&self, root: &Path, n: u32) -> MachineSpec;

    /// Another OS process launches the spec, resumes and releases it, prints the `MachineRecord`, and exits.
    fn launch_elsewhere(&self, spec: &MachineSpec) -> crate::Result<MachineRecord>;

    /// Another OS process attaches to the machine `record` names and shuts it down, after the machine has booted far
    /// enough to act on it (`await_booted`; the waiting may be done anywhere). Returns once that process has exited,
    /// with an error if it failed.
    fn shutdown_elsewhere(&self, record: &MachineRecord) -> crate::Result<()>;

    /// Whether the machine launched from `spec` has ever run. Observes it without an endpoint: a frozen machine's
    /// endpoints may not exist yet.
    fn has_run(&self, spec: &MachineSpec) -> bool;

    /// Whether the machine launched from `spec` was ended by being asked to (`Machine::request_shutdown`) and not by being
    /// killed. Observed from outside the backend: a killed machine never asked. Call only once the machine has ended;
    /// may block until the end is reported.
    fn ended_gracefully(&self, spec: &MachineSpec) -> bool;

    /// The files that the machines of this target leave outside their instance directories, as they are now: those in
    /// the one directory where this target's machines make them, less the directory's own shared files. A machine's
    /// record names the files it made from the launch on, before the resume, and a machine that was killed or shut down
    /// leaves none of them.
    fn leftover_files(&self) -> Vec<PathBuf>;

    /// The size of the instance disk of every machine, as `Storage::create_instance_disk` takes it. The default is the
    /// smallest a firmware-only machine needs; a target whose layer holds a guest returns `None`.
    fn disk_size(&self) -> Option<u64> {
        Some(1 << 20)
    }

    /// How many machines of this target may run at once; the concurrent launches start this many.
    fn concurrent_machines(&self) -> u32 {
        4
    }

    /// Whether `Machine::request_shutdown` ends this target's machines. A target whose guest is shut down only from inside (a
    /// macOS guest) answers `false`, and runs no property that shuts a machine down.
    fn shuts_down(&self) -> bool {
        true
    }

    /// Waits until a resumed machine has booted far enough to act on a graceful shutdown. A machine that needs no
    /// guest keeps this default.
    fn await_booted(&self, _machine: &dyn Machine) -> crate::Result<()> {
        Ok(())
    }
}

/// A layer store under the test's root, and the parent layer instance disks sit on.
pub(crate) struct World {
    env: Env,
    parent: ChainLease,
}

pub(crate) fn world(target: &dyn ContractTarget, root: &Path) -> World {
    let env = env(root);
    let parent = target.parent_layer(&env.store);
    World { env, parent }
}

/// The `n`th spec, with its instance disk made by the backend's own storage.
pub(crate) fn prepared(target: &dyn ContractTarget, world: &World, root: &Path, n: u32) -> MachineSpec {
    let spec = target.spec(root, n);
    std::fs::create_dir_all(spec.disk.parent().unwrap()).unwrap();
    target
        .backend()
        .storage()
        .create_instance_disk(world.parent.tip().dir(), &spec.disk, target.disk_size())
        .unwrap();
    spec
}

fn first_endpoint(machine: &dyn Machine) -> SocketAddr {
    machine.ssh_endpoints().first().expect("a machine has an endpoint").1
}

/// The leftover files that exist now, to tell a machine's own from the ones that were there before it.
pub(crate) fn leftovers_before(target: &dyn ContractTarget) -> HashSet<PathBuf> {
    target.leftover_files().into_iter().collect()
}

/// The leftover files that have appeared since `before`.
pub(crate) fn new_leftovers(target: &dyn ContractTarget, before: &HashSet<PathBuf>) -> Vec<PathBuf> {
    target
        .leftover_files()
        .into_iter()
        .filter(|file| !before.contains(file))
        .collect()
}

/// The record names every leftover the machine has made so far; the engine persists this record before the resume.
fn assert_names_the_leftovers(target: &dyn ContractTarget, before: &HashSet<PathBuf>, record: &MachineRecord) {
    for leftover in new_leftovers(target, before) {
        assert!(
            record.leftovers.contains(&leftover),
            "the record taken before the resume does not name {}",
            leftover.display()
        );
    }
}

pub(crate) fn assert_no_leftovers(target: &dyn ContractTarget, before: &HashSet<PathBuf>, after: &str) {
    let left = new_leftovers(target, before);
    assert!(left.is_empty(), "{after} left {left:?}");
}

/// When the test ends, including on a failed assertion, ends the machine's process by its recorded identity if it still
/// runs, and removes the machine's leftovers outside its directory (a machine's own drop kills it but leaves them).
/// Failures are reported on stderr.
pub(crate) struct KillsOnDrop<'a>(pub(crate) &'a MachineRecord);

impl Drop for KillsOnDrop<'_> {
    fn drop(&mut self) {
        match VmProcess::attach(&self.0.process) {
            Ok(Some(mut vm)) => {
                if let Err(e) = vm.kill() {
                    eprintln!("cannot end the machine {:?}: {e}", self.0.process);
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("cannot tell whether the machine {:?} runs: {e}", self.0.process),
        }
        self.0.remove_leftovers(crate::host::current(), &mut |warning| {
            eprintln!(
                "cannot remove a leftover of the machine {:?}: {warning}",
                self.0.process
            );
        });
    }
}

pub(crate) fn is_running(record: &MachineRecord) -> bool {
    VmProcess::attach(&record.process).unwrap().is_some()
}

/// Waits until `addr` accepts a connection. Ends with a failure if the process dies instead.
fn accepts_eventually(record: &MachineRecord, addr: SocketAddr) {
    while TcpStream::connect(addr).is_err() {
        assert!(
            is_running(record),
            "the machine exited before {addr} accepted a connection"
        );
        std::thread::yield_now();
    }
}

// Machines ============================================================================================================

pub(crate) fn launch_reports_a_live_process_and_loopback_endpoints(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let mut machine = target.backend().launch(&spec).unwrap();
    let launched = machine.record();
    let _released = KillsOnDrop(&launched);
    assert!(is_running(&launched), "a launched machine has a live process");

    // The endpoints exist once the machine runs: on some backends the ports are chosen then.
    machine.resume().unwrap();
    let record = machine.record();
    assert!(!machine.ssh_endpoints().is_empty());
    for (_, addr) in machine.ssh_endpoints() {
        assert!(addr.ip().is_loopback(), "{addr} is not a loopback address");
    }
    let recorded: Vec<_> = record.ssh.iter().map(|e| (e.endpoint, e.addr)).collect();
    assert_eq!(recorded, machine.ssh_endpoints(), "the record names the endpoints");
    assert_eq!(record.serial_log, spec.serial_log, "the record names the serial log");
    machine.kill().unwrap();
}

pub(crate) fn a_frozen_machine_has_not_run_and_kill_leaves_nothing(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let before = leftovers_before(target);
    let mut machine = target.backend().launch(&spec).unwrap();
    let record = machine.record();
    let _released = KillsOnDrop(&record);
    assert_names_the_leftovers(target, &before, &record);

    assert!(!target.has_run(&spec), "a frozen machine has not run");
    machine.kill().unwrap();
    assert!(!is_running(&record), "kill leaves no process");
    assert!(!target.has_run(&spec), "a killed frozen machine never ran");
    assert_no_leftovers(target, &before, "kill");
}

/// A spec the contract refuses ([`check_machine_spec`](crate::backend::check_machine_spec)) is refused by `launch` as
/// `NotSupported`, before any machine exists: no process starts and no file is left. It needs no process, so it runs
/// wherever the backend's tests do.
pub(crate) fn a_spec_the_contract_refuses_is_refused_and_leaves_nothing(target: &dyn ContractTarget, root: &Path) {
    let mut spec = target.spec(root, 0);
    spec.arch = Arch::Arm64;
    spec.accel = Accel::Tcg;
    spec.profile.video = Video::Vga;
    let before = leftovers_before(target);

    let Err(error) = target.backend().launch(&spec) else {
        panic!("an arm64 machine with a VGA adapter was launched");
    };

    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
    assert!(error.message().contains("VGA"), "{error}");
    assert_no_leftovers(target, &before, "the refused launch");
}

/// How a running machine is ended.
#[derive(Clone, Copy, Debug)]
pub(crate) enum End {
    Kill,
    Shutdown,
}

/// A machine that ran and is then killed or shut down leaves nothing outside its directory. The record taken before
/// the resume already names the files it creates.
pub(crate) fn a_running_machine_leaves_no_leftovers_after_kill_or_shutdown(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let ends: &[End] = if target.shuts_down() {
        &[End::Kill, End::Shutdown]
    } else {
        &[End::Kill]
    };
    for (n, &end) in ends.iter().enumerate() {
        let spec = prepared(target, &world, root, n as u32);
        let before = leftovers_before(target);
        let mut machine = target.backend().launch(&spec).unwrap();
        let before_the_run = machine.record();
        let _released = KillsOnDrop(&before_the_run);
        assert_names_the_leftovers(target, &before, &before_the_run);

        machine.resume().unwrap();
        accepts_eventually(&before_the_run, first_endpoint(&*machine));
        target.await_booted(&*machine).unwrap();
        // The files must exist while the machine runs, or "none left afterwards" proves nothing.
        let leftovers = new_leftovers(target, &before);
        assert!(
            !leftovers.is_empty(),
            "a target names the files its running machine creates"
        );
        assert_names_the_leftovers(target, &before, &before_the_run);
        for leftover in &before_the_run.leftovers {
            assert!(leftover.exists(), "a running machine has {}", leftover.display());
        }
        match end {
            End::Kill => machine.kill().unwrap(),
            End::Shutdown => shut_down(&mut *machine).unwrap(),
        }
        assert!(
            !is_running(&before_the_run),
            "{end:?} returned while the process was still running"
        );
        assert_no_leftovers(target, &before, &format!("{end:?}"));
        assert_eq!(
            target.ended_gracefully(&spec),
            matches!(end, End::Shutdown),
            "{end:?} and a graceful end are not the same thing"
        );
    }
}

pub(crate) fn a_released_machine_outlives_its_launcher_and_attach_finds_it(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let before = leftovers_before(target);
    let record = target.launch_elsewhere(&spec).unwrap();
    let _released = KillsOnDrop(&record);
    assert_names_the_leftovers(target, &before, &record);

    // The launcher process has exited by now.
    assert!(is_running(&record), "a released machine survives its launcher");
    let mut machine = target.backend().attach(&record).unwrap();
    assert_eq!(machine.record(), record);
    assert_eq!(
        machine.serial_log(),
        spec.serial_log,
        "an attached machine knows its serial log"
    );
    accepts_eventually(&record, first_endpoint(&*machine));
    target.await_booted(&*machine).unwrap();
    assert_eq!(
        machine.resume().unwrap_err().kind(),
        ErrorKind::Internal,
        "an attached machine already runs"
    );
    machine.release().expect("releasing an attached machine is Ok");

    machine.kill().unwrap();
    assert!(!is_running(&record));
    assert_eq!(
        target.backend().attach(&record).err().unwrap().kind(),
        ErrorKind::NotFound
    );
}

pub(crate) fn kill_returns_only_after_the_process_has_exited(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let mut machine = target.backend().launch(&spec).unwrap();
    let record = machine.record();
    let _released = KillsOnDrop(&record);
    machine.resume().unwrap();
    accepts_eventually(&record, first_endpoint(&*machine));

    machine.kill().unwrap();
    assert!(
        !is_running(&record),
        "kill returned while the process was still running"
    );
    assert!(!target.ended_gracefully(&spec), "a killed machine was not asked to end");
}

pub(crate) fn attach_to_a_dead_machine_fails(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let mut machine = target.backend().launch(&spec).unwrap();
    let record = machine.record();
    let _released = KillsOnDrop(&record);
    machine.kill().unwrap();

    let error = target.backend().attach(&record).err().expect("the machine is dead");
    assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
}

pub(crate) fn shutdown_stops_the_process(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let mut machine = target.backend().launch(&spec).unwrap();
    let record = machine.record();
    let _released = KillsOnDrop(&record);
    machine.resume().unwrap();
    accepts_eventually(&record, first_endpoint(&*machine));
    target.await_booted(&*machine).unwrap();

    shut_down(&mut *machine).unwrap();
    assert!(
        !is_running(&record),
        "shutdown returned while the process was still running"
    );
    assert!(
        target.ended_gracefully(&spec),
        "shutdown ended the machine without asking it to"
    );
}

pub(crate) fn shutdown_from_another_process_stops_the_machine(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let before = leftovers_before(target);
    let record = target.launch_elsewhere(&spec).unwrap();
    let _released = KillsOnDrop(&record);
    assert_names_the_leftovers(target, &before, &record);
    assert!(is_running(&record), "a released machine survives its launcher");

    // The other process asks the machine to shut down and returns once it has exited, or fails. Nothing here waits
    // for the process: a machine still running when the call returns fails the function.
    target.shutdown_elsewhere(&record).unwrap();
    assert!(
        !is_running(&record),
        "shutdown returned while the process was still running"
    );
    assert_no_leftovers(target, &before, "a shutdown from another process");
    assert!(
        target.ended_gracefully(&spec),
        "a shutdown from another process ended the machine without asking it to"
    );
}

pub(crate) fn concurrent_launches_get_distinct_processes_and_endpoints(target: &dyn ContractTarget, root: &Path) {
    let count = target.concurrent_machines();
    let world = world(target, root);
    let specs: Vec<MachineSpec> = (0..count).map(|n| prepared(target, &world, root, n)).collect();
    let backend = target.backend();
    let barrier = Barrier::new(specs.len());

    let launched: Vec<crate::Result<Box<dyn Machine>>> = std::thread::scope(|scope| {
        let launched: Vec<_> = specs
            .iter()
            .map(|spec| {
                let (backend, barrier) = (&backend, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    backend.launch(spec)
                })
            })
            .collect();
        launched.into_iter().map(|launched| launched.join().unwrap()).collect()
    });

    // Every machine that launched is guarded before any failed launch is reported.
    let records: Vec<MachineRecord> = launched.iter().flatten().map(|machine| machine.record()).collect();
    let _released: Vec<_> = records.iter().map(KillsOnDrop).collect();
    let mut machines: Vec<Box<dyn Machine>> = launched.into_iter().map(|machine| machine.unwrap()).collect();
    let processes: HashSet<_> = records.iter().map(|r| (r.process.pid, r.process.token)).collect();
    // The endpoints exist once the machines run.
    for machine in &mut machines {
        machine.resume().unwrap();
    }
    let endpoints: HashSet<_> = machines.iter().map(|m| first_endpoint(&**m)).collect();
    for machine in &mut machines {
        machine.kill().unwrap();
    }
    assert_eq!(processes.len(), count as usize, "every machine has its own process");
    assert_eq!(endpoints.len(), count as usize, "every machine has its own endpoint");
}

// Storage =============================================================================================================

/// Every file under `dir` with its bytes, except the layer store's lock files: they hold no data and the build in
/// progress has them locked.
fn files_under(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        // A file the check cannot see is a file it cannot vouch for: unreadable is a failure, not a skip.
        let entries = std::fs::read_dir(&next).unwrap_or_else(|e| panic!("cannot list {}: {e}", next.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("cannot list {}: {e}", next.display()));
            let path = entry.path();
            let kind = entry
                .file_type()
                .unwrap_or_else(|e| panic!("cannot tell what {} is: {e}", path.display()));
            if path.file_name().is_some_and(|name| name == ".locks") {
                continue;
            } else if kind.is_dir() {
                pending.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
                found.insert(path, bytes);
            }
        }
    }
    found
}

pub(crate) fn storage_writes_only_into_staging(target: &dyn ContractTarget, root: &Path) {
    let world = world(target, root);
    let spec = prepared(target, &world, root, 0);
    let disk_before = std::fs::read(&spec.disk).unwrap();
    let layers = world.env.dirs.layers();
    let backend = target.backend();

    let committed = world
        .env
        .store
        .build(&request(key(2)), Some(&world.parent), |staging| {
            let before = files_under(&layers);
            backend.storage().commit_layer(&spec.disk, staging.dir)?;
            let after = files_under(&layers);

            for (path, bytes) in &before {
                assert_eq!(after.get(path), Some(bytes), "{} was modified", path.display());
            }
            let new: Vec<_> = after.keys().filter(|path| !before.contains_key(*path)).collect();
            assert!(!new.is_empty(), "committing a layer wrote nothing");
            for path in new {
                assert!(
                    path.starts_with(staging.dir.path()),
                    "{} is outside the staging directory",
                    path.display()
                );
            }
            Ok(Built::default())
        })
        .unwrap();

    assert_eq!(
        std::fs::read(&spec.disk).unwrap(),
        disk_before,
        "the instance disk is only read"
    );
    assert_eq!(committed.layers().len(), world.parent.layers().len() + 1);
}

/// A request `Storage::overlay_with_patches` refuses, whichever backend: it fails as `kind`, the message holds every
/// `mentions`, and nothing is made at `into`.
fn overlay_is_refused(
    storage: &dyn Storage,
    backing: &Path,
    patches: &[Patch],
    into: &Path,
    kind: ErrorKind,
    mentions: &[&str],
) {
    let error = storage
        .overlay_with_patches(backing, patches, into)
        .expect_err("the contract refuses this request");
    assert_eq!(error.kind(), kind, "{error}");
    for text in mentions {
        assert!(error.message().contains(text), "{text:?} not in: {error}");
    }
    assert!(!into.exists(), "{error}: an overlay was made");
}

/// What the contract of `Storage::overlay_with_patches` and `Storage::create_blank_disk` refuses is refused by every
/// backend, with nothing made: a backing file that is not there, a relative one, a patch that is empty, off a 512-byte
/// boundary or past the end of the backing file, an overlay already there, and a blank disk of a size that cannot be made.
pub(crate) fn storage_refuses_what_its_contract_refuses(storage: &dyn Storage, root: &Path) {
    let backing = root.join("backing.iso");
    std::fs::write(&backing, vec![0u8; 4096]).unwrap();
    let into = root.join("overlay.qcow2");
    let patch = |offset: u64, len: usize| Patch {
        offset,
        bytes: vec![1; len],
    };
    let refused = |patches: &[Patch], kind, mentions: &[&str]| {
        overlay_is_refused(storage, &backing, patches, &into, kind, mentions)
    };

    overlay_is_refused(
        storage,
        &root.join("no-such.iso"),
        &[patch(0, 512)],
        &into,
        ErrorKind::NotFound,
        &["no-such.iso"],
    );
    overlay_is_refused(
        storage,
        Path::new("backing.iso"),
        &[patch(0, 512)],
        &into,
        ErrorKind::Internal,
        &["backing.iso", "absolute"],
    );
    refused(
        &[patch(0, 512), patch(100, 512)],
        ErrorKind::Internal,
        &["patch 1", "offset 100", "512"],
    );
    refused(&[patch(0, 700)], ErrorKind::Internal, &["patch 0", "700 bytes", "512"]);
    refused(&[patch(512, 0)], ErrorKind::Internal, &["patch 0", "empty"]);
    refused(
        &[patch(3584, 1024)],
        ErrorKind::Internal,
        &["patch 0", "past the end", "4096"],
    );
    refused(
        &[patch(u64::MAX - 511, 512)],
        ErrorKind::Internal,
        &["patch 0", "past the end"],
    );
    refused(&[patch(4096, 512)], ErrorKind::Internal, &["patch 0", "past the end"]);

    std::fs::write(&into, b"earlier").unwrap();
    let error = storage
        .overlay_with_patches(&backing, &[patch(0, 512)], &into)
        .expect_err("the overlay is already there");
    assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    assert!(error.message().contains("overlay.qcow2"), "{error}");
    assert_eq!(std::fs::read(&into).unwrap(), b"earlier", "{error}");
    std::fs::remove_file(&into).unwrap();

    let env = env(root);
    env.store
        .build(&request(key(7)), None, |staging| {
            for size in [u64::MAX, u64::MAX - 510, (1 << 51) + 1] {
                let error = storage
                    .create_blank_disk(size, crate::Arch::host(), staging.dir)
                    .expect_err("no backend makes this disk");
                assert_eq!(error.kind(), ErrorKind::Recipe, "{size}: {error}");
                assert!(error.message().contains(&size.to_string()), "{size}: {error}");
                assert!(!error.message().contains("resources.disk"), "{size}: {error}");
                assert!(
                    std::fs::read_dir(staging.dir.path()).unwrap().next().is_none(),
                    "{size}: a disk was made"
                );
            }
            Ok(Built::default())
        })
        .unwrap();
}

/// What the contract of `Storage::overlay_with_patches` and `Storage::create_blank_disk` allows at its edge is made by
/// every backend: a patch that ends exactly at the end of the backing file, and a blank disk of the largest size and of
/// a size that is no multiple of 512.
pub(crate) fn storage_accepts_what_its_contract_allows(storage: &dyn Storage, root: &Path) {
    let backing = root.join("backing.iso");
    std::fs::write(&backing, vec![0u8; 4096]).unwrap();
    let into = root.join("overlay.qcow2");
    let last = Patch {
        offset: 3584,
        bytes: vec![1; 512],
    };
    storage
        .overlay_with_patches(&backing, &[last], &into)
        .expect("a patch that ends at the end of the backing file");
    assert!(into.exists(), "no overlay was made");

    let env = env(root);
    for (n, size) in [1u64 << 51, (1 << 20) + 1].into_iter().enumerate() {
        env.store
            .build(&request(key(n as u8)), None, |staging| {
                storage
                    .create_blank_disk(size, crate::Arch::host(), staging.dir)
                    .unwrap_or_else(|e| panic!("{size}: {e}"));
                assert!(
                    std::fs::read_dir(staging.dir.path()).unwrap().next().is_some(),
                    "{size}: no disk was made"
                );
                Ok(Built::default())
            })
            .unwrap();
    }
}
