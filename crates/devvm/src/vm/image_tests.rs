use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::SystemTime;

use super::keep_serial_log;
use crate::access::keys::InstanceKeys;
use crate::access::{Keepalive, SshSession, VmExit, runtime};
use crate::backend::table::table_tests::as_qemu;
use crate::backend::{Backend, Machine};
use crate::engine::engine_tests::{
    EngineFixture, dead_machine, engine_fixture, engine_fixture_for, image_for, image_of, image_with, is_there,
    record_machine, running_machine, stub_fixture, write_conf,
};
use crate::engine::keys::{ensure_keys, read_target};
use crate::engine::{DEFAULT_BOOT_BOUND, Engine, EngineParts, NoHooks};
use crate::instance::expiry::expiry_tests::running_expiring;
use crate::instance::record::{MarkerRead, Owner, RECORD_FILE, read_marker};
use crate::recipe::Resources;
use crate::store::layers::layers_tests::{days, names, t0};
use crate::store::layers::{Clock, SystemClock};
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::stub_backend::{Attach, StubBackend};
use crate::vm::ops::ops_tests::{Tell, running_instance, short_bound_instance};
use crate::vm::{Guest, Handle, ops};
use crate::{
    Command, Dirs, Error, ErrorKind, GuestKind, Image, Instance, InstanceState, ListFilter, StartOptions, Vm,
    availability,
};
use secrecy::ExposeSecret;
use skuld::env;

fn memory() -> Arc<MemoryProgress> {
    Arc::new(MemoryProgress::default())
}

#[skuld::test]
fn image_create_leaves_a_stopped_ownerless_instance(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let image = image_of(&fx.engine);
    let opts = StartOptions {
        cpus: Some(3),
        memory: Some(1 << 30),
        ..StartOptions::default()
    };

    let instance = image.create("Foo", &opts).unwrap();

    assert_eq!(instance.name(), "foo");
    assert_eq!(fx.fake.launches(), 0, "create does not start");
    let infos = fx.engine.list(ListFilter::All).unwrap();
    assert_eq!(infos.len(), 1);
    assert!(infos[0].ownerless, "an instance made by create stays until rm");
    assert_eq!(infos[0].state, InstanceState::Stopped);
    let record = instance.dir().record().unwrap();
    assert_eq!((record.cpus, record.memory), (3, 1 << 30));
    assert_eq!(record.created_from, std::env::current_dir().unwrap());
    assert!(record.machine.is_none());
    assert_eq!(
        image.create("foo", &opts).err().unwrap().kind(),
        ErrorKind::AlreadyExists
    );
}

#[skuld::test]
fn image_create_makes_the_disk_through_the_backend_of_the_images_guest_kind(#[fixture(unicode_home)] home: &Path) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let home = &home.join(kind.as_str());
        std::fs::create_dir_all(home).unwrap();
        let fx = engine_fixture_for(home, kind);

        image_for(&fx.engine, kind, Resources::default())
            .create("foo", &StartOptions::default())
            .unwrap();

        assert_eq!(fx.fake.disk_sizes().len(), 1, "{}", kind.as_str());
    }
}

#[skuld::test]
fn up_with_an_invalid_name_creates_nothing_and_launches_nothing(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());

    for text in ["../x", "con", "a*", ""] {
        let error = image_of(&fx.engine).up(text, &StartOptions::default()).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidName, "{text:?}");
    }

    assert_eq!(fx.fake.launches(), 0);
    assert!(names(&fx.env.dirs.instances()).is_empty());
}

/// A recipe without `resources.disk` reaches the storage as no size, so the storage picks the default; a recipe with
/// one reaches it as that size.
#[skuld::test]
fn image_create_hands_the_storage_the_recipes_disk_size_or_none(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());

    for (name, disk) in [("unset", None), ("set", Some(20 << 30))] {
        let resources = Resources {
            disk,
            ..Resources::default()
        };
        image_with(&fx.engine, resources)
            .create(name, &StartOptions::default())
            .unwrap();
    }

    assert_eq!(fx.fake.disk_sizes(), [None, Some(20 << 30)]);
}

#[skuld::test]
fn a_bad_instance_name_is_rejected_before_anything_is_created(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let image = image_of(&fx.engine);

    for text in ["../x", "con", ""] {
        let error = image.create(text, &StartOptions::default()).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidName, "{text:?}");
    }
    assert!(!fx.env.dirs.state.exists());
}

#[skuld::test]
fn image_vm_and_instance_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Image>();
    assert_send_sync::<Vm>();
    assert_send_sync::<Instance>();
}

