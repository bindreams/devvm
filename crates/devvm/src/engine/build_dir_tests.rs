use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::backend::table::table_tests::{no_backends, routed};
use crate::backend::{AwaitGoneOutcome, MACOS_PROCESS_END_BOUND};
use crate::engine::build_dir::{BuildDir, is_directory, read_machine, record_machine, sweep};
use crate::engine::engine_tests::{dead_machine, engine_with, is_there, memory};
use crate::engine::{DEFAULT_BOOT_BOUND, Engine, EngineParts, NoHooks};
use crate::guest::fake::FakeGuests;
use crate::host;
use crate::instance::locks::Probe;
use crate::store::layers::SystemClock;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::{RecordingHost, TestHost};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::{Dirs, ErrorKind, GuestKind};

/// An engine over `Dirs::under(home)` that has no backend: nothing a sweep does needs one.
fn engine_at(home: &Path, progress: Arc<MemoryProgress>) -> Arc<Engine> {
    engine_with(
        Dirs::under(home),
        &TestHost,
        no_backends(),
        Arc::new(FakeGuests),
        progress,
    )
}

fn hex() -> String {
    hex::encode(crate::random::bytes::<16>())
}

/// A dead build's leftovers: its directory with a snapshot in it, and its lock file, which nothing holds.
fn dead_build(engine: &Engine, dirs: &Dirs) -> (String, PathBuf) {
    let hex = hex();
    drop(
        engine
            .registry()
            .locks()
            .acquire_build_new_with(&hex, &mut || {}, &mut || {})
            .unwrap(),
    );
    let dir = dirs.builds().join(&hex);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("devvm-copy-x.tar"), b"tar").unwrap();
    (hex, dir)
}

fn lock_is_there(engine: &Engine, hex: &str) -> bool {
    host::symlink_metadata_if_present(&engine.registry().locks().build_path(hex))
        .unwrap()
        .is_some()
}

fn name_of(build: &BuildDir) -> String {
    build.path().file_name().unwrap().to_str().unwrap().to_owned()
}

#[skuld::test]
fn a_build_directory_follows_its_lock_and_goes_with_it(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let dirs = Dirs::under(home);

    let build = BuildDir::create(&engine).unwrap();
    let path = build.path().to_path_buf();
    assert_eq!(path.parent().unwrap(), dirs.builds());
    assert!(path.is_dir());
    let hex = name_of(&build);
    assert!(
        matches!(engine.registry().locks().try_build(&hex).unwrap(), Probe::Held),
        "the lock is held while the build lives"
    );
    std::fs::write(path.join("devvm-copy-x.tar"), b"tar").unwrap();

    drop(build);
    assert!(!is_there(&path), "the directory goes with the guard");
    assert!(!lock_is_there(&engine, &hex), "the lock file goes with the guard");
}

#[skuld::test]
fn a_build_directory_is_removed_when_the_build_unwinds(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let seen = std::sync::Mutex::new(None);

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let build = BuildDir::create(&engine).unwrap();
        *seen.lock().unwrap() = Some(build.path().to_path_buf());
        panic!("the build panics");
    }));

    assert!(unwound.is_err());
    let path = seen.lock().unwrap().clone().unwrap();
    assert!(!is_there(&path));
    assert!(engine.registry().locks().build_locks().unwrap().is_empty());
}

#[skuld::test]
fn a_sweep_between_the_builders_open_and_lock_cannot_delete_its_directory(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());

    let mut opens = 0;
    let build = BuildDir::create_with(
        &engine,
        &mut || {
            opens += 1;
            // The sweeper finds the file the builder has opened free, and unlinks it, once.
            if opens == 1 {
                sweep(&engine, Instant::now());
            }
        },
        &mut || {},
    )
    .unwrap();
    assert_eq!(opens, 2, "the builder started over with a file of its own");

    assert!(build.path().is_dir(), "the directory is made after the lock is held");
    assert!(
        matches!(
            engine.registry().locks().try_build(&name_of(&build)).unwrap(),
            Probe::Held
        ),
        "the lock is held on the file at the name"
    );
    // A sweep with the build running leaves it alone.
    sweep(&engine, Instant::now());
    assert!(build.path().is_dir());
}

