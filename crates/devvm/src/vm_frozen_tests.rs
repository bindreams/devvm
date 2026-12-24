use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::access::keys::InstanceKeys;
use crate::access::{Keepalive, RequestError, SshSession, VmExit};
use crate::backend::contract::KillsOnDrop;
use crate::backend::fake::{FakeBackend, ask_to_exit};
use crate::backend::table::table_tests::as_qemu;
use crate::backend::{
    AwaitEndOutcome, AwaitGoneOutcome, Backend, Check, KillOutcome, Machine, MachineRecord, MachineSpec, RequestBounds,
    Storage,
};
use crate::contain::VmProcess;
use crate::contain::contain_tests::Sleeper;
use crate::engine::engine_tests::{
    EngineFixture, engine_fixture, engine_fixture_for, engine_fixture_from, engine_fixture_with, engine_over,
    engine_with_bound, guest_instance_in, image_of, instance_in, leaking_backend, leaking_fixture,
};
use crate::engine::keys::read_target;
use crate::engine::{LaunchHooks, LaunchStep};
use crate::host::symlink_metadata_if_present;
use crate::instance::dir::InstanceDir;
use crate::instance::record::record_tests::{launched, unfinished};
use crate::instance::record::{InstanceRecord, RecordRead};
use crate::instance::registry::registry_tests::lock_files_in;
use crate::progress::{Event, NullProgress, Progress};
use crate::store::layers::layers_tests::{build_expiring, days, key, names, t0};
use crate::test_support::claimed::claimed;
use crate::test_support::fake_vm::{answer, connect_when_up, started_port};
use crate::test_support::fixtures::{ChannelProgress, MemoryProgress, TO_THE_END, unicode_home};
use crate::test_support::helper;
use crate::test_support::host::TestHost;
use crate::vm::vm_tests::{queued, step_name};
use crate::{
    Command, ErrorKind, Guest, GuestKind, Instance, InstanceState, ListFilter, StartOptions, StopOptions, StopWait,
};

pub(super) fn memory_fixture(home: &Path) -> EngineFixture {
    engine_fixture(home, Arc::new(MemoryProgress::default()))
}

pub(super) fn recorded(instance: &Instance) -> Option<MachineRecord> {
    instance
        .dir()
        .record()
        .unwrap()
        .machine
        .map(|recorded| recorded.machine)
}

pub(super) fn running(machine: &MachineRecord) -> bool {
    VmProcess::attach(&machine.process).unwrap().is_some()
}

/// Waits until the process of `machine` has exited (it may not have, yet, when the thing that kills it returns).
pub(super) fn wait_until_dead(machine: &MachineRecord) {
    if let Some(vm) = VmProcess::attach(&machine.process).unwrap() {
        vm.wait().unwrap();
    }
}

/// The port the fake VM reported in its state directory belongs to the process `machine` records: it already listens,
/// and its process answers. (`machine.ssh` is the SSH server of the fixture, not the VM.)
pub(super) fn assert_answers_as(machine: &MachineRecord) {
    let report = answer(started_port(machine.serial_log.parent().unwrap()));
    assert!(
        report.starts_with(&format!("up pid={} ", machine.process.pid)),
        "the endpoint of process {} is answered by another VM: {report}",
        machine.process.pid
    );
}

#[skuld::test]
fn start_launches_once_and_records_the_machine(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    assert_eq!(fx.fake.launches(), 1);
    let machine = recorded(&instance).expect("the record names the machine");
    assert_eq!(machine, fx.fake.launched()[0]);
    assert!(running(&machine));
    let infos = fx.engine.list(ListFilter::All).unwrap();
    assert_eq!(infos[0].state, InstanceState::Running);
    instance.remove().unwrap();
}

#[skuld::test]
fn start_launches_through_the_backend_of_the_instances_guest_kind(#[fixture(unicode_home)] home: &Path) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let home = &home.join(kind.as_str());
        std::fs::create_dir_all(home).unwrap();
        let fx = engine_fixture_for(home, kind);
        guest_instance_in(&fx, kind, "foo", home);
        let instance = Instance::open_in(&fx.engine, "foo").unwrap();

        instance.start().unwrap();

        assert_eq!(fx.fake.launches(), 1, "{}", kind.as_str());
        instance.remove().unwrap();
    }
}

#[skuld::test]
fn a_second_start_does_not_launch_again(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();
    instance.start().expect("starting a running instance is a no-op");

    assert_eq!(fx.fake.launches(), 1);
    instance.remove().unwrap();
}

#[skuld::test]
fn concurrent_starts_launch_exactly_once(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let dir = instance_in(&fx, "foo", home);
    let a = Instance::open_in(&fx.engine, "foo").unwrap();
    let b = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = dir.op_exclusive().unwrap();

    std::thread::scope(|scope| {
        let first = scope.spawn(|| a.start());
        let second = scope.spawn(|| b.start());
        queued(&messages, 2);
        drop(holder);
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });

    assert_eq!(fx.fake.launches(), 1);
    a.remove().unwrap();
}

#[skuld::test]
fn start_and_remove_queued_together_end_with_no_instance_and_no_process(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let dir = instance_in(&fx, "foo", home);
    let starter = Instance::open_in(&fx.engine, "foo").unwrap();
    let remover = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = dir.op_exclusive().unwrap();

    let (started, removed) = std::thread::scope(|scope| {
        let a = scope.spawn(move || starter.start());
        let b = scope.spawn(move || remover.remove());
        queued(&messages, 2);
        drop(holder);
        (a.join().unwrap(), b.join().unwrap())
    });

    // Either start ran first and remove then killed its machine, or remove ran first and start found nothing.
    removed.expect("the remove always succeeds");
    if let Err(e) = started {
        assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
    }
    assert!(
        names(&fx.env.dirs.instances()).is_empty(),
        "no instance and no .dead-* tree"
    );
    assert!(lock_files_in(&fx.env.dirs).is_empty());
    for machine in fx.fake.launched() {
        wait_until_dead(&machine);
        assert!(!running(&machine));
    }
}

