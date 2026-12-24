use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use crate::access::RequestError;
use crate::backend::MachineRecord;
use crate::backend::fake::FakeBackend;
use crate::backend::table::table_tests::{as_qemu, no_backends, routed};
use crate::contain::VmProcess;
use crate::contain::contain_tests::Sleeper;
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_fixture, engine_over, guest_instance_in, image_of, instance_in, is_there,
    record_machine, stub_fixture, stub_fixture_over, write_conf,
};
use crate::engine::{Engine, EngineParts, LaunchHooks, LaunchStep};
use crate::guest::fake::ServedGuests;
use crate::instance::dir::InstanceDir;
use crate::instance::name::InstanceName;
use crate::instance::record::record_tests::{launched, unfinished};
use crate::instance::record::{InstanceRecord, RecordRead};
use crate::instance::registry::registry_tests::lock_files_in;
use crate::store::layers::layers_tests::names;
use crate::test_support::claimed::claimed;
use crate::test_support::fake_vm::{connect_when_up, started_port};
use crate::test_support::fixtures::{ChannelProgress, MemoryProgress, TO_THE_END, stderr_progress, unicode_home};
use crate::test_support::host::{NO_ACCELERATOR, NoAccelHost, TestHost};
use crate::test_support::sshd::TestSshd;
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::{
    Command, Dirs, Error, ErrorKind, Guest, GuestKind, Instance, InstanceState, ListFilter, StartOptions, StopOptions,
};

/// Reads progress messages until `count` of them say `waiting for`: that many commands are provably queued on a lock.
pub(crate) fn queued(messages: &Receiver<String>, count: usize) {
    let mut seen = 0;
    while seen < count {
        if messages.recv().unwrap().starts_with("waiting for") {
            seen += 1;
        }
    }
}

#[skuld::test]
fn remove_kills_a_running_machine_by_recorded_identity_and_deletes_everything(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    let dir = instance_in(&fx, "foo", home);
    let sleeper = Sleeper::spawn();
    let machine = MachineRecord {
        process: sleeper.record(),
        control: String::new(),
        ssh: Vec::new(),
        serial_log: std::path::PathBuf::new(),
        leftovers: Vec::new(),
        claim: None,
        no_reboot: false,
    };
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |r: &mut InstanceRecord| {
        r.machine = Some(launched(machine.clone()))
    })
    .unwrap();
    drop(op);

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();
    assert!(
        VmProcess::attach(&machine.process).unwrap().is_none(),
        "the VM is dead when remove returns"
    );
    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(lock_files_in(&fx.env.dirs).is_empty());
    assert_eq!(
        Instance::open_in(&fx.engine, "foo").err().unwrap().kind(),
        ErrorKind::NotFound
    );
}

#[skuld::test]
fn remove_deletes_the_leftovers_of_the_machine(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    let dir = instance_in(&fx, "foo", home);
    let sleeper = Sleeper::spawn();
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    let (leftovers, claim) = claimed(vec![socket.clone(), home.join("never-existed")]);
    record_machine(
        &dir,
        &MachineRecord {
            process: sleeper.record(),
            control: String::new(),
            ssh: Vec::new(),
            serial_log: std::path::PathBuf::new(),
            leftovers,
            claim,
            no_reboot: false,
        },
    );

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();
    assert!(!socket.exists());
}

#[skuld::test]
fn stop_deletes_the_leftovers_of_a_machine_that_is_already_gone(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    let dir = instance_in(&fx, "foo", home);
    let sleeper = Sleeper::spawn();
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    let (leftovers, claim) = claimed(vec![socket.clone()]);
    let machine = MachineRecord {
        process: sleeper.record(),
        control: String::new(),
        ssh: Vec::new(),
        serial_log: std::path::PathBuf::new(),
        leftovers,
        claim,
        no_reboot: false,
    };
    sleeper.finish();
    record_machine(&dir, &machine);

    Instance::open_in(&fx.engine, "foo").unwrap().stop(&TO_THE_END).unwrap();
    assert!(!socket.exists());
    assert!(dir.record().unwrap().machine.is_none());
}