#[skuld::test]
fn availability_of_an_engine_that_cannot_be_built_says_why(
    #[fixture(env)] env: &skuld::EnvGuard,
    #[fixture(unicode_home)] home: &Path,
) {
    for (variable, directory) in Dirs::env_under(home) {
        env.set(variable, directory.to_str().unwrap());
    }
    std::fs::create_dir_all(home.join("config").join("devvm")).unwrap();
    let file = home.join("config").join("devvm").join("config.yaml");
    std::fs::write(&file, "qemu: [not, a, mapping]").unwrap();

    let unavailable = availability().expect_err("an unreadable config.yaml means no engine");

    assert!(
        unavailable.missing.contains(&file.display().to_string()),
        "{unavailable}"
    );
}

/// A `Vm` that owns a new instance on the stub backend's fixture and holds a machine the stub found.
fn vm_with_machine(fx: &EngineFixture, machine: Option<Box<dyn Machine>>) -> Vm {
    let image = image_of(&fx.engine);
    let owned = image.create_owned(None, &StartOptions::default()).unwrap();
    Vm {
        instance: Some(Instance {
            engine: fx.engine.clone(),
            handle: Handle::Owned(owned),
        }),
        machine: Mutex::new(machine),
        session: Mutex::new(None),
        kept: Mutex::new(None),
    }
}

fn stub_machine(stub: &StubBackend) -> Box<dyn Machine> {
    stub.attach(&dead_machine(Vec::new())).unwrap()
}

#[skuld::test]
fn a_vm_without_a_machine_cannot_be_handed_over(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, _) = stub_fixture(home, Attach::Running);
    let vm = vm_with_machine(&fx, None);

    let error = vm.hand_over(&mut || {}).err().expect("nothing to hand over");

    assert_eq!(error.kind(), ErrorKind::Internal);
    assert!(error.message().contains("no machine"), "{}", error.message());
    assert!(
        names(&fx.env.dirs.instances()).is_empty(),
        "the refused handover leaves the drop to remove the instance"
    );
}

#[skuld::test]
fn a_vm_whose_instance_is_not_owned_cannot_be_handed_over(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let instance = image_of(&fx.engine).create("foo", &StartOptions::default()).unwrap();
    let vm = Vm {
        instance: Some(instance),
        machine: Mutex::new(Some(stub_machine(&stub))),
        session: Mutex::new(None),
        kept: Mutex::new(None),
    };

    let error = vm
        .hand_over(&mut || {})
        .err()
        .expect("an opened instance has no owner to hand over");

    assert_eq!(error.kind(), ErrorKind::Internal);
    assert!(error.message().contains("not owned"), "{}", error.message());
    assert_eq!(
        stub.calls(),
        ["attach"],
        "the machine of an instance not owned is not killed"
    );
    assert_eq!(
        names(&fx.env.dirs.instances()),
        ["foo"],
        "the instance not owned is not destroyed"
    );
}

#[skuld::test]
fn a_handover_runs_its_callback_before_the_owner_marker_is_flipped(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let vm = vm_with_machine(&fx, Some(stub_machine(&stub)));
    let path = vm.instance().dir().path().to_path_buf();
    let mut owner_at_callback = None;

    let instance = vm
        .hand_over(&mut || {
            owner_at_callback = Some(match read_marker(&path).unwrap() {
                MarkerRead::Valid(marker) => marker.owner,
                _ => panic!("owner.json should be valid"),
            });
        })
        .unwrap();

    assert_eq!(
        owner_at_callback,
        Some(Owner::Process),
        "the VM is released while the process still owns it"
    );
    assert!(matches!(instance.dir().marker().unwrap(), MarkerRead::Valid(m) if m.owner == Owner::None));
}

#[skuld::test]
fn dropping_a_vm_whose_machine_cannot_be_killed_leaves_the_instance_and_says_so(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, progress) = stub_fixture(home, Attach::Running);
    stub.fail_stops();
    let vm = vm_with_machine(&fx, Some(stub_machine(&stub)));
    let name = vm.name().to_owned();

    drop(vm);

    assert_eq!(stub.calls(), ["attach", "kill"]);
    assert_eq!(
        names(&fx.env.dirs.instances()),
        std::slice::from_ref(&name),
        "a VM that may run keeps its instance"
    );
    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m.contains(&name) && m.contains("could not be killed")),
        "{messages:?}"
    );
}

