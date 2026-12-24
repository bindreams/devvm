use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::Duration;

use super::image_tests::LockProbe;
use super::ops::ops_tests::{FAILED_BOOT_TASK, assert_quotes_the_failed_boot_task};
use crate::backend::MachineRecord;
use crate::backend::fake::{FakeBackend, GuestScript, ask_to_crash, ask_to_exit};
use crate::backend::table::table_tests::as_qemu;
use crate::contain::VmProcess;
use crate::engine::engine_tests::{
    EngineFixture, engine_fixture, engine_fixture_from, engine_with_bound, image_of, leaking_fixture,
};
use crate::engine::{DEFAULT_BOOT_BOUND, Engine, EngineParts, LaunchHooks, LaunchStep, NoHooks};
use crate::guest::fake::ServedGuests;
use crate::instance::name::InstanceName;
use crate::instance::record::{MarkerRead, Owner, read_marker};
use crate::instance::registry::registry_tests::lock_files_in;
use crate::progress::Total;
use crate::serial_log::serial_log_tests::append;
use crate::store::layers::layers_tests::names;
use crate::test_support::fake_vm::{connect_when_up, started_port};
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::helper;
use crate::test_support::host::TestHost;
use crate::test_support::sshd::TestSshd;
use crate::{Command, Error, ErrorKind, Guest, Instance, InstanceState, ListFilter, StartOptions};

pub(super) fn memory_fixture(home: &Path) -> (EngineFixture, Arc<MemoryProgress>) {
    let progress = Arc::new(MemoryProgress::default());
    (engine_fixture(home, progress.clone()), progress)
}

pub(super) fn running(machine: &MachineRecord) -> bool {
    VmProcess::attach(&machine.process).unwrap().is_some()
}

pub(super) fn wait_until_dead(machine: &MachineRecord) {
    if let Some(vm) = VmProcess::attach(&machine.process).unwrap() {
        vm.wait().unwrap();
    }
}

pub(super) fn nothing_is_left(fx: &EngineFixture) {
    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(lock_files_in(&fx.env.dirs).is_empty());
}

#[skuld::test]
fn image_start_makes_an_owned_instance_with_a_running_vm(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();

    let infos = fx.engine.list(ListFilter::All).unwrap();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, vm.name());
    assert_eq!(infos[0].state, InstanceState::Running);
    assert!(!infos[0].ownerless);
    let dir = vm.instance().dir();
    assert!(matches!(dir.marker().unwrap(), MarkerRead::Valid(m) if m.owner == Owner::Process));
    let machine = dir
        .record()
        .unwrap()
        .machine
        .expect("the record names the machine")
        .machine;
    assert!(running(&machine));
    assert_eq!(fx.fake.launches(), 1);
}

#[skuld::test]
fn image_start_keeps_the_session_that_found_the_guest_ready(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();

    let session = vm
        .session
        .lock()
        .unwrap()
        .clone()
        .expect("a started Vm holds its session");

    assert_eq!(
        session.exec_collect("echo up").unwrap().stdout,
        b"up
"
    );
}

#[skuld::test]
fn a_vm_runs_commands_copies_files_and_reboots_over_its_session(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
    let machine = vm.instance().dir().record().unwrap().machine.unwrap().machine;

    assert_eq!(
        vm.run(&Command::new(["echo", "hi"])).unwrap().stdout,
        b"hi
"
    );
    let up = home.join("up.txt");
    std::fs::write(&up, "going up").unwrap();
    vm.copy_in(&up, "/up.txt").unwrap();
    let down = home.join("down.txt");
    vm.copy_out("/up.txt", &down).unwrap();
    assert_eq!(std::fs::read(&down).unwrap(), b"going up");

    vm.reboot().unwrap();

    assert_eq!(fx.fake.resets(), 1);
    assert_eq!(fx.fake.launches(), 1, "a reboot launches nothing");
    assert_eq!(vm.instance().dir().record().unwrap().machine.unwrap().machine, machine);
    assert_eq!(
        vm.run(&Command::new(["echo", "again"])).unwrap().stdout,
        b"again
",
        "the VM keeps the session of the new boot"
    );
}