#[skuld::test]
fn stop_then_start_gives_a_new_process(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();
    let first = recorded(&instance).unwrap();

    instance.stop(&TO_THE_END).unwrap();
    assert!(!running(&first), "stop returns after the process has exited");
    assert!(recorded(&instance).is_none(), "a stopped instance names no machine");
    instance.stop(&TO_THE_END).expect("stopping a stopped instance is Ok");

    instance.start().unwrap();
    let second = recorded(&instance).unwrap();
    assert_ne!(first.process, second.process);
    assert_eq!(fx.fake.launches(), 2);
    assert_answers_as(&second);
    instance.remove().unwrap();
}

#[skuld::test]
fn stop_then_start_keeps_the_host_key_and_the_ssh_config_valid(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();
    let keys = key_bytes(dir.path());

    instance.stop(&TO_THE_END).unwrap();
    instance.start().unwrap();

    assert_eq!(key_bytes(dir.path()), keys, "the guest keeps its keys across a restart");
    let conf = std::fs::read_to_string(fx.env.dirs.ssh().join("foo.conf")).unwrap();
    assert!(conf.contains(&format!("Port {}", fx.server.addr().port())), "{conf}");
    let known_hosts = std::fs::read_to_string(dir.path().join("known_hosts")).unwrap();
    let host_public = std::fs::read_to_string(dir.path().join("keys").join("host.pub")).unwrap();
    let key = host_public.split_whitespace().nth(1).unwrap();
    assert!(
        known_hosts.contains(key),
        "known_hosts names the host key: {known_hosts}"
    );
    assert_eq!(
        instance.run(&Command::new(["echo", "restarted"])).unwrap().stdout,
        b"restarted
"
    );
    instance.remove().unwrap();
}

#[skuld::test]
fn concurrent_up_and_rm_leave_every_live_instance_resolvable_in_ssh_config(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let image = image_of(&fx.engine);
    let old = ["old0", "old1", "old2"].map(|name| image.up(name, &StartOptions::default()).unwrap());
    let reaping = std::sync::atomic::AtomicBool::new(true);

    let new = std::thread::scope(|scope| {
        // The fixture's server trusts one instance's keys at a time, so the instances are brought up one after another.
        let up = scope.spawn(|| ["new0", "new1", "new2"].map(|name| image.up(name, &StartOptions::default()).unwrap()));
        let rm = scope.spawn(move || old.map(|instance| instance.remove().unwrap()));
        let reap = scope.spawn(|| {
            while reaping.load(Ordering::SeqCst) {
                fx.engine.reap();
            }
        });
        let new = up.join().unwrap();
        rm.join().unwrap();
        // Both have finished: the reaps that ran beside them are over.
        reaping.store(false, Ordering::SeqCst);
        reap.join().unwrap();
        new
    });

    let confs = |name: &str| fx.env.dirs.ssh().join(format!("{name}.conf"));
    for instance in &new {
        assert!(
            symlink_metadata_if_present(&confs(instance.name())).unwrap().is_some(),
            "{} is live and must stay resolvable",
            instance.name()
        );
    }
    for name in ["old0", "old1", "old2"] {
        assert!(
            symlink_metadata_if_present(&confs(name)).unwrap().is_none(),
            "{name} was removed"
        );
    }
    for instance in new {
        instance.remove().unwrap();
    }
}

#[skuld::test]
fn remove_after_start_kills_the_machine_and_deletes_everything(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();
    let machine = recorded(&instance).unwrap();
    let port = started_port(machine.serial_log.parent().unwrap());
    let vm = VmProcess::attach(&machine.process).unwrap().unwrap();
    assert!(connect_when_up(&vm, port).starts_with("up "));

    instance.remove().unwrap();

    assert!(!running(&machine));
    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(lock_files_in(&fx.env.dirs).is_empty());
}