#[skuld::test]
fn remove_and_remove_queued_together_have_one_winner(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let dir = instance_in(&fx, "foo", home);
    let first = Instance::open_in(&fx.engine, "foo").unwrap();
    let second = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = dir.op_exclusive().unwrap();

    let results = std::thread::scope(|scope| {
        let a = scope.spawn(move || first.remove());
        let b = scope.spawn(move || second.remove());
        // Both removals are now waiting on the op lock; without it neither would have said so.
        queued(&messages, 2);
        drop(holder);
        [a.join().unwrap(), b.join().unwrap()]
    });
    let ok = results.iter().filter(|r| r.is_ok()).count();
    let not_found = results
        .iter()
        .filter(|r| r.as_ref().is_err_and(|e| e.kind() == ErrorKind::NotFound))
        .count();
    assert_eq!((ok, not_found), (1, 1), "{results:?}");
    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(lock_files_in(&fx.env.dirs).is_empty());
}

#[skuld::test]
fn a_remove_queued_behind_a_holder_does_not_remove_a_recreated_name(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let first = instance_in(&fx, "foo", home);
    let waiting = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = first.op_exclusive().unwrap();

    std::thread::scope(|scope| {
        let waiter = scope.spawn(move || waiting.remove());
        queued(&messages, 1);

        // The instance is removed behind the holder's back and its name is taken by a new one.
        std::fs::remove_dir_all(fx.env.dirs.instances().join("foo")).unwrap();
        fx.engine.registry().locks().remove(first.id()).unwrap();
        let second = instance_in(&fx, "foo", home);
        let before = std::fs::read(second.path().join("record.json")).unwrap();
        drop(holder);

        let error = waiter.join().unwrap().expect_err("the instance it queued for is gone");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(std::fs::read(second.path().join("record.json")).unwrap(), before);
        assert!(fx.engine.registry().open(&InstanceName::parse("foo").unwrap()).is_ok());
    });
}

#[skuld::test]
fn a_start_queued_behind_a_remove_does_not_start_a_recreated_name(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let first = instance_in(&fx, "foo", home);
    let waiting = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = first.op_exclusive().unwrap();

    std::thread::scope(|scope| {
        let waiter = scope.spawn(move || waiting.start());
        queued(&messages, 1);

        std::fs::remove_dir_all(fx.env.dirs.instances().join("foo")).unwrap();
        fx.engine.registry().locks().remove(first.id()).unwrap();
        let second = instance_in(&fx, "foo", home);
        let before = std::fs::read(second.path().join("record.json")).unwrap();
        drop(holder);

        let error = waiter.join().unwrap().expect_err("the instance it queued for is gone");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(fx.fake.launches(), 0, "nothing was launched");
        assert_eq!(std::fs::read(second.path().join("record.json")).unwrap(), before);
    });
}

#[skuld::test]
fn stop_is_idempotent(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, Arc::new(MemoryProgress::default()));
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    instance.stop(&TO_THE_END).expect("a stopped instance stops");
    instance.stop(&TO_THE_END).expect("and again");
}

#[skuld::test]
fn stop_and_remove_queued_together_end_with_nothing_left(#[fixture(unicode_home)] home: &Path) {
    let (progress, messages) = ChannelProgress::new();
    let fx = engine_fixture(home, progress);
    let dir = instance_in(&fx, "foo", home);
    let stopper = Instance::open_in(&fx.engine, "foo").unwrap();
    let remover = Instance::open_in(&fx.engine, "foo").unwrap();
    let holder = dir.op_exclusive().unwrap();

    let (stopped, removed) = std::thread::scope(|scope| {
        let a = scope.spawn(move || stopper.stop(&TO_THE_END));
        let b = scope.spawn(move || remover.remove());
        queued(&messages, 2);
        drop(holder);
        (a.join().unwrap(), b.join().unwrap())
    });
    removed.expect("the remove always succeeds");
    // Either stop ran first (a no-op on a stopped instance) or the instance was already gone.
    if let Err(e) = stopped {
        assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
    }
    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(lock_files_in(&fx.env.dirs).is_empty());
}