#[skuld::test]
fn vm_drop_kills_the_machine_and_removes_the_instance(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
    let machine = vm.instance().dir().record().unwrap().machine.unwrap().machine;

    drop(vm);

    assert!(!running(&machine), "drop returns after the VM has exited");
    nothing_is_left(&fx);
}

#[skuld::test]
fn vm_drop_deletes_the_leftovers_of_the_machine(#[fixture(unicode_home)] home: &Path) {
    let fx = leaking_fixture(home, Arc::new(MemoryProgress::default()));
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
    let leftovers = vm.instance().dir().record().unwrap().machine.unwrap().machine.leftovers;
    assert!(!leftovers.is_empty() && leftovers.iter().all(|path| path.exists()));

    drop(vm);

    for leftover in leftovers {
        assert!(!leftover.exists(), "drop left {}", leftover.display());
    }
    nothing_is_left(&fx);
}

#[skuld::test]
fn vm_drop_during_a_panic_unwinds_and_destroys(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let image = image_of(&fx.engine);

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _vm = image.start(&StartOptions::default()).unwrap();
        panic!("the test body fails while the Vm lives");
    }));

    assert!(unwound.is_err());
    for machine in fx.fake.launched() {
        assert!(!running(&machine));
    }
    nothing_is_left(&fx);
}

#[skuld::test]
fn vm_drop_never_fails_when_the_instance_is_busy_and_the_next_reap_finishes_it(#[fixture(unicode_home)] home: &Path) {
    let (fx, progress) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
    let name = vm.name().to_owned();
    let machine = vm.instance().dir().record().unwrap().machine.unwrap().machine;
    let other = Instance::open_in(&fx.engine, &name).unwrap();
    let busy = other.dir().op_exclusive().unwrap();

    drop(vm);

    assert!(!running(&machine), "the VM is dead even though the instance is busy");
    assert!(
        progress.warnings().iter().any(|m| m.contains(&name)),
        "the warning names the instance: {:?}",
        progress.warnings()
    );
    assert!(
        fx.env.dirs.instances().join(&name).exists(),
        "the busy instance is left"
    );
    drop(busy);
    drop(other);
    fx.engine.reap();
    nothing_is_left(&fx);
}