#[skuld::test]
fn dropping_a_vm_removes_its_ssh_config_entry_and_leaves_the_others(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let vm = vm_with_machine(&fx, Some(stub_machine(&stub)));
    let own = write_conf(&fx.engine, home, vm.name());
    let other = write_conf(&fx.engine, home, "other");

    drop(vm);

    assert!(names(&fx.env.dirs.instances()).is_empty());
    assert!(!is_there(&own));
    assert!(is_there(&other), "another instance keeps its entry");
}

#[skuld::test]
fn a_vm_whose_reboot_failed_connects_again_for_its_next_operation_and_keeps_that_session(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    fx.guests.stale_boot_reads(usize::MAX);
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    vm.reboot().expect_err("the guest never leaves its old boot");
    let before = fx.server.connections();

    let output = vm.run(&Command::new(["echo", "after"])).unwrap();
    vm.run(&Command::new(["echo", "again"])).unwrap();

    assert_eq!(output.stdout, b"after\n");
    assert_eq!(
        fx.server.connections() - before,
        1,
        "the failed reboot dropped the session; one connection serves the operations after it"
    );
}

/// A new connection to `instance`, as a started `Vm` holds.
fn reached(instance: &Instance) -> SshSession {
    let dir = instance.dir();
    let record = dir.record().unwrap();
    ops::reach(&instance.engine, dir, &record, &dir.op_shared().unwrap())
        .unwrap()
        .1
}

/// A `Vm` over `instance` with `session` as its connection.
fn vm_over(session: SshSession, instance: Instance) -> Vm {
    Vm {
        instance: Some(instance),
        machine: Mutex::new(None),
        session: Mutex::new(Some(session)),
        kept: Mutex::new(None),
    }
}

#[skuld::test]
fn a_vm_whose_session_died_connects_again_for_its_next_operation(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let session = reached(&instance);
    let vm = vm_over(session.clone(), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    fx.server.drop_connections();
    while session.is_alive() {
        std::thread::yield_now();
    }
    let before = fx.server.connections();

    let output = vm.run(&Command::new(["echo", "after"])).unwrap();

    assert_eq!(output.stdout, b"after\n");
    assert_eq!(fx.server.connections() - before, 1);
}

#[skuld::test]
fn a_vm_whose_cached_session_cannot_open_a_channel_connects_again_and_runs_the_command_once(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    // The connection looks alive to the client, as one that ended unseen does; the server takes no new channel on it.
    fx.server.refuse_channel_opens(1);
    let before = fx.server.connections();

    let output = vm.run(&Command::new(["echo", "after"])).unwrap();

    assert_eq!(output.stdout, b"after\n");
    assert_eq!(fx.server.connections() - before, 1);
    let sent = fx.server.commands().iter().filter(|c| c.contains("after")).count();
    assert_eq!(sent, 1, "the command was sent once");
}

#[skuld::test]
fn a_vm_whose_cached_session_cannot_open_a_channel_connects_again_for_an_sftp_session(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    fx.server.refuse_channel_opens(1);
    let before = fx.server.connections();

    let home = vm.with_sftp(|sftp| sftp.home());

    assert!(home.is_ok(), "the SFTP subsystem opened on a new connection: {home:?}");
    assert_eq!(fx.server.connections() - before, 1);
}

#[skuld::test]
fn a_vm_whose_cached_session_cannot_open_a_channel_connects_again_for_run_to(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    fx.server.refuse_channel_opens(1);
    let before = fx.server.connections();
    let mut out = Vec::new();

    vm.run_to(&Command::new(["echo", "after"]), &mut out, &mut Vec::new())
        .unwrap();

    assert_eq!(out, b"after\n");
    assert_eq!(fx.server.connections() - before, 1);
    let sent = fx.server.commands().iter().filter(|c| c.contains("after")).count();
    assert_eq!(sent, 1, "the command was sent once");
}

#[skuld::test]
fn a_vm_whose_cached_session_cannot_open_a_channel_connects_again_for_copy_in_and_copy_out(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    let up = home.join("up.txt");
    std::fs::write(&up, "going up").unwrap();
    let down = home.join("down.txt");

    fx.server.refuse_channel_opens(1);
    let before = fx.server.connections();
    vm.copy_in(&up, "/up.txt").unwrap();
    assert_eq!(fx.server.connections() - before, 1, "copy_in");

    fx.server.refuse_channel_opens(1);
    let before = fx.server.connections();
    vm.copy_out("/up.txt", &down).unwrap();
    assert_eq!(fx.server.connections() - before, 1, "copy_out");

    assert_eq!(std::fs::read(fx.server.root().join("up.txt")).unwrap(), b"going up");
    assert_eq!(std::fs::read(&down).unwrap(), b"going up");
}

#[skuld::test]
fn a_failed_reconnect_returns_its_own_error_with_the_first_failure_named(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    fx.server.refuse_channel_opens(1);
    // The machine is gone from the record, so a new connection cannot be made.
    let dir = vm.instance().dir();
    dir.update(&dir.op_exclusive().unwrap(), &mut |record| record.machine = None)
        .unwrap();

    let error = vm.run(&Command::new(["echo", "after"])).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "the reconnect's kind: {error}");
    assert!(error.message().contains("is not running"), "{error}");
    assert!(error.message().contains("channel could not be opened"), "{error}");
    assert!(
        error.serial_log().is_some(),
        "the first failure's serial log stays: {error}"
    );
    assert_eq!(error.message().matches("serial log").count(), 1, "{error}");
}