#[skuld::test]
fn a_build_directory_whose_lock_is_free_is_deleted_by_the_next_reap_with_its_tar(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));

    engine.reap();

    assert!(!is_there(&dir), "the dead build's directory and its snapshot go");
    assert!(!lock_is_there(&engine, &hex), "and its lock file");
}

#[skuld::test]
fn a_build_directory_whose_lock_is_held_is_kept_by_the_reaper(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let build = BuildDir::create(&engine).unwrap();
    std::fs::write(build.path().join("devvm-copy-x.tar"), b"tar").unwrap();

    engine.reap();

    assert!(build.path().join("devvm-copy-x.tar").is_file());
    assert_eq!(engine.registry().locks().build_locks().unwrap().len(), 1);
}

#[skuld::test]
fn a_lock_file_with_no_directory_is_deleted_once_its_lock_is_free(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let locks = engine.registry().locks();
    let hex = hex();
    let held = locks.acquire_build_new_with(&hex, &mut || {}, &mut || {}).unwrap();

    engine.reap();
    assert!(lock_is_there(&engine, &hex), "a held lock stays");

    drop(held);
    engine.reap();
    assert!(!lock_is_there(&engine, &hex));
}

#[skuld::test]
fn a_directory_with_no_lock_file_is_deleted(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let dirs = Dirs::under(home);
    let dir = dirs.builds().join(hex());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("devvm-copy-x.tar"), b"tar").unwrap();

    engine.reap();

    assert!(!is_there(&dir));
}

#[skuld::test]
fn the_sweep_leaves_other_names_alone_and_creates_nothing(#[fixture(unicode_home)] home: &Path) {
    let progress = memory();
    let engine = engine_at(home, progress.clone());
    let dirs = Dirs::under(home);

    engine.reap();
    assert!(!is_there(&dirs.builds()), "a sweep made the builds directory");
    assert!(!is_there(&dirs.instance_locks()), "a sweep made the lock directory");

    let strays = [
        dirs.builds().join("not-a-build"),
        dirs.builds().join(hex().to_uppercase()),
        dirs.builds().join(&hex()[..30]),
    ];
    for stray in &strays {
        std::fs::create_dir_all(stray).unwrap();
    }
    let file = dirs.builds().join(hex());
    std::fs::write(&file, b"a file, not a build directory").unwrap();

    engine.reap();

    assert!(strays.iter().all(|stray| stray.is_dir()));
    assert!(file.is_file(), "only a directory is a build's");
    assert!(progress.messages().is_empty(), "{:?}", progress.messages());
}

#[skuld::test]
fn a_failed_look_at_a_lock_file_warns_and_deletes_nothing(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let healthy = engine_at(home, memory());
    let (hex, dir) = dead_build(&healthy, &dirs);

    let failing: &'static RecordingHost = Box::leak(Box::new(RecordingHost::new()));
    failing.fail_file_id();
    let progress = memory();
    let engine = Engine::with_parts(EngineParts {
        dirs: dirs.clone(),
        host: failing,
        backends: no_backends(),
        guests: Arc::new(FakeGuests),
        clock: Arc::new(SystemClock),
        progress: progress.clone(),
        hooks: Arc::new(NoHooks),
        boot_bound: DEFAULT_BOOT_BOUND,
    });

    engine.reap();

    assert!(dir.is_dir(), "a failed look is not an answer");
    assert!(lock_is_there(&engine, &hex));
    let messages = progress.warnings();
    assert!(
        messages.iter().any(|message| message.contains(&hex)),
        "the warning names the build: {messages:?}"
    );
    // The next pass, on a host that can look, finishes the job.
    healthy.reap();
    assert!(!is_there(&dir));
    assert!(!lock_is_there(&healthy, &hex));
}

#[skuld::test]
fn a_directory_with_no_lock_file_is_left_while_another_process_is_deleting(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_at(home, memory());
    let dir = Dirs::under(home).builds().join(hex());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("devvm-copy-x.tar"), b"tar").unwrap();

    let held = engine
        .registry()
        .locks()
        .deleting(|| {
            sweep(&engine, Instant::now());
            is_there(&dir)
        })
        .unwrap();
    assert_eq!(
        held,
        Some(true),
        "a sweep deleted a tree while another deleter held dead.lock"
    );

    sweep(&engine, Instant::now());
    assert!(!is_there(&dir), "the next sweep deletes it");
}

