//! What a host that spawns a process frozen (Windows, macOS) does with a VM process, the same way on each.

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use cosca::identity::ProcessIdRecord;

use crate::backend::fake::{ask_to_crash, ask_to_exit};
use crate::contain::{Lifetime, VmProcess};
use crate::host::{HeldFile, Hold, HoldOutcome};
use crate::test_support::fake_vm::{self, STARTED, await_port, connect_when_up, first_record, frozen};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::helper;
use crate::test_support::host::RecordingHost;
use crate::{ErrorKind, host};

pub(super) fn owner(name: &str, home: &Path) -> std::process::Child {
    fake_vm::owner(name, home, &[])
        .spawn()
        .expect("the owner helper should start")
}

#[skuld::test]
fn a_frozen_vm_has_not_run_until_it_is_resumed(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    assert!(vm.is_alive().unwrap(), "a frozen VM exists");
    assert!(!home.join(STARTED).exists(), "a frozen VM listens on nothing");

    vm.resume().unwrap();
    let port = await_port(&vm, home);
    assert!(connect_when_up(&vm, port).starts_with("up "));
    assert!(home.join(STARTED).exists());
    vm.kill().unwrap();
}

/// A host whose detach needs a containment cosca does not give here: the VM is refused while frozen, so it never runs.
#[skuld::test]
fn a_vm_the_hosts_detach_refuses_never_runs(#[fixture(unicode_home)] home: &Path) {
    let host = RecordingHost::requiring_containment(cosca::Containment::CgroupV2);

    let error = fake_vm::spawn_frozen(&host, home, Lifetime::DiesWithOwner)
        .err()
        .expect("a VM contained otherwise than the detach needs is refused");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(
        error
            .message()
            .starts_with("cannot start the VM: cosca contained its process ")
            && error.message().ends_with(", not by cgroup v2"),
        "{error}"
    );
    // The refused process was killed frozen: it can no longer write the file.
    assert!(!home.join(STARTED).exists(), "a refused VM never ran");
}

/// The holds a launch gives its VM are the VM's alone once the launch has let go: the files stay held while the VM
/// lives, and are free once it is gone. An exclusive one keeps a sweep off a running VM's files; a shared one, a cleanup
/// off the build the VM runs from.
#[skuld::test]
fn holds_given_to_a_vm_keep_their_files_held_until_the_vm_is_gone(#[fixture(unicode_home)] home: &Path) {
    let host = host::current();
    let (exclusive, shared) = (home.join("x.sock.hold"), home.join("build.lock"));
    let holds: Vec<Arc<dyn HeldFile>> = vec![
        Arc::<dyn Hold>::from(host.hold_new(&exclusive).unwrap()),
        match host.hold_shared(&shared, true).unwrap() {
            HoldOutcome::Taken(hold) => Arc::from(hold),
            other => panic!("nobody else holds the file: {other:?}"),
        },
    ];

    // The spawn takes the only references this process has.
    let mut vm = fake_vm::spawn_frozen_holding(host, home, Lifetime::DiesWithOwner, holds).unwrap();

    let held = |path: &Path| matches!(host.hold_existing(path).unwrap(), HoldOutcome::Busy);
    assert!(held(&exclusive) && held(&shared), "the frozen VM holds the files");
    vm.resume().unwrap();
    connect_when_up(&vm, await_port(&vm, home));
    assert!(held(&exclusive) && held(&shared), "the running VM holds the files");
    assert!(
        matches!(host.hold_shared(&shared, false).unwrap(), HoldOutcome::Taken(_)),
        "the VM's hold is shared"
    );
    vm.kill().unwrap();
    for path in [&exclusive, &shared] {
        assert!(
            matches!(host.hold_existing(path).unwrap(), HoldOutcome::Taken(_)),
            "{} is free once the VM is gone",
            path.display()
        );
    }
}

#[skuld::test]
fn dropping_a_frozen_vm_kills_it_and_it_never_ran(#[fixture(unicode_home)] home: &Path) {
    let vm = frozen(home, Lifetime::OutlivesOwner);
    let record = vm.record().unwrap();
    drop(vm);

    // The process may still be dying when `drop` returns; this waits for the real condition.
    if let Some(dying) = VmProcess::attach(&record).unwrap() {
        dying.wait().unwrap();
    }
    assert!(VmProcess::attach(&record).unwrap().is_none());
    assert!(!home.join(STARTED).exists(), "a dropped frozen VM never ran");
}