#[skuld::test]
fn a_reconnect_that_finds_another_host_key_returns_host_key_with_the_first_failure_named(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let keys = {
        let dir = instance.dir();
        ensure_keys(dir, &dir.op_exclusive().unwrap(), &TestHost, &mut |_| {}).unwrap()
    };
    let vm = vm_over(reached(&instance), instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    fx.server.refuse_channel_opens(1);
    // The guest presents another host key from the next connection on; the cached connection is unaffected.
    let other = InstanceKeys::generate().unwrap();
    fx.server
        .install(&keys.client_public, other.host_private.expose_secret());

    let error = vm.run(&Command::new(["echo", "after"])).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::HostKey, "{error}");
    assert!(error.message().contains("channel could not be opened"), "{error}");
}

#[skuld::test]
fn each_operation_that_failed_on_the_same_stale_session_makes_its_own_new_connection(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    let op = vm.instance().dir().op_shared().unwrap();
    let before = fx.server.connections();

    vm.reconnect(&op).unwrap();
    vm.reconnect(&op).unwrap();

    // A server may limit the sessions of one connection, so a connection is not shared by what failed on another.
    assert_eq!(fx.server.connections() - before, 2);
    assert!(vm.session.lock().unwrap().as_ref().is_some_and(|s| s.is_alive()));
}

#[skuld::test]
fn a_failed_reconnect_leaves_no_cached_session(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    let op = vm.instance().dir().op_shared().unwrap();
    let dir = vm.instance().dir();
    // A record that cannot be read: the reconnect fails before a connection is tried.
    let file = dir.path().join(RECORD_FILE);
    let record = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"not json").unwrap();

    let failed = vm.reconnect(&op);

    std::fs::write(&file, record).unwrap();
    assert!(failed.is_err(), "the record is unreadable");
    assert!(vm.session.lock().unwrap().is_none());
}

#[skuld::test]
fn a_command_whose_connection_was_lost_after_it_was_sent_is_not_run_again(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);
    let before = fx.server.connections();

    let error = vm.run(&Command::new(["drop-connection"])).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert_eq!(
        fx.server.connections() - before,
        0,
        "no new connection for a sent command"
    );
    let sent = fx
        .server
        .commands()
        .iter()
        .filter(|c| c.contains("drop-connection"))
        .count();
    assert_eq!(sent, 1, "the command was sent once");
}

/// A new connection to `instance` whose VM watcher ends with the verdict `unwatched` once `end` is sent to.
fn session_with_a_watcher_to_end(instance: &Instance) -> (SshSession, mpsc::Sender<crate::Result<()>>, VmExit) {
    let (end, ended) = mpsc::channel::<crate::Result<()>>();
    let exit = VmExit::when(move || ended.recv().unwrap_or(Ok(()))).unwrap();
    let dir = instance.dir();
    let running = read_target(&instance.engine, dir, &dir.op_shared().unwrap()).unwrap();
    let session = SshSession::connect(
        &running.target,
        Keepalive::STANDARD,
        exit.clone(),
        None,
        instance.engine.progress().as_ref(),
    )
    .unwrap();
    (session, end, exit)
}