#[skuld::test]
fn a_path_that_is_gone_is_not_a_directory_and_not_a_failure(#[fixture(unicode_home)] home: &Path) {
    assert!(!is_directory(&home.join("gone")).unwrap());
    assert!(is_directory(home).unwrap());
    let file = home.join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(!is_directory(&file).unwrap());
}

// The machine a build recorded ----------------------------------------------------------------------------------------

/// An engine over `Dirs::under(home)` whose Windows guests run on `stub`.
fn engine_with_stub(home: &Path, progress: Arc<MemoryProgress>, stub: Arc<StubBackend>) -> Arc<Engine> {
    engine_with(
        Dirs::under(home),
        &TestHost,
        routed(GuestKind::Windows, stub),
        Arc::new(FakeGuests),
        progress,
    )
}

/// The files a dead machine left outside its build's directory, as a QEMU launch leaves its socket and claim.
fn leftovers(home: &Path) -> Vec<PathBuf> {
    let run = home.join("run");
    std::fs::create_dir_all(&run).unwrap();
    let socket = run.join("x.sock");
    std::fs::write(&socket, b"").unwrap();
    vec![socket]
}

#[skuld::test]
fn the_sweep_kills_the_machine_a_dead_build_recorded_then_removes_its_files_and_the_directory(
    #[fixture(unicode_home)] home: &Path,
) {
    let stub = StubBackend::new(Attach::Running);
    let engine = engine_with_stub(home, memory(), stub.clone());
    let (_, dir) = dead_build(&engine, &Dirs::under(home));
    let machine = dead_machine(leftovers(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &machine).unwrap();

    sweep(&engine, Instant::now());

    assert_eq!(stub.calls(), ["attach", "kill"]);
    for file in &machine.leftovers {
        assert!(!is_there(file), "{} goes once the machine is dead", file.display());
    }
    assert!(!is_there(&dir));
}

#[skuld::test]
fn a_dead_build_whose_machine_cannot_be_stopped_is_kept_and_warned_about(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Running);
    stub.fail_stops();
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub.clone());
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));
    let machine = dead_machine(leftovers(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &machine).unwrap();

    sweep(&engine, Instant::now());

    assert_eq!(stub.calls(), ["attach", "kill"]);
    let warnings = progress.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with(&format!("cannot stop the VM of build {hex}: "))
                && w.ends_with("; it is left for the next devvm command")),
        "{warnings:?}"
    );
    assert!(dir.is_dir(), "the build's directory stays while its machine may run");
    for file in &machine.leftovers {
        assert!(is_there(file), "{} stays while the machine may run", file.display());
    }
}

#[skuld::test]
fn the_sweep_leaves_the_machine_of_a_live_build_alone(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Running);
    let engine = engine_with_stub(home, memory(), stub.clone());
    let build = BuildDir::create(&engine).unwrap();
    record_machine(&TestHost, build.path(), GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    sweep(&engine, Instant::now());

    assert!(stub.calls().is_empty(), "{:?}", stub.calls());
    assert!(build.path().is_dir());
}

#[skuld::test]
fn a_build_directory_with_no_lock_file_has_its_recorded_machine_killed_before_it_goes(
    #[fixture(unicode_home)] home: &Path,
) {
    let stub = StubBackend::new(Attach::Running);
    let engine = engine_with_stub(home, memory(), stub.clone());
    let dir = Dirs::under(home).builds().join(hex());
    std::fs::create_dir_all(&dir).unwrap();
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    sweep(&engine, Instant::now());

    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert!(!is_there(&dir));
}