#[skuld::test]
fn remove_deletes_the_ssh_config_entry_and_leaves_the_others(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    instance_in(&fx, "foo", home);
    instance_in(&fx, "bar", home);
    let foo = write_conf(&fx.engine, home, "foo");
    let bar = write_conf(&fx.engine, home, "bar");

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();

    assert!(!is_there(&foo));
    assert!(is_there(&bar), "another instance keeps its entry");
}

// The machine is found and ended through the backend ==================================================================

#[skuld::test]
fn remove_ends_the_machine_through_the_backend(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    record_machine(&dir, &dead_machine(vec![socket.clone()]));

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();

    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert!(!socket.exists(), "the leftovers go once the machine is dead");
    assert!(names(&fx.env.dirs.instances()).is_empty());
}

#[skuld::test]
fn remove_of_a_machine_the_backend_reports_gone_deletes_the_instance_and_the_leftovers(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, _) = stub_fixture(home, Attach::Gone);
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    record_machine(&dir, &dead_machine(vec![socket.clone()]));

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();

    assert_eq!(
        stub.calls(),
        ["attach", "await_gone"],
        "its end is awaited before its files go"
    );
    assert!(!socket.exists());
    assert!(names(&fx.env.dirs.instances()).is_empty());
}

#[skuld::test]
fn remove_that_cannot_kill_the_machine_keeps_the_instance_and_its_record(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    stub.fail_stops();
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    let machine = dead_machine(vec![socket.clone()]);
    record_machine(&dir, &machine);

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .remove()
        .expect_err("the machine cannot be killed");

    assert!(error.message().contains("refuses to kill"), "{error}");
    assert_eq!(
        dir.record().unwrap().machine,
        Some(launched(machine.clone())),
        "the record still names it"
    );
    assert!(socket.exists(), "a machine that may still run keeps its files");
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
}

/// macOS's process for the VM may outlast it.
#[skuld::test]
fn remove_waits_for_the_process_a_killed_vm_leaves_however_long_it_takes(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();

    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert_eq!(stub.deadlines(), [(WaitKind::Kill, None)]);
    assert!(names(&fx.env.dirs.instances()).is_empty());
}

#[skuld::test]
fn remove_when_the_backend_cannot_look_keeps_the_instance(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, _) = stub_fixture(home, Attach::Fails(ErrorKind::Io));
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .remove()
        .expect_err("the machine cannot be looked for");

    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(dir.record().unwrap().machine.is_some());
}

#[skuld::test]
fn stop_shuts_the_machine_down_through_the_backend(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    record_machine(&dir, &dead_machine(vec![socket.clone()]));

    Instance::open_in(&fx.engine, "foo").unwrap().stop(&TO_THE_END).unwrap();

    assert_eq!(stub.calls(), ["attach", "request_shutdown", "await_end"]);
    assert!(!socket.exists());
    assert!(dir.record().unwrap().machine.is_none());
}

#[skuld::test]
fn stop_of_a_machine_the_backend_reports_gone_awaits_its_end_then_clears_the_record(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, _) = stub_fixture(home, Attach::Gone);
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    record_machine(&dir, &dead_machine(vec![socket.clone()]));

    Instance::open_in(&fx.engine, "foo").unwrap().stop(&TO_THE_END).unwrap();

    assert_eq!(stub.calls(), ["attach", "await_gone"]);
    assert!(!socket.exists());
    assert!(dir.record().unwrap().machine.is_none());
}

#[skuld::test]
fn start_over_a_machine_the_backend_reports_gone_awaits_its_end_before_it_launches(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, _) = stub_fixture(home, Attach::Gone);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .start()
        .expect_err("the stub launches nothing");

    assert_eq!(stub.calls(), ["attach", "await_gone"]);
}