#[skuld::test]
fn a_vm_whose_sessions_watcher_went_unwatched_connects_again_for_its_next_operation(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let (session, end, exit) = session_with_a_watcher_to_end(&instance);
    let vm = vm_over(session, instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    end.send(Err(Error::new(ErrorKind::Io, "the VM process cannot be waited on")))
        .unwrap();
    runtime::wait(exit.gone());
    let before = fx.server.connections();

    let output = vm.run(&Command::new(["echo", "after"])).unwrap();

    assert_eq!(output.stdout, b"after\n");
    assert_eq!(fx.server.connections() - before, 1);
}

#[skuld::test]
fn after_a_reboot_a_vm_serves_its_operations_on_the_session_that_found_the_new_boot_ready(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let (old, end, exit) = session_with_a_watcher_to_end(&instance);
    let vm = vm_over(old, instance);
    vm.run(&Command::new(["echo", "before"])).unwrap();
    vm.reboot().unwrap();
    // The session to the old boot is unusable from here on; if the Vm still held it, the next operation would connect.
    end.send(Err(Error::new(ErrorKind::Io, "the old boot is gone")))
        .unwrap();
    runtime::wait(exit.gone());
    let before = fx.server.connections();

    vm.run(&Command::new(["echo", "after"])).unwrap();
    vm.run(&Command::new(["echo", "again"])).unwrap();

    assert_eq!(
        fx.server.connections() - before,
        0,
        "the session the reboot returned serves the operations after it"
    );
}

#[skuld::test]
fn with_sftp_holds_the_shared_op_lock_for_as_long_as_the_closure_runs(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = short_bound_instance(&fx, home);
    let vm = vm_over(reached(&instance), instance);

    let held = vm
        .with_sftp(|_| Ok(vm.instance().dir().try_op_exclusive()?.is_none()))
        .unwrap();

    assert!(held, "stop, remove and reboot could end the machine under the closure");
    assert!(
        vm.instance().dir().try_op_exclusive().unwrap().is_some(),
        "the op lock is released after it"
    );
}

/// One warning per operation, none repeated within one: for a `Vm` whose cached session serves `run` and `run_to`
/// without reaching the guest again, and for `reboot`, which does.
#[skuld::test]
fn a_vm_warns_once_per_operation_whether_or_not_its_session_is_cached(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let progress = memory();
    let instance = running_expiring(&fx, home, t0() + days(20), t0() + days(30), progress.clone());
    let vm = vm_over(reached(&instance), instance);
    let cmd = Command::new(["echo", "x"]);
    assert!(progress.messages().is_empty(), "{:?}", progress.messages());

    vm.run(&cmd).unwrap();
    assert_eq!(progress.warnings().len(), 1, "run: {:?}", progress.warnings());
    vm.run(&cmd).unwrap();
    assert_eq!(progress.warnings().len(), 2, "run again: {:?}", progress.warnings());
    vm.run_to(&cmd, &mut Vec::new(), &mut Vec::new()).unwrap();
    assert_eq!(progress.warnings().len(), 3, "run_to: {:?}", progress.warnings());
    vm.reboot().unwrap();
    assert_eq!(progress.warnings().len(), 4, "reboot: {:?}", progress.warnings());
    for message in progress.warnings() {
        assert_eq!(message, "instance foo: the guest expired on 2027-02-04 (UTC)");
    }
}

/// The same for an `Instance`, which connects for every operation.
#[skuld::test]
fn an_instance_warns_once_per_operation_that_reaches_the_guest(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let progress = memory();
    let instance = running_expiring(&fx, home, t0() + days(20), t0() + days(30), progress.clone());
    let cmd = Command::new(["echo", "x"]);

    instance.run(&cmd).unwrap();
    assert_eq!(progress.warnings().len(), 1, "run: {:?}", progress.warnings());
    instance.run_to(&cmd, &mut Vec::new(), &mut Vec::new()).unwrap();
    assert_eq!(progress.warnings().len(), 2, "run_to: {:?}", progress.warnings());
    instance.ssh_config().unwrap();
    assert_eq!(progress.warnings().len(), 3, "ssh_config: {:?}", progress.warnings());
    instance.reboot().unwrap();
    assert_eq!(progress.warnings().len(), 4, "reboot: {:?}", progress.warnings());
}

// A failed VM keeps its serial log ====================================================================================

/// `error` through `keep_serial_log` for the log `serial`, kept in `logs`; the warnings it told are in `warned`.
fn kept(logs: &Path, serial: &Path, error: Error, warned: &mut Vec<String>) -> Error {
    keep_serial_log(
        logs,
        &SystemClock,
        serial,
        &mut None,
        &mut |warning| warned.push(warning.to_owned()),
        error,
    )
}

fn serial_in(home: &Path, text: &str) -> std::path::PathBuf {
    let serial = home.join("instance").join("serial.log");
    std::fs::create_dir_all(serial.parent().unwrap()).unwrap();
    std::fs::write(&serial, text).unwrap();
    serial
}

fn files_in(dir: &Path) -> Vec<std::path::PathBuf> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(e) => {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
            Vec::new()
        }
    }
}