#[skuld::test]
fn ops_work_on_a_machine_started_by_another_process(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let output = helper::command("fake-cli-start", &[&home.display().to_string(), "foo"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let line = String::from_utf8(output.stdout).unwrap();
    let machine: MachineRecord = serde_json::from_str(line.strip_prefix("started ").unwrap()).unwrap();
    assert!(running(&machine), "the VM outlives the process that started it");

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    assert_eq!(
        fx.engine.list(ListFilter::All).unwrap()[0].state,
        InstanceState::Running
    );
    instance.stop(&TO_THE_END).unwrap();
    assert!(!running(&machine));
    assert_eq!(
        fx.engine.list(ListFilter::All).unwrap()[0].state,
        InstanceState::Stopped
    );
}

/// Runs `fake-cli-start` parked at `step`, kills it there, and returns the machine it had launched by then.
pub(super) fn killed_at(fx: &EngineFixture, home: &Path, step: LaunchStep) -> (Child, MachineRecord) {
    let mut cli = helper::command("fake-cli-start", &[&home.display().to_string(), "foo", step_name(step)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(cli.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let machine: MachineRecord = serde_json::from_str(line.strip_prefix("parked ").expect(&line)).unwrap();
    assert!(running(&machine), "the VM exists while the CLI is parked");

    cli.kill().unwrap();
    cli.wait().unwrap();
    assert_eq!(fx.fake.launches(), 0, "this process launched nothing");
    (cli, machine)
}

/// What a `devvm start` killed at `step` with `machine` launched left in the record of `dir`, then the next devvm
/// command: it ends the machine, the instance is stopped, and a start launches again.
pub(super) fn a_later_command_ends_a_launch_killed_at(
    fx: &EngineFixture,
    dir: &InstanceDir,
    machine: &MachineRecord,
    step: LaunchStep,
) {
    let record = dir.record().unwrap().machine;
    match step {
        LaunchStep::Spawned => assert!(record.is_none(), "nothing was recorded yet"),
        LaunchStep::Recorded => assert_eq!(record, Some(unfinished(machine.clone()))),
        // The running machine, endpoints included, is recorded only once it is handed over: a CLI killed before that
        // left the record from before the resume, still marked unfinished.
        LaunchStep::Resumed | LaunchStep::Answered => assert_eq!(
            record,
            Some(unfinished(MachineRecord {
                ssh: Vec::new(),
                ..machine.clone()
            }))
        ),
    }

    fx.engine.reap();

    assert!(!running(machine), "no VM of the killed start runs");
    assert!(
        dir.record().unwrap().machine.is_none(),
        "{:?}",
        dir.record().unwrap().machine
    );
    assert_eq!(
        fx.engine.list(ListFilter::All).unwrap()[0].state,
        InstanceState::Stopped
    );
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().expect("a later start launches again");
    assert_eq!(fx.fake.launches(), 1);
    let restarted = recorded(&instance).unwrap();
    assert!(running(&restarted));
    assert_answers_as(&restarted);
    instance.remove().unwrap();
}

/// A start that finds the record of a launch that did not finish, with no reap before it, ends that machine and
/// launches again: the reap skips an instance another command is working on.
#[skuld::test]
fn start_ends_a_machine_whose_launch_did_not_finish_and_launches_again(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    let (_cli, machine) = killed_at(&fx, home, LaunchStep::Recorded);

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();

    assert!(!running(&machine), "the machine of the unfinished launch is ended");
    assert_eq!(fx.fake.launches(), 1);
    let restarted = recorded(&instance).unwrap();
    assert_ne!(restarted.process, machine.process);
    assert_answers_as(&restarted);
    instance.remove().unwrap();
}

#[skuld::test]
fn a_stopped_instance_on_a_superseded_generation_survives_gc_and_starts(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let chain = build_expiring(&fx.env, key(5), None, Some(t0() + days(90)));
    let first = chain.tip().layer_ref();
    let guard = fx.env.store.begin_record().unwrap();
    let mut new = crate::instance::registry::registry_tests::new_instance_on(&chain, Some("foo"), fx.fake.storage());
    new.created_from = home.to_path_buf();
    fx.engine
        .registry()
        .create(new, &guard)
        .unwrap()
        .make_ownerless(&mut || Ok(()))
        .unwrap();
    drop(guard);
    drop(chain);

    // The key is rebuilt after its first generation entered the expiry margin: the first generation is superseded and
    // only the instance refers to it.
    fx.env.clock.set(t0() + days(85));
    drop(build_expiring(&fx.env, key(5), None, Some(t0() + days(85) + days(90))));
    fx.env.store.gc(fx.engine.registry()).unwrap();
    assert!(
        fx.env.store.generation_dir(&first).is_dir(),
        "the instance keeps its generation"
    );

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().expect("the fake launch finds its backing layer");
    instance.remove().unwrap();
}

#[skuld::test]
fn start_tells_the_backend_the_instance_id_and_directory(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    let specs = fx.fake.specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].id, *dir.id());
    assert_eq!(specs[0].dir, dir.path());
    assert!(specs[0].disk.starts_with(&specs[0].dir));
    assert!(specs[0].serial_log.starts_with(&specs[0].dir));
    instance.remove().unwrap();
}

// A backend whose machine learns its endpoints only when it runs: its record says so before and after `resume`.
const BEFORE_RESUME: &str = "unknown before resume";
const AFTER_RESUME: &str = "known after resume";

struct LateRecords(Arc<FakeBackend>);

impl Backend for LateRecords {
    fn launch(&self, spec: &MachineSpec) -> crate::Result<Box<dyn Machine>> {
        Ok(Box::new(LateMachine {
            inner: self.0.launch(spec)?,
            resumed: false,
        }))
    }

    fn attach(&self, rec: &MachineRecord) -> crate::Result<Box<dyn Machine>> {
        self.0.attach(rec)
    }

    fn await_gone(&self, rec: &MachineRecord) -> crate::Result<()> {
        self.0.await_gone(rec)
    }

    fn await_gone_by(&self, rec: &MachineRecord, deadline: Instant) -> crate::Result<AwaitGoneOutcome> {
        self.0.await_gone_by(rec, deadline)
    }

    fn take_failure(&self, rec: &MachineRecord) -> Option<crate::Error> {
        self.0.take_failure(rec)
    }

    fn storage(&self) -> &dyn Storage {
        self.0.storage()
    }

    fn sweep(&self, warn: &mut dyn FnMut(String)) {
        self.0.sweep(warn);
    }

    fn check_available(&self) -> crate::Result<()> {
        self.0.check_available()
    }

    fn check_network(&self, network: crate::Network) -> crate::Result<()> {
        self.0.check_network(network)
    }

    fn checks(&self) -> Vec<Check> {
        self.0.checks()
    }

    fn can_save_memory(&self) -> bool {
        false
    }
}

struct LateMachine {
    inner: Box<dyn Machine>,
    resumed: bool,
}

impl Machine for LateMachine {
    fn record(&self) -> MachineRecord {
        let mut record = self.inner.record();
        record.control = (if self.resumed { AFTER_RESUME } else { BEFORE_RESUME }).to_owned();
        record
    }

    fn serial_log(&self) -> &Path {
        self.inner.serial_log()
    }

    fn resume(&mut self) -> crate::Result<()> {
        self.inner.resume()?;
        self.resumed = true;
        Ok(())
    }

    fn release(&mut self) -> crate::Result<()> {
        self.inner.release()
    }

    fn try_wait(&self) -> crate::Result<Option<crate::backend::MachineExit>> {
        self.inner.try_wait()
    }

    fn request_shutdown(
        &mut self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        self.inner.request_shutdown(bounds, before_send)
    }

    fn await_end(&mut self) -> crate::Result<()> {
        self.inner.await_end()
    }

    fn await_end_by(&mut self, deadline: Instant) -> crate::Result<AwaitEndOutcome> {
        self.inner.await_end_by(deadline)
    }

    fn kill(&mut self, deadline: Option<Instant>) -> crate::Result<KillOutcome> {
        self.inner.kill(deadline)
    }
}

/// Notes what the instance record on disk names as the machine's `qmp` at each launch step.
struct SeesRecord {
    instance_dir: std::sync::OnceLock<std::path::PathBuf>,
    seen: std::sync::Mutex<Vec<(LaunchStep, String)>>,
}

impl LaunchHooks for SeesRecord {
    fn reached(&self, step: LaunchStep, _machine: &MachineRecord) {
        let dir = self.instance_dir.get().expect("the test set the directory");
        let qmp = match InstanceRecord::read(dir).unwrap() {
            RecordRead::Valid(record) => record.machine.map(|m| m.machine.control).unwrap_or_default(),
            _ => panic!("no readable record"),
        };
        self.seen.lock().unwrap().push((step, qmp));
    }
}

#[skuld::test]
fn start_records_the_running_machine_only_once_it_has_handed_it_over(#[fixture(unicode_home)] home: &Path) {
    let hooks = Arc::new(SeesRecord {
        instance_dir: std::sync::OnceLock::new(),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let fx = engine_fixture_with(home, Arc::new(MemoryProgress::default()), hooks.clone(), |fake| {
        Arc::new(LateRecords(fake))
    });
    let dir = instance_in(&fx, "foo", home);
    hooks.instance_dir.set(dir.path().to_path_buf()).unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    // The first record is written while the machine is frozen; the second once it is handed over.
    assert_eq!(
        *hooks.seen.lock().unwrap(),
        [
            (LaunchStep::Spawned, String::new()),
            (LaunchStep::Recorded, BEFORE_RESUME.to_owned()),
            (LaunchStep::Resumed, BEFORE_RESUME.to_owned()),
            (LaunchStep::Answered, BEFORE_RESUME.to_owned()),
        ]
    );
    assert_eq!(recorded(&instance).unwrap().control, AFTER_RESUME);
    instance.remove().unwrap();
}

#[skuld::test]
fn start_gives_the_seed_the_instance_id(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    let seed = std::fs::read_to_string(dir.path().join("seed").join("seed.fake")).unwrap();
    assert!(seed.contains(&format!("instance-id={}", dir.id())), "{seed}");
    instance.remove().unwrap();
}

/// The running instance `foo` whose guest takes the request to power off and stays up, and its machine.
fn staying_up(home: &Path) -> (EngineFixture, Instance, MachineRecord) {
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(crate::engine::NoHooks),
        FakeBackend::new(&TestHost).with_ignored_shutdown(),
        |fake| fake,
    );
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();
    let machine = recorded(&instance).expect("a running machine");
    (fx, instance, machine)
}

/// Not waited for, the guest ends in its own time, and the next stop finds it so.
#[skuld::test]
fn stop_with_a_timeout_of_zero_leaves_the_vm_and_a_stop_after_its_end_reports_it_stopped(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_fx, instance, machine) = staying_up(home);
    let _leak_guard = KillsOnDrop(&machine);

    instance
        .stop(&StopOptions {
            wait: StopWait::NoWait,
            kill: false,
        })
        .expect("the request was sent");

    assert!(running(&machine), "nothing ended the VM");
    assert_eq!(recorded(&instance).as_ref(), Some(&machine));

    VmProcess::attach(&machine.process).unwrap().unwrap().kill().unwrap();
    instance.stop(&TO_THE_END).unwrap();
    assert!(recorded(&instance).is_none());
}

#[skuld::test]
fn stop_at_its_timeout_leaves_the_vm_running_and_with_kill_ends_it(#[fixture(unicode_home)] home: &Path) {
    let (_fx, instance, machine) = staying_up(home);
    let _leak_guard = KillsOnDrop(&machine);
    let stop = |kill| {
        instance
            .stop(&StopOptions {
                wait: StopWait::Within(Duration::from_millis(200)),
                kill,
            })
            .expect_err("the guest stays up")
    };

    let left = stop(false);
    assert_eq!(left.kind(), ErrorKind::TimedOut, "{left}");
    assert!(running(&machine), "the VM was ended without `kill`");

    let killed = stop(true);
    assert_eq!(killed.kind(), ErrorKind::TimedOut, "{killed}");
    assert!(!running(&machine), "the VM survived `kill`");
    assert!(recorded(&instance).is_none());
    instance.start().expect("a killed instance starts again");
    instance.remove().unwrap();
}

/// Powers the VM at the address off once a command says that it waits for that.
#[derive(Default)]
struct PowersOffWhenWaitedFor(std::sync::Mutex<Option<std::net::SocketAddr>>);

impl Progress for PowersOffWhenWaitedFor {
    fn event(&self, event: &Event) {
        if let Event::Status { text, .. } = event
            && text == "waiting for the guest to power off"
            && let Some(vm) = self.0.lock().unwrap().take()
        {
            ask_to_exit(vm).unwrap();
        }
    }
}

/// The guest was asked and powers off only during the start: what runs after it is a new boot.
#[skuld::test]
fn start_after_a_stop_that_did_not_see_the_power_off_boots_a_new_machine(#[fixture(unicode_home)] home: &Path) {
    let timed = StopWait::Within(Duration::from_millis(200));
    for (name, wait, stopped) in [
        ("timed", timed, Err(ErrorKind::TimedOut)),
        ("no-wait", StopWait::NoWait, Ok(())),
    ] {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let progress = Arc::new(PowersOffWhenWaitedFor::default());
        let fx = engine_fixture_from(
            home,
            progress.clone(),
            Arc::new(crate::engine::NoHooks),
            FakeBackend::new(&TestHost).with_ignored_shutdown(),
            |fake| fake,
        );
        instance_in(&fx, "foo", home);
        let instance = Instance::open_in(&fx.engine, "foo").unwrap();
        instance.start().unwrap();
        let first = recorded(&instance).unwrap();
        let _leak_guard = KillsOnDrop(&first);
        let options = StopOptions { wait, kill: false };
        assert_eq!(instance.stop(&options).map_err(|e| e.kind()), stopped);
        assert!(running(&first), "the guest has not powered off");
        let port = started_port(first.serial_log.parent().unwrap());
        *progress.0.lock().unwrap() = Some(([127, 0, 0, 1], port).into());

        instance.start().unwrap();

        assert!(!running(&first), "{name}: the machine that was to power off still runs");
        let second = recorded(&instance).unwrap();
        assert_ne!(first.process, second.process);
        assert_eq!(fx.fake.launches(), 2);
        assert_answers_as(&second);
        instance.start().expect("nobody asked the new machine to shut down");
        assert_eq!(fx.fake.launches(), 2);
        instance.remove().unwrap();
    }
}

#[skuld::test]
fn stop_deletes_the_leftovers_of_a_running_machine(#[fixture(unicode_home)] home: &Path) {
    let fx = leaking_fixture(home, Arc::new(MemoryProgress::default()));
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();
    let leftovers = recorded(&instance).unwrap().leftovers;
    assert!(!leftovers.is_empty());
    assert!(
        leftovers.iter().all(|path| path.exists()),
        "the running machine made them"
    );

    instance.stop(&TO_THE_END).unwrap();

    assert!(!running(&fx.fake.launched()[0]));
    for leftover in leftovers {
        assert!(!leftover.exists(), "stop left {}", leftover.display());
    }
    instance.remove().unwrap();
}

#[skuld::test]
fn start_over_a_stale_record_deletes_the_old_machines_leftovers(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let sleeper = Sleeper::spawn();
    let socket = home.join("stale.sock");
    std::fs::write(&socket, b"x").unwrap();
    let (leftovers, claim) = claimed(vec![socket.clone()]);
    let stale = MachineRecord {
        process: sleeper.record(),
        control: String::new(),
        ssh: Vec::new(),
        serial_log: std::path::PathBuf::new(),
        leftovers,
        claim,
        no_reboot: false,
    };
    sleeper.finish();
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |r| r.machine = Some(launched(stale.clone())))
        .unwrap();
    drop(op);

    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.start().unwrap();

    assert_eq!(fx.fake.launches(), 1, "the dead machine is replaced");
    assert!(!socket.exists(), "the old machine's leftovers are deleted");
    instance.remove().unwrap();
}

// Failures while launching ============================================================================================

/// A backend whose machines count their `kill` calls, and whose process lives on when the machine is dropped (as a
/// backend's does when its machine is not a contained child): only an explicit `kill` stops it. With `fail_resume`,
/// a machine runs after `resume` but reports a failure. With `fail_kill`, `kill` is counted and fails without ending
/// the machine.
pub(super) struct Spied {
    inner: Arc<FakeBackend>,
    fail_resume: bool,
    fail_kill: bool,
    kills: Arc<AtomicUsize>,
}

impl Spied {
    pub(super) fn wrap(fail_resume: bool) -> (impl FnOnce(Arc<FakeBackend>) -> Arc<dyn Backend>, Arc<AtomicUsize>) {
        Spied::wrap_with(fail_resume, false)
    }

    pub(super) fn wrap_with(
        fail_resume: bool,
        fail_kill: bool,
    ) -> (impl FnOnce(Arc<FakeBackend>) -> Arc<dyn Backend>, Arc<AtomicUsize>) {
        let kills = Arc::new(AtomicUsize::new(0));
        let counted = kills.clone();
        (
            move |inner| {
                Arc::new(Spied {
                    inner,
                    fail_resume,
                    fail_kill,
                    kills: counted,
                }) as Arc<dyn Backend>
            },
            kills,
        )
    }
}

impl Backend for Spied {
    fn launch(&self, spec: &MachineSpec) -> crate::Result<Box<dyn Machine>> {
        Ok(Box::new(SpiedMachine {
            inner: self.inner.launch(spec)?,
            fail_resume: self.fail_resume,
            fail_kill: self.fail_kill,
            kills: self.kills.clone(),
        }))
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
        false
    }
}

struct SpiedMachine {
    inner: Box<dyn Machine>,
    fail_resume: bool,
    fail_kill: bool,
    kills: Arc<AtomicUsize>,
}

impl Drop for SpiedMachine {
    fn drop(&mut self) {
        // A frozen machine cannot be released and is killed by its own drop; a running one now outlives this handle.
        let _ = self.inner.release();
    }
}

impl Machine for SpiedMachine {
    fn record(&self) -> MachineRecord {
        self.inner.record()
    }

    fn serial_log(&self) -> &Path {
        self.inner.serial_log()
    }

    fn resume(&mut self) -> crate::Result<()> {
        self.inner.resume()?;
        if self.fail_resume {
            return Err(crate::Error::new(
                ErrorKind::Internal,
                "the machine lost its control channel",
            ));
        }
        Ok(())
    }

    fn release(&mut self) -> crate::Result<()> {
        self.inner.release()
    }

    fn try_wait(&self) -> crate::Result<Option<crate::backend::MachineExit>> {
        self.inner.try_wait()
    }

    fn request_shutdown(
        &mut self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        self.inner.request_shutdown(bounds, before_send)
    }

    fn await_end(&mut self) -> crate::Result<()> {
        self.inner.await_end()
    }

    fn await_end_by(&mut self, deadline: Instant) -> crate::Result<AwaitEndOutcome> {
        self.inner.await_end_by(deadline)
    }

    fn kill(&mut self, deadline: Option<Instant>) -> crate::Result<KillOutcome> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        if self.fail_kill {
            return Err(crate::Error::new(ErrorKind::Io, "the control channel refused the kill"));
        }
        self.inner.kill(deadline)
    }
}

/// What a machine's release saw of its instance.
#[derive(Debug, PartialEq, Eq)]
struct AtRelease {
    op_held: bool,
    /// The record on disk still marked the launch unfinished.
    launch_unfinished: bool,
}

/// A backend whose machines, when released, note what they see of the instance at that moment.
struct NotesOpLock {
    inner: Arc<FakeBackend>,
    dir: Arc<crate::instance::dir::InstanceDir>,
    at_release: Arc<std::sync::Mutex<Vec<AtRelease>>>,
    fail_release: bool,
}

impl Backend for NotesOpLock {
    fn launch(&self, spec: &MachineSpec) -> crate::Result<Box<dyn Machine>> {
        Ok(Box::new(NotesOpLockMachine {
            inner: self.inner.launch(spec)?,
            dir: self.dir.clone(),
            at_release: self.at_release.clone(),
            fail_release: self.fail_release,
        }))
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
        false
    }
}

struct NotesOpLockMachine {
    inner: Box<dyn Machine>,
    dir: Arc<crate::instance::dir::InstanceDir>,
    at_release: Arc<std::sync::Mutex<Vec<AtRelease>>>,
    fail_release: bool,
}

impl Machine for NotesOpLockMachine {
    fn record(&self) -> MachineRecord {
        self.inner.record()
    }

    fn serial_log(&self) -> &Path {
        self.inner.serial_log()
    }

    fn resume(&mut self) -> crate::Result<()> {
        self.inner.resume()
    }

    fn release(&mut self) -> crate::Result<()> {
        let op_held = self.dir.try_op_exclusive().unwrap().is_none();
        let launch_unfinished = self
            .dir
            .record()
            .unwrap()
            .machine
            .is_some_and(|recorded| recorded.launch_unfinished);
        self.at_release.lock().unwrap().push(AtRelease {
            op_held,
            launch_unfinished,
        });
        if self.fail_release {
            return Err(crate::Error::new(ErrorKind::Internal, "the machine cannot be released"));
        }
        self.inner.release()
    }

    fn try_wait(&self) -> crate::Result<Option<crate::backend::MachineExit>> {
        self.inner.try_wait()
    }

    fn request_shutdown(
        &mut self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        self.inner.request_shutdown(bounds, before_send)
    }

    fn await_end(&mut self) -> crate::Result<()> {
        self.inner.await_end()
    }

    fn await_end_by(&mut self, deadline: Instant) -> crate::Result<AwaitEndOutcome> {
        self.inner.await_end_by(deadline)
    }

    fn kill(&mut self, deadline: Option<Instant>) -> crate::Result<KillOutcome> {
        self.inner.kill(deadline)
    }
}

#[skuld::test]
fn start_releases_the_machine_while_it_holds_the_op_lock(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = Arc::new(instance_in(&fx, "foo", home));
    let at_release = Arc::new(std::sync::Mutex::new(Vec::new()));
    let engine = notes_op_lock_engine(&fx, &dir, &at_release, false);
    let instance = Instance::open_in(&engine, "foo").unwrap();

    instance.start().unwrap();

    let op_held: Vec<bool> = at_release.lock().unwrap().iter().map(|seen| seen.op_held).collect();
    assert_eq!(
        op_held,
        [true],
        "another start could otherwise see a machine that is still contained and about to be released"
    );
    instance.remove().unwrap();
}

/// A start killed before it released the machine must leave the record marked: the next command ends that machine.
#[skuld::test]
fn start_clears_the_launch_mark_only_once_it_has_released_the_machine(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = Arc::new(instance_in(&fx, "foo", home));
    let at_release = Arc::new(std::sync::Mutex::new(Vec::new()));
    let engine = notes_op_lock_engine(&fx, &dir, &at_release, false);
    let instance = Instance::open_in(&engine, "foo").unwrap();

    instance.start().unwrap();

    let marked: Vec<bool> = at_release
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.launch_unfinished)
        .collect();
    assert_eq!(marked, [true], "the mark is still set when the machine is released");
    let machine = fx.fake.launched()[0].clone();
    assert_eq!(dir.record().unwrap().machine, Some(launched(machine)));
    instance.remove().unwrap();
}