/// Records `machine` as the machine of `dir` while its launch has not finished, as a launcher killed then leaves it.
fn record_unfinished(dir: &InstanceDir, machine: &MachineRecord) {
    let op = dir.op_exclusive().unwrap();
    dir.update(&op, &mut |r| r.machine = Some(unfinished(machine.clone())))
        .unwrap();
}

/// The machine of a launch that did not finish was never handed over: stop kills it rather than asking its guest.
#[skuld::test]
fn stop_kills_a_machine_whose_launch_did_not_finish(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    record_unfinished(&dir, &dead_machine(vec![socket.clone()]));

    Instance::open_in(&fx.engine, "foo").unwrap().stop(&TO_THE_END).unwrap();

    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert!(!socket.exists());
    assert!(dir.record().unwrap().machine.is_none());
}

/// Who removes an instance, or clears up after a launch that did not finish, is not told how its VM ended.
#[skuld::test]
fn a_remove_and_an_unfinished_launch_do_not_ask_how_the_vm_ended(#[fixture(unicode_home)] home: &Path) {
    type End = fn(Instance) -> crate::Result<()>;
    let ends: [(&str, bool, End); 2] = [
        ("remove", false, |instance| instance.remove()),
        ("unfinished", true, |instance| instance.stop(&TO_THE_END)),
    ];
    for (name, is_unfinished, end) in ends {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, progress) = stub_fixture(home, Attach::Gone);
        stub.gone_with(crate::Error::new(ErrorKind::Io, "the VM failed"));
        let dir = instance_in(&fx, "foo", home);
        if is_unfinished {
            record_unfinished(&dir, &dead_machine(Vec::new()));
        } else {
            record_machine(&dir, &dead_machine(Vec::new()));
        }

        end(Instance::open_in(&fx.engine, "foo").unwrap()).expect(name);

        assert_eq!(progress.warnings(), Vec::<String>::new(), "{name}");
    }
}

/// `list` takes no op lock, so it may meet a launch at work: what it shows is whether the recorded machine runs.
#[skuld::test]
fn an_instance_whose_launch_did_not_finish_is_listed_by_whether_its_machine_runs(#[fixture(unicode_home)] home: &Path) {
    let (fx, _stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_unfinished(&dir, &dead_machine(Vec::new()));

    assert_eq!(
        fx.engine.list(ListFilter::All).unwrap()[0].state,
        InstanceState::Running
    );
}

#[skuld::test]
fn an_instance_whose_launch_did_not_finish_has_no_guest_to_reach(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_unfinished(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .run(&Command::new(["true"]))
        .expect_err("nothing runs");
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(stub.calls().is_empty(), "{:?}", stub.calls());
}

#[skuld::test]
fn stop_that_cannot_shut_the_machine_down_keeps_the_record(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    stub.fail_request(RequestError::Refused(Error::new(
        ErrorKind::Internal,
        "no power button",
    )));
    stub.never_end();
    let dir = instance_in(&fx, "foo", home);
    let socket = home.join("machine.sock");
    std::fs::write(&socket, b"x").unwrap();
    let machine = dead_machine(vec![socket.clone()]);
    record_machine(&dir, &machine);

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&TO_THE_END)
        .expect_err("the shutdown fails");

    assert!(error.message().contains("no power button"), "{error}");
    assert_eq!(dir.record().unwrap().machine, Some(launched(machine)));
    assert!(socket.exists());
}

#[skuld::test]
fn stop_with_kill_kills_a_machine_that_cannot_be_asked_to_shut_down(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    stub.fail_request(RequestError::Refused(Error::new(ErrorKind::Io, "no power button")));
    stub.never_end();
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&StopOptions {
            kill: true,
            ..StopOptions::default()
        })
        .expect_err("the shutdown fails");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("no power button"), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(stub.calls(), ["attach", "request_shutdown", "await_end", "kill"]);
    assert!(dir.record().unwrap().machine.is_none());
}