#[skuld::test]
fn an_error_about_the_serial_log_names_a_kept_copy_that_survives_the_instance(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\nlogin:\n");
    let logs = home.join("logs");
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited")
        .with_source(std::io::Error::other("cause"))
        .with_serial_log(&serial);

    let error = kept(&logs, &serial, error, &mut Vec::new());
    std::fs::remove_dir_all(serial.parent().unwrap()).unwrap();

    let copy = error.serial_log().expect("the error names the copy").to_owned();
    assert_ne!(copy, serial);
    assert_eq!(copy.parent(), Some(logs.as_path()));
    assert!(copy.to_str().unwrap().ends_with(".serial.log"), "{}", copy.display());
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "boot\nlogin:\n");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert!(std::error::Error::source(&error).is_some(), "the source stays");
}

#[skuld::test]
fn the_error_ends_with_the_end_of_the_serial_log_and_names_the_kept_copy(#[fixture(unicode_home)] home: &Path) {
    let lines: Vec<String> = (1..=45).map(|n| format!("line {n}")).collect();
    let serial = serial_in(home, &lines.join("\n"));
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited").with_serial_log(&serial);

    let error = kept(&home.join("logs"), &serial, error, &mut Vec::new());

    let tail: Vec<String> = (26..=45).map(|n| format!("line {n}")).collect();
    assert!(error.message().starts_with("the VM process exited"), "{error}");
    assert!(error.message().contains(&tail.join("\n")), "{error}");
    assert!(!error.message().contains("line 25\n"), "{error}");
    assert!(error.message().ends_with("line 45"), "{error}");
    assert_ne!(error.serial_log(), Some(serial.as_path()), "the error names the copy");
    assert!(error.serial_log().unwrap().exists());
}

#[skuld::test]
fn an_error_about_another_file_is_untouched_and_makes_no_file(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, vm) = probed_vm(home);
    let serial = vm.instance().dir().serial_log();
    std::fs::write(&serial, "boot\n").unwrap();
    let op = vm.instance().dir().op_shared().unwrap();
    let kept = |error: Error| vm.kept(&op, Err::<(), _>(error)).unwrap_err();
    let logs = fx.env.dirs.logs();
    let other = home.join("other.log");
    let about_another = Error::new(ErrorKind::ConnectionLost, "lost").with_serial_log(&other);

    let after = kept(about_another.clone());

    assert_eq!(after.serial_log(), Some(other.as_path()));
    assert_eq!(after.message(), about_another.message());
    assert_eq!(kept(Error::new(ErrorKind::Io, "no log")).message(), "no log");
    assert!(files_in(&logs).is_empty(), "{:?}", files_in(&logs));

    // An error that already names a kept copy is another file's: a second pass keeps nothing more.
    let first = kept(Error::new(ErrorKind::Io, "lost").with_serial_log(&serial));
    let again = kept(first.clone());
    assert_eq!(again.message(), first.message());
    assert_eq!(files_in(&logs).len(), 1, "{:?}", files_in(&logs));
}

#[skuld::test]
fn a_copy_that_fails_is_named_and_the_first_error_stays(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\nlogin:\n");
    // The logs directory is a file: nothing can be made in it.
    let logs = home.join("logs");
    std::fs::write(&logs, "not a directory").unwrap();
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited")
        .with_source(std::io::Error::other("cause"))
        .with_serial_log(&serial);

    let error = kept(&logs, &serial, error, &mut Vec::new());

    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert!(error.message().starts_with("the VM process exited; "), "{error}");
    assert!(error.message().contains("the serial log was not kept: "), "{error}");
    assert!(error.message().contains(&logs.display().to_string()), "{error}");
    assert!(error.message().ends_with("boot\nlogin:"), "{error}");
    assert_eq!(
        error.serial_log(),
        Some(serial.as_path()),
        "the log it could not keep is still named"
    );
    assert!(std::error::Error::source(&error).is_some(), "the source stays");
    assert_eq!(std::fs::read_to_string(&logs).unwrap(), "not a directory");
}

#[skuld::test]
fn a_serial_log_that_was_never_made_adds_nothing_to_the_error(#[fixture(unicode_home)] home: &Path) {
    let serial = home.join("instance").join("serial.log");
    let logs = home.join("logs");
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited").with_serial_log(&serial);
    let before = error.message().to_owned();

    let error = kept(&logs, &serial, error, &mut Vec::new());

    assert_eq!(error.message(), before);
    assert!(files_in(&logs).is_empty(), "{:?}", files_in(&logs));
}