/// Starts helper `fake-cli-run`, which owns a `DiesWithOwner` VM, and returns it with the machine's record.
pub(super) fn cli_run(home: &Path) -> (Child, String, MachineRecord) {
    let mut cli = helper::command("fake-cli-run", &[&home.display().to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(cli.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let (name, machine) = line
        .strip_prefix("running ")
        .and_then(|rest| rest.split_once(' '))
        .unwrap_or_else(|| panic!("unexpected output {line:?}"));
    let machine = serde_json::from_str(machine).unwrap();
    (cli, name.to_owned(), machine)
}

/// Runs `fake-cli-up` parked at `step`, kills it there, and returns the machine it had launched.
pub(super) fn up_killed_at(home: &Path, step: &str) -> MachineRecord {
    let mut cli = helper::command("fake-cli-up", &[&home.display().to_string(), step])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(cli.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let machine: MachineRecord = serde_json::from_str(line.strip_prefix("parked ").expect(&line)).unwrap();
    assert!(running(&machine));
    cli.kill().unwrap();
    cli.wait().unwrap();
    machine
}

#[skuld::test]
fn an_ownerless_instance_survives_the_cli_and_only_remove_deletes_it(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    // The helper reads the VM's report before it exits, so survival does not rest on timing.
    let output = helper::command("fake-cli-up", &[&home.display().to_string()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let line = String::from_utf8(output.stdout).unwrap();
    let (name, machine) = line
        .strip_prefix("up ")
        .and_then(|rest| rest.trim_end().split_once(' '))
        .unwrap_or_else(|| panic!("unexpected output {line:?}"));
    let machine: MachineRecord = serde_json::from_str(machine).unwrap();

    fx.engine.reap();
    assert!(
        fx.env.dirs.instances().join(name).exists(),
        "reap leaves an ownerless instance"
    );
    let vm = VmProcess::attach(&machine.process)
        .unwrap()
        .expect("the VM outlived its CLI");
    assert!(!connect_when_up(&vm, started_port(machine.serial_log.parent().unwrap())).contains("kill-on-close=true"));
    let infos = fx.engine.list(ListFilter::All).unwrap();
    assert!(infos[0].ownerless);
    assert_eq!(infos[0].state, InstanceState::Running);

    Instance::open_in(&fx.engine, name).unwrap().remove().unwrap();

    assert!(!running(&machine));
    nothing_is_left(&fx);
    assert_eq!(
        fx.engine
            .registry()
            .open(&InstanceName::parse(name).unwrap())
            .err()
            .unwrap()
            .kind(),
        ErrorKind::NotFound
    );
}

#[skuld::test]
fn a_vm_that_dies_with_its_owner_cannot_be_handed_over(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
    let machine = vm.instance().dir().record().unwrap().machine.unwrap().machine;

    let error = vm.hand_over(&mut || {}).err().expect("release is refused");

    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    assert!(error.message().contains("DiesWithOwner"), "{}", error.message());
    fx.engine.reap();
    wait_until_dead(&machine);
    assert!(!running(&machine), "the VM was never released");
    nothing_is_left(&fx);
}

// `up` and the wait for the guest =====================================================================================

#[skuld::test]
fn up_hands_over_only_after_readiness(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    let path = fx.env.dirs.instances().join("foo");
    let at_ready = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = at_ready.clone();
    let dir = path.clone();
    fx.guests.on_ready(move || {
        let owner = match read_marker(&dir).unwrap() {
            MarkerRead::Valid(marker) => marker.owner,
            _ => panic!("owner.json should be valid"),
        };
        seen.lock().unwrap().push(owner);
    });

    let instance = image_of(&fx.engine).up("foo", &StartOptions::default()).unwrap();

    assert_eq!(
        *at_ready.lock().unwrap(),
        [Owner::Process],
        "the guest is asked while the process still owns the VM"
    );
    assert!(matches!(instance.dir().marker().unwrap(), MarkerRead::Valid(m) if m.owner == Owner::None));
    let machine = instance
        .dir()
        .record()
        .unwrap()
        .machine
        .expect("the record names the machine")
        .machine;
    assert!(running(&machine));
    instance.remove().unwrap();
    nothing_is_left(&fx);
}

#[skuld::test]
fn a_vm_that_never_gets_ready_is_killed_and_its_instance_destroyed(#[fixture(unicode_home)] home: &Path) {
    let (fx, _) = memory_fixture(home);
    fx.guests.ready_when("exit 3");

    for error in [
        image_of(&fx.engine).start(&StartOptions::default()).err().unwrap(),
        image_of(&fx.engine).up("foo", &StartOptions::default()).err().unwrap(),
    ] {
        assert!(error.message().contains("exit 3"), "{error}");
    }

    for machine in fx.fake.launched() {
        wait_until_dead(&machine);
        assert!(!running(&machine), "a guest that never became ready must not run");
    }
    assert_eq!(fx.fake.launches(), 2);
    nothing_is_left(&fx);
}

#[skuld::test]
fn a_failed_start_of_a_transient_vm_names_a_serial_log_that_exists_after_the_instance_is_gone(
    #[fixture(unicode_home)] home: &Path,
) {
    // The guest writes its console, then its VM process dies before it is ready.
    let script: GuestScript = Arc::new(|_, spec, power| {
        std::fs::write(&spec.serial_log, "booting\nkernel panic\n").unwrap();
        power.crash();
    });
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(NoHooks),
        FakeBackend::new(&TestHost).with_guest(script),
        |fake| fake,
    );
    fx.guests.ready_when("hold");

    let error = image_of(&fx.engine).start(&StartOptions::default()).err().unwrap();

    nothing_is_left(&fx);
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(copy.parent(), Some(fx.env.dirs.logs().as_path()), "{error}");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "booting\nkernel panic\n");
    assert!(error.message().ends_with("booting\nkernel panic"), "{error}");
}

#[skuld::test]
fn a_failed_start_keeps_its_serial_log_before_another_command_gets_the_instance(#[fixture(unicode_home)] home: &Path) {
    let script: GuestScript = Arc::new(|_, spec, power| {
        std::fs::write(&spec.serial_log, "booting\n").unwrap();
        power.crash();
    });
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(NoHooks),
        FakeBackend::new(&TestHost).with_guest(script),
        |fake| fake,
    );
    let probe = LockProbe::new(fx.engine.clone());
    let engine = Engine::with_parts(EngineParts {
        dirs: fx.env.dirs.clone(),
        host: &TestHost,
        backends: as_qemu(fx.fake.clone()),
        guests: fx.guests.clone(),
        clock: probe.clone(),
        progress: Arc::new(MemoryProgress::default()),
        hooks: Arc::new(NoHooks),
        boot_bound: DEFAULT_BOOT_BOUND,
    });

    let error = image_of(&engine).up("foo", &StartOptions::default()).err().unwrap();

    probe.assert_copied_under_the_lock("up");
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "booting\n");
    nothing_is_left(&fx);
}

/// A VM that is gone before its guest is asked is judged by its exit status too: a request that found nobody says nothing
/// of the guest.
#[skuld::test]
fn the_shutdown_of_a_vm_that_is_gone_already_goes_by_its_exit_status(#[fixture(unicode_home)] home: &Path) {
    for by_command in [false, true] {
        for crashes in [false, true] {
            let row = format!("by-command-{by_command}-crashes-{crashes}");
            let home = &home.join(&row);
            std::fs::create_dir_all(home).unwrap();
            let (fx, _) = memory_fixture(home);
            if by_command {
                fx.guests.shuts_down_by("exit 0");
            }
            let vm = image_of(&fx.engine).start(&StartOptions::default()).unwrap();
            let port = started_port(vm.instance().dir().path());
            let ask = if crashes { ask_to_crash } else { ask_to_exit };
            ask(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
            wait_until_dead(&fx.fake.launched()[0]);

            let ended = vm.shutdown(&fx.engine.progress().task("the step", Total::Unknown));

            if crashes {
                let error = ended.expect_err(&row);
                assert!(error.message().contains("the VM failed as it ended"), "{row}: {error}");
            } else {
                ended.unwrap_or_else(|error| panic!("{row}: {error}"));
            }
        }
    }
}

/// A first `start` (the machine of `devvm run`) and a first `up` in `fx`, both of which fail: nothing of the instances is
/// left, and each error names its own copy of what the guest wrote to its console.
fn assert_first_starts_leave_their_serial_logs(fx: &EngineFixture, engine: &Arc<Engine>) {
    for error in [
        image_of(engine).start(&StartOptions::default()).err().unwrap(),
        image_of(engine).up("foo", &StartOptions::default()).err().unwrap(),
    ] {
        let copy = error
            .serial_log()
            .unwrap_or_else(|| panic!("the error names no serial log: {error}"));
        assert_eq!(copy.parent(), Some(fx.env.dirs.logs().as_path()), "{error}");
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "booting\n");
        assert!(
            error.message().ends_with("the end of the serial log:\nbooting"),
            "{error}"
        );
    }
    assert_eq!(fx.fake.launches(), 2);
    assert_eq!(std::fs::read_dir(fx.env.dirs.logs()).unwrap().count(), 2);
    nothing_is_left(fx);
}

/// The fixture of a guest that writes `booting` to its console and runs on.
fn booting_fixture(home: &Path) -> EngineFixture {
    let script: GuestScript = Arc::new(|_, spec, _| std::fs::write(&spec.serial_log, "booting\n").unwrap());
    engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(NoHooks),
        FakeBackend::new(&TestHost).with_guest(script),
        |fake| fake,
    )
}

/// The fixture of a guest whose boot task fails, and an engine over it with a short boot bound: `sshd`, which only the
/// task starts, never comes to answer.
fn failed_boot_task_fixture(home: &Path) -> (EngineFixture, Arc<Engine>) {
    let script: GuestScript = Arc::new(|_, spec, _| append(&spec.serial_log, FAILED_BOOT_TASK.as_bytes()));
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(NoHooks),
        FakeBackend::new(&TestHost).with_guest(script),
        |fake| fake,
    );
    fx.guests.ready_when("hold");
    let engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(fx.fake.clone()),
        fx.guests.clone(),
        Arc::new(MemoryProgress::default()),
        Duration::from_millis(300),
        Arc::new(NoHooks),
    );
    (fx, engine)
}