#[skuld::test]
fn a_release_that_fails_kills_the_machine_and_clears_the_record(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = Arc::new(instance_in(&fx, "foo", home));
    let at_release = Arc::new(std::sync::Mutex::new(Vec::new()));
    let engine = notes_op_lock_engine(&fx, &dir, &at_release, true);
    let instance = Instance::open_in(&engine, "foo").unwrap();

    let error = instance.start().expect_err("the release fails");

    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    let machine = fx.fake.launched()[0].clone();
    wait_until_dead(&machine);
    assert!(!running(&machine), "a machine that cannot be released must not run");
    assert!(recorded(&instance).is_none());
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    instance.remove().unwrap();
}

/// An engine over the fixture's state whose backend notes the op lock at each release.
fn notes_op_lock_engine(
    fx: &EngineFixture,
    dir: &Arc<crate::instance::dir::InstanceDir>,
    at_release: &Arc<std::sync::Mutex<Vec<AtRelease>>>,
    fail_release: bool,
) -> Arc<crate::engine::Engine> {
    crate::engine::Engine::with_parts(crate::engine::EngineParts {
        dirs: fx.env.dirs.clone(),
        host: &crate::test_support::host::TestHost,
        backends: as_qemu(Arc::new(NotesOpLock {
            inner: fx.fake.clone(),
            dir: dir.clone(),
            at_release: at_release.clone(),
            fail_release,
        })),
        guests: fx.guests.clone(),
        clock: Arc::new(crate::store::layers::SystemClock),
        progress: Arc::new(MemoryProgress::default()),
        hooks: Arc::new(crate::engine::NoHooks),
        boot_bound: crate::engine::DEFAULT_BOOT_BOUND,
    })
}