/// On macOS no job kills a contained VM: the owner's drop does, and returns once it is gone.
fn dropping_a_running_vm_kills_it(home: &Path, lifetime: Lifetime) {
    let mut vm = frozen(home, lifetime);
    vm.resume().unwrap();
    await_port(&vm, home);
    let record = vm.record().unwrap();

    drop(vm);

    assert!(
        VmProcess::attach(&record).unwrap().is_none(),
        "the dropped VM still runs"
    );
}

#[skuld::test]
fn dropping_a_running_vm_that_dies_with_its_owner_kills_it(#[fixture(unicode_home)] home: &Path) {
    dropping_a_running_vm_kills_it(home, Lifetime::DiesWithOwner);
}

#[skuld::test]
fn dropping_a_running_vm_that_may_outlive_its_owner_before_its_release_kills_it(#[fixture(unicode_home)] home: &Path) {
    dropping_a_running_vm_kills_it(home, Lifetime::OutlivesOwner);
}

#[skuld::test]
fn a_failed_resume_leaves_no_process(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::OutlivesOwner);
    // Something else kills the frozen process before the resume.
    let mut other = VmProcess::attach(&vm.record().unwrap()).unwrap().unwrap();
    other.kill().unwrap();

    let error = vm.resume().expect_err("a dead process cannot be resumed");
    assert_eq!(error.kind(), ErrorKind::Io);
    let pid = vm.record().unwrap().pid;
    assert!(
        error.message().contains(&format!("cannot resume the VM process {pid}"))
            && error.message().contains("could not resume the frozen child"),
        "the process and cosca's cause are both named: {}",
        error.message()
    );
    assert!(!vm.is_alive().unwrap());
    assert!(!home.join(STARTED).exists());
}

#[skuld::test]
fn kill_of_a_frozen_vm_returns_after_it_has_exited_and_it_never_ran(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::OutlivesOwner);
    let record = vm.record().unwrap();

    vm.kill().unwrap();

    assert!(
        !vm.is_alive().unwrap(),
        "kill must not return before the process has exited"
    );
    assert!(VmProcess::attach(&record).unwrap().is_none());
    assert!(!home.join(STARTED).exists());
    vm.kill().expect("killing a dead VM is Ok");
}

#[skuld::test]
fn release_before_resume_is_an_internal_error(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::OutlivesOwner);
    assert_eq!(vm.release().unwrap_err().kind(), ErrorKind::Internal);
    vm.resume().unwrap();
    vm.release().unwrap();
    assert_eq!(
        vm.release().unwrap_err().kind(),
        ErrorKind::Internal,
        "a second release is a mistake"
    );
    vm.kill().unwrap();
}

#[skuld::test]
fn a_dies_with_owner_vm_refuses_release(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    await_port(&vm, home);

    let error = vm.release().expect_err("a DiesWithOwner VM cannot outlive its owner");

    assert_eq!(error.kind(), ErrorKind::Internal);
    assert!(error.message().contains("DiesWithOwner"), "{}", error.message());
    vm.kill().unwrap();
}

#[skuld::test]
fn resume_twice_is_an_internal_error(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    assert_eq!(vm.resume().unwrap_err().kind(), ErrorKind::Internal);
    vm.kill().unwrap();
}

#[skuld::test]
fn a_released_vm_survives_its_owner_exiting(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("release-owner", home);
    let record = first_record(&mut owner);
    assert!(owner.wait().unwrap().success());

    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the released VM outlives its owner");
    let port = await_port(&vm, home);
    assert!(connect_when_up(&vm, port).starts_with("up "));
    vm.kill().unwrap();
}

/// A frozen VM inherits no handle of its owner, whatever route its spawn takes. A helper owns the pipe: in this process
/// another test's spawn could inherit the write end too and keep the pipe open.
#[skuld::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "cosca#1112: on macOS the VM inherits the owner's descriptors that are not close-on-exec"
)]
fn a_frozen_vm_does_not_inherit_the_owners_handles(#[fixture(unicode_home)] home: &Path) {
    let output = helper::command("pipe-owner", &[&home.display().to_string()])
        .output()
        .expect("the pipe-owner helper should run");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    // The pipe is broken only if the frozen VM, which is alive, holds nothing of the owner's.
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "broken");
}