#[skuld::test]
fn stop_whose_kill_fails_names_both_failures_and_keeps_the_record(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    stub.never_end();
    stub.fail(&["kill"]);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&StopOptions {
            kill: true,
            ..StopOptions::default()
        })
        .expect_err("the kill fails");

    assert_eq!(error.kind(), ErrorKind::Io, "the VM may still run: {error}");
    assert!(error.message().contains("refuses to kill"), "{error}");
    assert!(error.message().contains("did not power off within 30s"), "{error}");
    assert!(dir.record().unwrap().machine.is_some());
}

#[skuld::test]
fn stop_when_the_backend_cannot_look_keeps_the_record(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Fails(ErrorKind::Io));
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .stop(&TO_THE_END)
        .expect_err("the machine cannot be looked for");

    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(stub.calls(), ["attach"], "nothing is shut down blind");
    assert!(dir.record().unwrap().machine.is_some());
}

#[skuld::test]
fn stop_and_remove_of_an_unreadable_process_record_say_so_on_their_own(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    let dir = instance_in(&fx, "foo", home);
    let mut machine = dead_machine(Vec::new());
    machine.process.version = cosca::identity::RECORD_VERSION + 1;
    record_machine(&dir, &machine);
    let foo = Instance::open_in(&fx.engine, "foo").unwrap();

    for error in [
        foo.stop(&TO_THE_END)
            .expect_err("a record that cannot be read is not a stopped VM"),
        foo.remove().expect_err("nor is it a VM that is safe to remove"),
    ] {
        assert_eq!(error.kind(), ErrorKind::ProcessRecord, "{error}");
        let text = error.message();
        assert!(
            text.starts_with("the VM's process record has a format this devvm does not read ("),
            "{text}"
        );
        assert!(
            text.ends_with(&format!(
                "; stop the VM by hand if it still runs, then clear the `machine` field in {}",
                dir.path().join("record.json").display()
            )),
            "{text}"
        );
    }
    assert!(dir.record().unwrap().machine.is_some());
}

#[skuld::test]
fn start_asks_the_backend_whether_the_recorded_machine_runs(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .start()
        .expect("a machine the backend finds is a running one");

    assert_eq!(stub.calls(), ["attach"]);
    assert_eq!(fx.fake.launches(), 0);
}

/// A `kind` instance `foo` under `home/<kind>` whose recorded machine the stub that runs `kind` guests, in a [`routed`]
/// table, finds running.
fn found_by_the_backend_of(home: &Path, kind: GuestKind) -> (EngineFixture, Arc<StubBackend>) {
    let home = &home.join(kind.as_str());
    std::fs::create_dir_all(home).unwrap();
    let (fx, stub, _) = stub_fixture_over(home, Attach::Running, |stub| routed(kind, stub));
    let dir = guest_instance_in(&fx, kind, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));
    (fx, stub)
}

#[skuld::test]
fn stop_shuts_the_machine_down_through_the_backend_of_its_guest_kind(#[fixture(unicode_home)] home: &Path) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let (fx, stub) = found_by_the_backend_of(home, kind);

        Instance::open_in(&fx.engine, "foo").unwrap().stop(&TO_THE_END).unwrap();

        assert_eq!(
            stub.calls(),
            ["attach", "request_shutdown", "await_end"],
            "{}",
            kind.as_str()
        );
    }
}

#[skuld::test]
fn remove_kills_the_machine_through_the_backend_of_its_guest_kind(#[fixture(unicode_home)] home: &Path) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let (fx, stub) = found_by_the_backend_of(home, kind);

        Instance::open_in(&fx.engine, "foo").unwrap().remove().unwrap();

        assert_eq!(stub.calls(), ["attach", "kill"], "{}", kind.as_str());
    }
}

#[skuld::test]
fn start_asks_the_backend_of_the_instances_guest_kind(#[fixture(unicode_home)] home: &Path) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let (fx, stub) = found_by_the_backend_of(home, kind);

        Instance::open_in(&fx.engine, "foo")
            .unwrap()
            .start()
            .expect("a machine the backend finds is a running one");

        assert_eq!(stub.calls(), ["attach"], "{}", kind.as_str());
    }
}