#[skuld::test]
fn the_failures_of_a_vm_share_one_copy_that_grows_with_its_serial_log(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, vm) = probed_vm(home);
    let logs = fx.env.dirs.logs();
    let serial = vm.instance().dir().serial_log();
    let fail = || {
        vm.run(&Command::new(["close-no-status"]))
            .expect_err("the channel closes with no status")
    };
    std::fs::write(&serial, "boot\n").unwrap();

    let (first, second) = (fail(), fail());

    assert_eq!(text_of_copy(&fx, &first), "boot\n");
    assert_eq!(second.serial_log(), first.serial_log());
    assert_eq!(second.message(), first.message(), "the same tail");

    std::fs::write(&serial, "boot\nlogin:\n").unwrap();
    let third = fail();
    assert_eq!(third.serial_log(), first.serial_log());
    assert_eq!(text_of_copy(&fx, &third), "boot\nlogin:\n");
    assert!(third.message().ends_with("login:"), "{third}");
    assert_eq!(files_in(&logs).len(), 1, "{:?}", files_in(&logs));

    // A copy that was removed is made again.
    std::fs::remove_file(third.serial_log().unwrap()).unwrap();
    assert_eq!(text_of_copy(&fx, &fail()), "boot\nlogin:\n");
}

/// Each launch empties the serial log, and another command can stop and start the instance of a live `Vm`.
#[skuld::test]
fn each_launch_gets_a_copy_of_its_serial_log_whatever_the_logs_have_in_common(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, vm) = probed_vm(home);
    let dir = vm.instance().dir();
    let serial = dir.serial_log();
    let fail = || {
        vm.run(&Command::new(["close-no-status"]))
            .expect_err("the channel closes with no status")
    };
    std::fs::write(&serial, "firmware\n").unwrap();
    let first = fail();

    for log in ["firmware\n", "firmware\nlogin:\n", "other\n"] {
        let mut machine = dir.record().unwrap().machine.unwrap().machine;
        machine.process = dead_machine(Vec::new()).process;
        record_machine(dir, &machine);
        std::fs::write(&serial, log).unwrap();
        let error = fail();
        assert_eq!(text_of_copy(&fx, &error), log);
        assert_ne!(error.serial_log(), first.serial_log(), "{log:?}");
    }

    assert_eq!(text_of_copy(&fx, &first), "firmware\n", "the first launch's copy stays");
}

#[skuld::test]
fn a_copy_that_cannot_be_extended_is_replaced_by_a_new_one(#[fixture(unicode_home)] home: &Path) {
    let (fx, _, vm) = probed_vm(home);
    std::fs::write(vm.instance().dir().serial_log(), "boot\n").unwrap();
    let fail = || {
        vm.run(&Command::new(["close-no-status"]))
            .expect_err("the channel closes with no status")
    };
    let first = fail();
    let copy = first.serial_log().unwrap();
    // No open for writing succeeds on a directory, for any user.
    std::fs::remove_file(copy).unwrap();
    std::fs::create_dir(copy).unwrap();

    let second = fail();

    assert_ne!(second.serial_log(), first.serial_log());
    assert_eq!(text_of_copy(&fx, &second), "boot\n");
}

/// The system clock, which a copy is named by. Once the logs directory of `engine` exists, which a copy makes first, each
/// read notes whether another command could take the op lock of the instance `foo`.
pub(super) struct LockProbe {
    engine: Arc<Engine>,
    locked: Mutex<Vec<bool>>,
}

impl LockProbe {
    pub(super) fn new(engine: Arc<Engine>) -> Arc<LockProbe> {
        Arc::new(LockProbe {
            engine,
            locked: Mutex::default(),
        })
    }

    /// Fails unless a copy was made since the last call, with the op lock held all through.
    pub(super) fn assert_copied_under_the_lock(&self, what: &str) {
        let locked = std::mem::take(&mut *self.locked.lock().unwrap());
        assert!(!locked.is_empty(), "{what}: no copy was made");
        assert!(
            locked.iter().all(|&held| held),
            "{what}: the lock was free while the log was copied"
        );
    }
}

impl Clock for LockProbe {
    fn now(&self) -> SystemTime {
        if is_there(&self.engine.dirs().logs()) {
            let other = Instance::open_in(&self.engine, "foo").unwrap();
            let free = other.dir().try_op_exclusive().unwrap();
            self.locked.lock().unwrap().push(free.is_none());
        }
        SystemClock.now()
    }
}

/// A `Vm` over the running instance `foo`, whose machine is the stub's and whose errors name the instance's serial log;
/// the fixture its server belongs to, and the probe that is its engine's clock.
fn probed_vm(home: &Path) -> (EngineFixture, Arc<LockProbe>, Vm) {
    let (fx, probe, _, vm) = probed_vm_telling(home);
    (fx, probe, vm)
}