#[skuld::test]
fn a_resume_that_fails_kills_the_machine_clears_the_record_and_deletes_its_leftovers(
    #[fixture(unicode_home)] home: &Path,
) {
    let (wrap, kills) = Spied::wrap(true);
    let fx = engine_fixture_from(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(crate::engine::NoHooks),
        leaking_backend(home),
        wrap,
    );
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the resume fails");

    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    assert_eq!(kills.load(Ordering::SeqCst), 1, "the machine is killed");
    let machine = fx.fake.launched()[0].clone();
    wait_until_dead(&machine);
    assert!(!running(&machine), "a machine that failed to resume must not run");
    assert!(recorded(&instance).is_none(), "the record names no machine");
    assert!(!machine.leftovers.is_empty());
    for leftover in &machine.leftovers {
        assert!(!leftover.exists(), "the failed start left {}", leftover.display());
    }
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    instance.remove().unwrap();
}

#[skuld::test]
fn a_resume_that_fails_with_a_machine_that_cannot_be_killed_keeps_the_record_and_names_both_errors(
    #[fixture(unicode_home)] home: &Path,
) {
    let (wrap, kills) = Spied::wrap_with(true, true);
    let fx = engine_fixture_with(
        home,
        Arc::new(MemoryProgress::default()),
        Arc::new(crate::engine::NoHooks),
        wrap,
    );
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the resume fails");

    let machine = fx.fake.launched()[0].clone();
    let _leak_guard = KillsOnDrop(&machine);
    assert_eq!(kills.load(Ordering::SeqCst), 1, "the machine was to be killed");
    assert!(running(&machine), "the kill failed, so the machine still runs");
    let kept = recorded(&instance).expect("the record still names the machine that may run");
    assert_eq!(kept.process, machine.process);
    let text = error.to_string();
    assert!(
        text.contains("lost its control channel"),
        "the resume failure is lost: {text}"
    );
    assert!(text.contains("refused the kill"), "the kill failure is lost: {text}");
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    // The next command on the instance finds the machine through the record and ends it.
    instance.stop(&TO_THE_END).unwrap();
    assert!(!running(&machine));
    assert!(recorded(&instance).is_none());
    instance.remove().unwrap();
}