/// Ending a machine may wait, and whoever waits for `dead.lock` relies on its holder to wait for nothing.
#[skuld::test]
fn the_machine_of_a_build_with_no_lock_file_is_ended_before_dead_lock_is_taken(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Running);
    let engine = engine_with_stub(home, memory(), stub.clone());
    let dir = Dirs::under(home).builds().join(hex());
    std::fs::create_dir_all(&dir).unwrap();
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();
    let free = Arc::new(Mutex::new(None));
    let (seen, sweeping) = (free.clone(), Arc::downgrade(&engine));
    stub.on_stop(move || {
        let engine = sweeping.upgrade().unwrap();
        let taken = engine.registry().locks().deleting(|| ()).unwrap();
        *seen.lock().unwrap() = Some(taken.is_some());
    });

    sweep(&engine, Instant::now());

    assert_eq!(*free.lock().unwrap(), Some(true), "dead.lock was held during the kill");
    assert!(!is_there(&dir));
}

#[skuld::test]
fn a_build_records_the_machine_it_runs_last_written(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("build");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(read_machine(&dir).unwrap().is_none(), "nothing is recorded yet");
    let (first, second) = (dead_machine(Vec::new()), dead_machine(Vec::new()));

    record_machine(&TestHost, &dir, GuestKind::Windows, &first).unwrap();
    record_machine(&TestHost, &dir, GuestKind::Windows, &second).unwrap();

    let recorded = read_machine(&dir).unwrap().unwrap();
    assert_eq!(recorded.guest, GuestKind::Windows);
    assert_eq!(recorded.machine, second);
}

#[skuld::test]
fn a_build_whose_machine_may_still_run_keeps_its_directory_and_record_until_a_sweep_ends_it(
    #[fixture(unicode_home)] home: &Path,
) {
    let stub = StubBackend::new(Attach::Running);
    stub.fail_stops();
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub.clone());
    let build = BuildDir::create(&engine).unwrap();
    let (hex, dir) = (name_of(&build), build.path().to_path_buf());
    let machine = dead_machine(leftovers(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &machine).unwrap();

    drop(build);

    assert_eq!(
        read_machine(&dir).unwrap().unwrap().machine,
        machine,
        "the record stays"
    );
    assert!(lock_is_there(&engine, &hex), "and the lock file");
    let warnings = progress.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with(&format!("cannot stop the VM of build {hex}: "))
                && w.ends_with("; it is left for the next devvm command")),
        "{warnings:?}"
    );
    // The next devvm command ends the machine, then removes what the build left.
    stub.answer(Attach::Gone);
    sweep(&engine, Instant::now());
    assert!(!is_there(&dir));
    assert!(!lock_is_there(&engine, &hex));
}

#[skuld::test]
fn a_sweep_leaves_a_build_whose_vm_has_ended_but_not_its_process(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Gone);
    stub.gone_as(AwaitGoneOutcome::ProcessRemains);
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub.clone());
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    let deadline = Instant::now();
    sweep(&engine, deadline);

    assert!(is_there(&dir), "its machine is not over");
    assert_eq!(stub.deadlines(), [(WaitKind::Gone, Some(deadline))]);
    let warnings = progress.warnings();
    assert!(
        warnings.iter().any(
            |w| w.starts_with(&format!("cannot clean up after the VM of build {hex}: "))
                && w.ends_with("; it is left for the next devvm command")
        ),
        "{warnings:?}"
    );
    stub.gone_as(AwaitGoneOutcome::Gone);
    sweep(&engine, Instant::now());
    assert!(!is_there(&dir));
}

/// So a build that fails returns its error even if macOS never ends the process.
#[skuld::test]
fn a_build_that_ends_gives_macos_a_limited_time_to_end_the_process_of_its_vm(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Gone);
    stub.gone_as(AwaitGoneOutcome::ProcessRemains);
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub.clone());
    let build = BuildDir::create(&engine).unwrap();
    let (hex, dir) = (name_of(&build), build.path().to_path_buf());
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    let before = Instant::now();
    drop(build);
    let after = Instant::now();

    let deadlines = stub.deadlines();
    let [(WaitKind::Gone, Some(deadline))] = deadlines[..] else {
        panic!("{deadlines:?}")
    };
    assert!((before + MACOS_PROCESS_END_BOUND..=after + MACOS_PROCESS_END_BOUND).contains(&deadline));
    assert!(is_there(&dir), "its machine is not over");
    assert!(lock_is_there(&engine, &hex), "and the lock file");
    let warnings = progress.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with(&format!("cannot clean up after the VM of build {hex}: "))),
        "{warnings:?}"
    );
}