#[skuld::test]
fn a_first_start_whose_guest_never_shows_its_host_key_until_the_boot_bound_leaves_its_serial_log(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = booting_fixture(home);
    // A guest that never applied its seed: the server that answers trusts none of the instance's keys.
    let engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(fx.fake.clone()),
        Arc::new(ServedGuests::new(Arc::new(TestSshd::awaiting_keys()))),
        Arc::new(MemoryProgress::default()),
        Duration::from_millis(300),
        Arc::new(NoHooks),
    );

    assert_first_starts_leave_their_serial_logs(&fx, &engine);
}

/// How a VM ended is known to the backend alone: the wait for the guest sees only that it is gone.
#[skuld::test]
fn a_start_whose_vm_fails_while_its_guest_boots_says_how_it_failed(#[fixture(unicode_home)] home: &Path) {
    const FAILURE: &str = "the VM ended with an error: the VZ helper failed: x";
    let crashes: GuestScript = Arc::new(|_, spec, power| {
        std::fs::write(&spec.serial_log, "booting\n").unwrap();
        power.crash();
    });
    let fake = || FakeBackend::new(&TestHost).with_failed_vm(Error::new(ErrorKind::Io, FAILURE));
    // A resume that fails has said already what the backend knows.
    for (name, fake, told) in [
        ("boot", fake().with_guest(crashes), 1),
        ("resume", fake().with_failing_resume(), 0),
    ] {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let progress = Arc::new(MemoryProgress::default());
        let fx = engine_fixture_from(home, progress, Arc::new(NoHooks), fake, |fake| fake);
        let instance = image_of(&fx.engine).create("foo", &StartOptions::default()).unwrap();

        let error = instance.start().unwrap_err();

        assert_eq!(error.message().matches(FAILURE).count(), told, "{name}: {error}");
        assert!(!error.message().starts_with(FAILURE), "{name}: {error}");
        assert!(instance.dir().record().unwrap().machine.is_none(), "{name}");
    }
}