// Keys, the ssh_config entry and the wait for the guest ===============================================================

const KEY_FILES: [&str; 4] = ["client", "client.pub", "host", "host.pub"];

fn key_bytes(instance_dir: &Path) -> Vec<Vec<u8>> {
    KEY_FILES
        .iter()
        .map(|name| std::fs::read(instance_dir.join("keys").join(name)).unwrap())
        .collect()
}

/// What was true when the fake guest was asked whether it was ready.
#[derive(Debug, PartialEq, Eq)]
struct AtReady {
    seed_written: bool,
    keys_written: bool,
    conf_written: bool,
}

/// Records an [`AtReady`] for the instance in `instance_dir` each time the guests of `fx` are asked.
fn observe_readiness(fx: &EngineFixture, instance_dir: &Path) -> Arc<std::sync::Mutex<Vec<AtReady>>> {
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, dir) = (observed.clone(), instance_dir.to_path_buf());
    let conf = fx.env.dirs.ssh().join("foo.conf");
    let is_file = |path: &Path| {
        symlink_metadata_if_present(path)
            .unwrap()
            .is_some_and(|meta| meta.is_file())
    };
    fx.guests.on_ready(move || {
        seen.lock().unwrap().push(AtReady {
            seed_written: is_file(&dir.join("seed").join("seed.fake")),
            keys_written: KEY_FILES.iter().all(|name| is_file(&dir.join("keys").join(name))),
            conf_written: is_file(&conf),
        });
    });
    observed
}