#[skuld::test]
fn start_when_the_backend_cannot_look_fails_and_launches_nothing(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, _) = stub_fixture(home, Attach::Fails(ErrorKind::Io));
    let dir = instance_in(&fx, "foo", home);
    record_machine(&dir, &dead_machine(Vec::new()));

    let error = Instance::open_in(&fx.engine, "foo")
        .unwrap()
        .start()
        .expect_err("the machine cannot be looked for");

    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(fx.fake.launches(), 0);
}

#[skuld::test]
fn start_where_no_backend_runs_the_guest_is_not_supported(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    instance_in(&fx, "foo", home);
    let engine = engine_over(
        &fx,
        &TestHost,
        no_backends(),
        std::sync::Arc::new(MemoryProgress::default()),
    );

    let error = Instance::open_in(&engine, "foo")
        .unwrap()
        .start()
        .expect_err("there is no backend to launch with");

    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(
        error.message().contains("linux guests cannot run on"),
        "{}",
        error.message()
    );
}

#[skuld::test]
fn start_on_a_host_without_a_hypervisor_is_unavailable_and_launches_nothing(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, std::sync::Arc::new(MemoryProgress::default()));
    let dir = instance_in(&fx, "foo", home);
    let engine = engine_over(
        &fx,
        &NoAccelHost,
        as_qemu(fx.fake.clone()),
        std::sync::Arc::new(MemoryProgress::default()),
    );

    let error = Instance::open_in(&engine, "foo")
        .unwrap()
        .start()
        .expect_err("this host cannot run a VM");

    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(error.message(), NO_ACCELERATOR);
    assert_eq!(fx.fake.launches(), 0);
    assert!(dir.record().unwrap().machine.is_none());
    assert!(dir.try_op_exclusive().unwrap().is_some(), "the op lock is released");
}

// Helper processes ====================================================================================================

/// Parks the launch of `fake-cli-start` at one step: prints the machine's record and waits for stdin to close, which
/// only the test killing the process does.
struct ParkAt(LaunchStep);

impl LaunchHooks for ParkAt {
    fn reached(&self, step: LaunchStep, machine: &MachineRecord) {
        if step == self.0 {
            park(machine);
        }
    }
}

/// Prints `parked <machine record>` and blocks until stdin closes, which only a test killing the process does.
fn park(machine: &MachineRecord) {
    let mut stdout = std::io::stdout();
    writeln!(stdout, "parked {}", serde_json::to_string(machine).unwrap())
        .and_then(|()| stdout.flush())
        .unwrap();
    let mut sink = Vec::new();
    std::io::stdin().read_to_end(&mut sink).unwrap();
}

pub(crate) fn step_name(step: LaunchStep) -> &'static str {
    match step {
        LaunchStep::Spawned => "spawned",
        LaunchStep::Recorded => "recorded",
        LaunchStep::Resumed => "resumed",
        LaunchStep::Answered => "answered",
    }
}

fn step_named(name: &str) -> Option<LaunchStep> {
    [
        LaunchStep::Spawned,
        LaunchStep::Recorded,
        LaunchStep::Resumed,
        LaunchStep::Answered,
    ]
    .into_iter()
    .find(|step| step_name(*step) == name)
}

/// The engine of a helper process: the fake backend over the state under `home`, its machines served by an SSH server
/// of the process.
pub(crate) fn helper_engine(home: &Path, hooks: Arc<dyn LaunchHooks>) -> Arc<Engine> {
    // The guests keep the server, which lives as long as the engine.
    let server = Arc::new(TestSshd::awaiting_keys());
    Engine::with_parts(EngineParts {
        dirs: Dirs::under(home),
        host: &TestHost,
        backends: as_qemu(Arc::new(FakeBackend::new(&TestHost).with_ssh_endpoint(server.addr()))),
        guests: Arc::new(ServedGuests::new(server)),
        clock: Arc::new(crate::store::layers::SystemClock),
        progress: stderr_progress(),
        hooks,
        boot_bound: crate::engine::DEFAULT_BOOT_BOUND,
    })
}