#[skuld::test]
fn a_build_that_ends_removes_the_files_its_dead_machine_left_with_the_directory(#[fixture(unicode_home)] home: &Path) {
    let stub = StubBackend::new(Attach::Gone);
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub.clone());
    let build = BuildDir::create(&engine).unwrap();
    let (hex, dir) = (name_of(&build), build.path().to_path_buf());
    let machine = dead_machine(leftovers(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &machine).unwrap();

    drop(build);

    assert_eq!(stub.calls(), ["attach", "await_gone"]);
    for file in &machine.leftovers {
        assert!(!is_there(file), "{} goes with the dead machine", file.display());
    }
    assert!(!is_there(&dir));
    assert!(!lock_is_there(&engine, &hex));
    assert!(progress.warnings().is_empty(), "{:?}", progress.warnings());
}

/// A dead build whose machine no devvm command can end: its directory and lock file stay, and the warning names the
/// build and the way out by hand.
fn assert_kept_with_the_step_by_hand(engine: &Engine, progress: &MemoryProgress, hex: &str, dir: &Path) {
    assert!(dir.join("machine.json").is_file(), "the record stays");
    assert!(lock_is_there(engine, hex), "and the lock file");
    let step = format!("; stop the VM by hand if it still runs, then delete {}", dir.display());
    let warnings = progress.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains(&format!(" the VM of build {hex}: ")) && w.ends_with(&step)),
        "{warnings:?}"
    );
}

#[skuld::test]
fn a_dead_build_whose_machine_record_cannot_be_read_is_kept_with_the_step_by_hand(
    #[fixture(unicode_home)] home: &Path,
) {
    let progress = memory();
    let engine = engine_at(home, progress.clone());
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));
    std::fs::write(dir.join("machine.json"), "{ torn").unwrap();

    sweep(&engine, Instant::now());

    assert_kept_with_the_step_by_hand(&engine, &progress, &hex, &dir);
}

#[skuld::test]
fn a_dead_build_whose_machine_no_backend_runs_is_kept_with_the_step_by_hand(#[fixture(unicode_home)] home: &Path) {
    let progress = memory();
    let engine = engine_at(home, progress.clone());
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    sweep(&engine, Instant::now());

    assert_kept_with_the_step_by_hand(&engine, &progress, &hex, &dir);
}

#[skuld::test]
fn a_dead_build_whose_process_record_cannot_be_checked_is_kept_with_the_step_by_hand(
    #[fixture(unicode_home)] home: &Path,
) {
    let stub = StubBackend::new(Attach::Fails(ErrorKind::ProcessRecord));
    let progress = memory();
    let engine = engine_with_stub(home, progress.clone(), stub);
    let (hex, dir) = dead_build(&engine, &Dirs::under(home));
    record_machine(&TestHost, &dir, GuestKind::Windows, &dead_machine(Vec::new())).unwrap();

    sweep(&engine, Instant::now());

    assert_kept_with_the_step_by_hand(&engine, &progress, &hex, &dir);
}

/// Whoever holds `dead.lock` may be deleting the file, which is no reason to send a person to stop a VM.
#[skuld::test]
fn an_unreadable_machine_record_with_no_lock_file_is_warned_about_only_while_nothing_is_deleting(
    #[fixture(unicode_home)] home: &Path,
) {
    let progress = memory();
    let engine = engine_at(home, progress.clone());
    let dir = Dirs::under(home).builds().join(hex());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("machine.json"), "{ torn").unwrap();

    let deleting = engine.registry().locks().deleting(|| sweep(&engine, Instant::now()));
    assert!(deleting.unwrap().is_some());
    assert_eq!(progress.warnings(), [""; 0], "left to the next sweep");
    assert!(is_there(&dir));

    sweep(&engine, Instant::now());

    let step = format!("; stop the VM by hand if it still runs, then delete {}", dir.display());
    let warnings = progress.warnings();
    assert!(
        matches!(&warnings[..], [warning] if warning.starts_with("cannot check the VM of build ") && warning.ends_with(&step)),
        "{warnings:?}"
    );
    assert!(is_there(&dir));
}