#[skuld::test]
fn instance_start_generates_keys_writes_the_ssh_config_entry_and_waits_for_readiness_before_releasing(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let observed = observe_readiness(&fx, dir.path());
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    assert_eq!(
        *observed.lock().unwrap(),
        [AtReady {
            seed_written: true,
            keys_written: true,
            conf_written: true,
        }],
        "the guest is asked once, after the keys, the seed and the conf"
    );
    let machine = recorded(&instance).unwrap();
    assert!(running(&machine));
    instance.remove().unwrap();
}

#[skuld::test]
fn the_ssh_config_entry_names_the_alias_the_key_files_and_the_guests_port(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    let machine = recorded(&instance).unwrap();
    let port = machine.ssh[0].addr.port();
    assert_eq!(
        port,
        fx.server.addr().port(),
        "the machine reports the guest's SSH server"
    );
    assert_ne!(port, started_port(dir.path()), "and not the port of the VM process");
    let slashed = |path: std::path::PathBuf| path.to_str().unwrap().replace('\\', "/");
    let identity = slashed(dir.path().join("keys").join("client"));
    let known_hosts = slashed(dir.path().join("known_hosts"));
    let conf = std::fs::read_to_string(fx.env.dirs.ssh().join("foo.conf")).unwrap();
    for line in [
        "Host foo".to_owned(),
        format!("    Port {port}"),
        format!("    IdentityFile \"{identity}\""),
        format!("    UserKnownHostsFile \"{known_hosts}\""),
        format!("    HostKeyAlias devvm-{}", dir.id()),
    ] {
        assert!(
            conf.lines().any(|l| l == line),
            "{line:?} is not a line of:
{conf}"
        );
    }
    let host_public = InstanceKeys::read(&dir.path().join("keys")).unwrap().host_public;
    let mut key = host_public.split_whitespace();
    let (kind, key) = (key.next().unwrap(), key.next().unwrap());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("known_hosts")).unwrap(),
        format!(
            "devvm-{} {kind} {key}
",
            dir.id()
        ),
        "known_hosts holds the instance's host key under its alias"
    );
    instance.remove().unwrap();
}

#[skuld::test]
fn an_unready_guest_reports_what_it_awaited_and_the_serial_log(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    // The listener is held for the whole test and never accepts: the port stays ours, and no SSH banner ever comes.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let nothing = silent.local_addr().unwrap();
    let backend = Arc::new(FakeBackend::new(&TestHost).with_ssh_endpoint(nothing));
    let engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(backend),
        fx.guests.clone(),
        Arc::new(MemoryProgress::default()),
        std::time::Duration::from_millis(300),
        Arc::new(crate::engine::NoHooks),
    );

    let error = Instance::open_in(&engine, "foo")
        .unwrap()
        .start()
        .expect_err("no guest answers");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    let message = error.message();
    assert!(
        message.contains(&format!("waiting for SSH on {nothing} to answer")),
        "{message}"
    );
    assert!(message.contains("300ms"), "the bound is named: {message}");
    assert_eq!(
        error.serial_log(),
        Some(dir.path().join("serial.log").as_path()),
        "the serial log is named: {message}"
    );
}