/// Helper `fake-cli-start <home> <name> [step]`: starts the instance and prints `started <machine record>`; with a
/// step it parks there instead (see [`ParkAt`]).
pub(crate) fn fake_cli_start(args: &[String]) {
    let hooks: Arc<dyn LaunchHooks> = match args.get(2) {
        Some(step) => Arc::new(ParkAt(
            step_named(step).unwrap_or_else(|| panic!("no launch step called {step}")),
        )),
        None => Arc::new(crate::engine::NoHooks),
    };
    let engine = helper_engine(Path::new(&args[0]), hooks);
    let instance = Instance::open_in(&engine, &args[1]).expect("the instance exists");
    instance.start().expect("the instance should start");
    let machine = instance
        .dir()
        .record()
        .unwrap()
        .machine
        .expect("a started instance names its machine");
    println!("started {}", serde_json::to_string(&machine).unwrap());
}

/// Helper `fake-cli-run <home>`: starts an owned VM that dies with this process, prints `running <name> <machine
/// record>` and blocks until stdin closes (that is, until the test kills it).
pub(crate) fn fake_cli_run(args: &[String]) {
    let engine = helper_engine(Path::new(&args[0]), Arc::new(crate::engine::NoHooks));
    let vm = image_of(&engine)
        .start(&StartOptions::default())
        .expect("the VM should start");
    let machine = vm
        .instance()
        .dir()
        .record()
        .unwrap()
        .machine
        .expect("a started VM names its machine");
    println!("running {} {}", vm.name(), serde_json::to_string(&machine).unwrap());
    let mut sink = Vec::new();
    std::io::stdin().read_to_end(&mut sink).unwrap();
}

const UP_NAME: &str = "fake-up";

/// The machine the record in the instance directory `dir` names, read without any lock.
fn recorded_machine(dir: &Path) -> MachineRecord {
    match InstanceRecord::read(dir).unwrap() {
        RecordRead::Valid(record) => record.machine.expect("a started VM names its machine").machine,
        _ => panic!("the record in {} should be valid", dir.display()),
    }
}

/// Helper `fake-cli-up <home> [step]`: `up` over the fake backend. An owned VM that outlives its owner, then the
/// handover. With a step (`spawned`, `recorded`, `resumed`, or `disarmed`, which is after the containment is disarmed
/// and before the owner marker is flipped) it parks there. Otherwise it reads the VM's own report (on Windows, the VM
/// must be out of its kill-on-close job) and prints `up <name> <machine record>`.
pub(crate) fn fake_cli_up(args: &[String]) {
    let step = args.get(1).map(String::as_str);
    let hooks: Arc<dyn LaunchHooks> = match step.and_then(step_named) {
        Some(step) => Arc::new(ParkAt(step)),
        None => Arc::new(crate::engine::NoHooks),
    };
    let home = Path::new(&args[0]);
    let engine = helper_engine(home, hooks);
    let instance_path = Dirs::under(home).instances().join(UP_NAME);
    let instance = image_of(&engine)
        .up_with(UP_NAME, &StartOptions::default(), &mut || {
            if step == Some("disarmed") {
                park(&recorded_machine(&instance_path));
            }
        })
        .expect("the VM should come up");
    let machine = recorded_machine(instance.dir().path());

    let process = VmProcess::attach(&machine.process).unwrap().expect("the VM runs");
    let report = connect_when_up(&process, started_port(instance.dir().path()));
    // A host without jobs reports `kill-on-close=n/a`.
    assert!(
        !report.contains("kill-on-close=true"),
        "the VM is still contained: {report}"
    );
    println!("up {} {}", instance.name(), serde_json::to_string(&machine).unwrap());
}