/// [`probed_vm`] with the progress it reports to.
fn probed_vm_telling(home: &Path) -> (EngineFixture, Arc<LockProbe>, Arc<MemoryProgress>, Vm) {
    let (fx, stub, progress) = stub_fixture(home, Attach::Running);
    let instance = running_instance(&fx, home);
    let mut machine = running_machine(home, fx.server.addr());
    machine.serial_log = instance.dir().serial_log();
    record_machine(instance.dir(), &machine);
    let probe = LockProbe::new(fx.engine.clone());
    let engine = Engine::with_parts(EngineParts {
        dirs: fx.env.dirs.clone(),
        host: &TestHost,
        backends: as_qemu(stub.clone()),
        guests: fx.guests.clone(),
        clock: probe.clone(),
        progress: progress.clone(),
        hooks: Arc::new(NoHooks),
        boot_bound: DEFAULT_BOOT_BOUND,
    });
    let instance = Instance::open_in(&engine, "foo").unwrap();
    let vm = vm_over(reached(&instance), instance);
    *vm.machine.lock().unwrap() = Some(stub.attach(&machine).unwrap());
    (fx, probe, progress, vm)
}

/// The text of the copy `error` names, which is in the logs directory of `fx`.
fn text_of_copy(fx: &EngineFixture, error: &Error) -> String {
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(copy.parent(), Some(fx.env.dirs.logs().as_path()), "{error}");
    std::fs::read_to_string(copy).unwrap()
}

#[skuld::test]
fn every_operation_of_a_vm_that_fails_keeps_its_serial_log_before_another_command_gets_the_instance(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, probe, vm) = probed_vm(home);
    fx.guests.shuts_down_by("exit 0");
    let serial = vm.instance().dir().serial_log();
    let file = home.join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let echo = Command::new(["echo", "hi"]);
    type Operation<'a> = &'a dyn Fn(&Vm) -> crate::Result<()>;
    let operations: [(&str, Operation); 7] = [
        ("run", &|vm| vm.run(&echo).map(drop)),
        ("run_to", &|vm| {
            vm.run_to(&echo, &mut std::io::sink(), &mut std::io::sink()).map(drop)
        }),
        ("copy_in", &|vm| vm.copy_in(&file, "/file.txt")),
        ("copy_out", &|vm| vm.copy_out("/file.txt", &home.join("back.txt"))),
        ("with_sftp", &|vm| vm.with_sftp(|sftp| sftp.home()).map(drop)),
        ("reboot", &|vm| vm.reboot()),
        ("shutdown", &|vm| vm.shutdown()),
    ];
    for (name, operation) in operations {
        let console = format!("the console at {name}\n");
        std::fs::write(&serial, &console).unwrap();
        // The connection lives and opens no channel, neither at once nor on a new connection.
        fx.server.refuse_channel_opens(2);

        let error = operation(&vm).expect_err(name);

        fx.server.refuse_channel_opens(0);
        assert_eq!(text_of_copy(&fx, &error), console, "{name}");
        probe.assert_copied_under_the_lock(name);
    }
}

#[skuld::test]
fn a_loss_reported_as_a_warning_names_a_kept_copy_of_the_serial_log(#[fixture(unicode_home)] home: &Path) {
    let (fx, probe, progress, vm) = probed_vm_telling(home);
    std::fs::write(vm.instance().dir().serial_log(), "boot\nlogin:\n").unwrap();
    let (session, end, _) = session_with_a_watcher_to_end(vm.instance());
    *vm.session.lock().unwrap() = Some(session);
    let (told, heard) = mpsc::channel();

    // The status arrives, then output, then the VM exits under the command: a loss after the status.
    let status = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            vm.run_to(
                &Command::new(["status-then-marker"]),
                &mut Tell(told),
                &mut std::io::sink(),
            )
        });
        assert_eq!(heard.recv().unwrap(), b"marker\n");
        end.send(Ok(())).unwrap();
        run.join().unwrap()
    });

    status.expect("the command's status stands");
    probe.assert_copied_under_the_lock("run_to");
    let logs = fx.env.dirs.logs();
    let copies = files_in(&logs);
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "boot\nlogin:\n");
    let warnings = progress.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("the VM process exited"), "{warnings:?}");
    assert!(
        warnings[0].ends_with(&format!("(serial log: {})", copies[0].display())),
        "a warning is one line, so the end of the log is not in it: {warnings:?}"
    );
}