#[skuld::test]
fn a_readiness_failure_kills_the_machine_and_clears_the_record(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    fx.guests.ready_when("exit 3");
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.start().expect_err("the guest is not ready");

    assert!(error.message().contains("exit 3"), "{error}");
    let machine = fx.fake.launched()[0].clone();
    wait_until_dead(&machine);
    assert!(!running(&machine), "a guest that never became ready must not run");
    assert!(recorded(&instance).is_none(), "the record names no machine");
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
    fx.guests.ready_when("echo ready");
    instance.start().expect("the instance starts once the guest answers");
    instance.remove().unwrap();
}

#[skuld::test]
fn keys_are_generated_once_and_a_restart_reuses_them_and_the_seed_bytes(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    let seed = || std::fs::read(dir.path().join("seed").join("seed.fake")).unwrap();

    instance.start().unwrap();
    let (keys, first_seed) = (key_bytes(dir.path()), seed());
    instance.stop(&TO_THE_END).unwrap();
    instance.start().unwrap();

    assert_eq!(key_bytes(dir.path()), keys, "a restart reads the keys it made");
    assert_eq!(seed(), first_seed, "and feeds the guest the same seed");
    instance.remove().unwrap();
}

#[skuld::test]
fn the_seed_carries_the_instances_keys_and_a_restart_the_same_ones(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();
    instance.stop(&TO_THE_END).unwrap();
    instance.start().unwrap();

    let keys = InstanceKeys::read(&dir.path().join("keys")).unwrap();
    let seeds = fx.guests.seeds();
    assert_eq!(seeds.len(), 2);
    for seed in &seeds {
        assert_eq!(seed.keys.client_public, keys.client_public);
        assert_eq!(seed.keys.host_public, keys.host_public);
        assert_eq!(
            secrecy::ExposeSecret::expose_secret(&seed.keys.host_private),
            secrecy::ExposeSecret::expose_secret(&keys.host_private)
        );
        assert_eq!(seed.instance_id, *dir.id());
    }
    instance.remove().unwrap();
}

#[skuld::test]
fn the_seed_names_the_machine_by_its_id_not_its_label_and_a_restart_keeps_the_name(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = memory_fixture(home);
    let dir = instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();
    instance.stop(&TO_THE_END).unwrap();
    instance.start().unwrap();

    let seeds = fx.guests.seeds();
    assert_eq!(seeds.len(), 2);
    for seed in &seeds {
        assert_eq!(seed.hostname, dir.id().hostname());
        assert_ne!(seed.hostname, "foo");
    }
    instance.remove().unwrap();
}

#[skuld::test]
fn a_second_process_builds_its_target_from_the_record_and_the_keys(#[fixture(unicode_home)] home: &Path) {
    let fx = memory_fixture(home);
    instance_in(&fx, "foo", home);
    Instance::open_in(&fx.engine, "foo").unwrap().start().unwrap();

    // An engine of its own over the same directories shares nothing in memory with the one that started the machine.
    let other = engine_over(
        &fx,
        &TestHost,
        as_qemu(fx.fake.clone()),
        Arc::new(MemoryProgress::default()),
    );
    let instance = Instance::open_in(&other, "foo").unwrap();
    let op = instance.dir().op_shared().unwrap();
    let target = read_target(&other, instance.dir(), &op).unwrap().target;
    let session = SshSession::connect(&target, Keepalive::STANDARD, VmExit::never(), None, &NullProgress).unwrap();
    let output = session.exec_collect("echo from another process").unwrap();

    assert_eq!(output.stdout, b"from another process\n");
    drop((session, op));
    instance.remove().unwrap();
}

#[skuld::test]
fn key_write_warnings_are_shown_as_progress_lines(#[fixture(unicode_home)] home: &Path) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    let dir = instance_in(&fx, "foo", home);
    // A file where a temporary directory of an earlier write should be: it cannot be removed as one.
    std::fs::write(dir.path().join(".keys-stuck"), "not a directory").unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("instance foo: ") && m.contains(".keys-stuck")),
        "{messages:?}"
    );
    instance.remove().unwrap();
}

#[skuld::test]
fn an_ssh_config_refusal_is_shown_and_the_instance_still_starts(#[fixture(unicode_home)] home: &Path) {
    // `%` in the state directory: ssh cannot include a file from it, so `ensure_top_level` refuses.
    let home = home.join("100%");
    std::fs::create_dir(&home).unwrap();
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(&home, progress.clone());
    instance_in(&fx, "foo", &home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance
        .start()
        .expect("the embedded client does not read the ssh configuration");

    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("instance foo: cannot write the ssh configuration:") && m.contains('%')),
        "{messages:?}"
    );
    assert!(running(&recorded(&instance).unwrap()));
    instance.remove().unwrap();
}

#[skuld::test]
fn an_ssh_config_refusal_and_a_failed_entry_write_are_both_shown(#[fixture(unicode_home)] home: &Path) {
    // `%` in the state directory: `ensure_top_level` refuses. A directory where `foo.conf` goes: the entry cannot be
    // written either.
    let home = home.join("100%");
    std::fs::create_dir(&home).unwrap();
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(&home, progress.clone());
    instance_in(&fx, "foo", &home);
    std::fs::create_dir_all(fx.env.dirs.ssh().join("foo.conf")).unwrap();
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance
        .start()
        .expect("the embedded client does not read the ssh configuration");

    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("instance foo: cannot write the ssh configuration:")
                && m.find("ssh cannot include portably") < m.find("foo.conf")
                && m.contains("ssh cannot include portably")
                && m.ends_with(" as well")),
        "{messages:?}"
    );
    instance.remove().unwrap();
}

#[skuld::test]
fn a_degraded_first_boot_is_reported_on_the_progress_channel_and_the_start_succeeds(
    #[fixture(unicode_home)] home: &Path,
) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    instance_in(&fx, "foo", home);
    fx.guests.degraded("degraded done: modules failed");
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    instance.start().unwrap();

    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("instance foo: ") && m.contains("degraded done: modules failed")),
        "{messages:?}"
    );
    instance.remove().unwrap();
}