#[skuld::test]
fn a_released_vm_does_not_hold_the_owners_pipes(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("release-owner", home);
    let mut output = String::new();
    // EOF arrives only when every holder of the pipe's write end is gone: the owner, and the VM if it inherited it.
    owner.stdout.take().unwrap().read_to_string(&mut output).unwrap();
    let record: ProcessIdRecord = serde_json::from_str(&output).unwrap();
    owner.wait().unwrap();

    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the VM is still running at EOF");
    vm.kill().unwrap();
}

#[skuld::test]
fn kill_of_a_running_vm_returns_only_after_exit(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    connect_when_up(&vm, await_port(&vm, home));
    let record = vm.record().unwrap();

    vm.kill().unwrap();
    assert!(
        !vm.is_alive().unwrap(),
        "kill must not return before the process has exited"
    );
    assert!(VmProcess::attach(&record).unwrap().is_none());
    vm.kill().expect("killing a dead VM is Ok");
}

#[skuld::test]
fn a_vms_stdout_and_stderr_go_to_the_log_file_whatever_its_lifetime(#[fixture(unicode_home)] home: &Path) {
    for lifetime in [Lifetime::DiesWithOwner, Lifetime::OutlivesOwner] {
        let state = home.join(format!("{lifetime:?}"));
        std::fs::create_dir_all(&state).unwrap();
        let mut vm = fake_vm::spawn_frozen(host::current(), &state, lifetime).unwrap();
        vm.resume().unwrap();
        // The VM wrote both lines before it opened the port.
        connect_when_up(&vm, await_port(&vm, &state));
        let log = std::fs::read_to_string(fake_vm::log(&state)).unwrap();
        assert!(log.contains(fake_vm::OUT_LINE), "{lifetime:?}: {log:?}");
        assert!(log.contains(fake_vm::ERR_LINE), "{lifetime:?}: {log:?}");
        vm.kill().unwrap();
    }
}

#[skuld::test]
fn fake_vms_bind_their_own_port_and_report_it_once_they_listen(#[fixture(unicode_home)] home: &Path) {
    let (first_dir, second_dir) = (home.join("first"), home.join("second"));
    let mut vms = Vec::new();
    for state in [&first_dir, &second_dir] {
        std::fs::create_dir_all(state).unwrap();
        let mut vm = fake_vm::spawn_frozen(host::current(), state, Lifetime::DiesWithOwner).unwrap();
        vm.resume().unwrap();
        vms.push(vm);
    }
    let first = fake_vm::await_port(&vms[0], &first_dir);
    let second = fake_vm::await_port(&vms[1], &second_dir);

    // Both hold their port at once, so they cannot have been handed the same one.
    assert_ne!(first, second);
    assert!(connect_when_up(&vms[0], first).starts_with("up "));
    assert!(connect_when_up(&vms[1], second).starts_with("up "));
    for vm in &mut vms {
        vm.kill().unwrap();
    }
}

#[skuld::test]
fn try_wait_is_none_while_the_vm_runs_and_its_status_after_a_clean_exit(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    let port = await_port(&vm, home);
    assert!(vm.try_wait().unwrap().is_none(), "the VM runs");

    ask_to_exit(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
    vm.wait().unwrap();

    assert!(vm.try_wait().unwrap().expect("the VM has exited").success());
    vm.kill().unwrap();
}

#[skuld::test]
fn try_wait_names_the_failure_status_of_a_vm_that_died(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    let port = await_port(&vm, home);

    ask_to_crash(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
    vm.wait().unwrap();

    let status = vm.try_wait().unwrap().expect("the VM has exited");
    assert_eq!(status.code(), Some(1), "{status}");
    vm.kill().unwrap();
}

#[skuld::test]
fn try_wait_of_a_vm_this_process_did_not_start_is_an_internal_error(#[fixture(unicode_home)] home: &Path) {
    let mut vm = frozen(home, Lifetime::DiesWithOwner);
    vm.resume().unwrap();
    await_port(&vm, home);
    let foreign = VmProcess::attach(&vm.record().unwrap()).unwrap().expect("the VM runs");

    let error = foreign.try_wait().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    vm.kill().unwrap();
}