/// Writes to a machine's console before its resume, as a VM does that runs although its resume is reported to fail.
struct Booting;

impl LaunchHooks for Booting {
    fn reached(&self, step: LaunchStep, machine: &MachineRecord) {
        if step == LaunchStep::Recorded {
            std::fs::write(&machine.serial_log, "booting\n").unwrap();
        }
    }
}

#[skuld::test]
fn a_first_start_whose_machine_cannot_be_resumed_leaves_its_serial_log(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(Booting),
        FakeBackend::new(&TestHost).with_failing_resume(),
        |fake| fake,
    );

    assert_first_starts_leave_their_serial_logs(&fx, &fx.engine);
}

#[skuld::test]
fn a_first_start_whose_guest_reports_a_failed_boot_leaves_its_serial_log(#[fixture(unicode_home)] home: &Path) {
    let fx = booting_fixture(home);
    fx.guests.ready_when("exit 3");

    assert_first_starts_leave_their_serial_logs(&fx, &fx.engine);
}

#[skuld::test]
fn a_first_up_whose_boot_task_failed_quotes_its_error_once_at_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let (fx, engine) = failed_boot_task_fixture(home);

    let error = image_of(&engine).up("foo", &StartOptions::default()).err().unwrap();

    assert_quotes_the_failed_boot_task(&error);
    assert_eq!(
        error.serial_log().unwrap().parent(),
        Some(fx.env.dirs.logs().as_path()),
        "{error}"
    );
}

#[skuld::test]
fn a_start_whose_boot_task_failed_quotes_its_error_once_at_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let (_fx, engine) = failed_boot_task_fixture(home);
    let instance = image_of(&engine).create("foo", &StartOptions::default()).unwrap();

    let error = instance.start().unwrap_err();

    assert_quotes_the_failed_boot_task(&error);
    assert_eq!(
        error.serial_log(),
        Some(instance.dir().serial_log().as_path()),
        "{error}"
    );
}
