//! A VZ machine whose helper is a script, on a Mac: what devvm reports of a helper that fails.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use super::VzMachine;
use crate::ErrorKind;
use crate::backend::vz::checks::macos_27;
use crate::backend::vz::storage::DISK;
use crate::backend::{AwaitEndOutcome, KillOutcome, Machine};
use crate::contain::Lifetime;
use crate::host;
use crate::instance::record::InstanceId;
use crate::test_support::fixtures::{stderr_progress, unicode_home};
use crate::test_support::qemu::scratch_run;
use crate::test_support::vz::{backend_over, spec_in};

const SAID: &str = "devvm-vz-helper: cannot read hw.json";

/// A launch refuses a host older than macOS 27 before it starts the helper.
fn macos_27_host() -> Result<(), String> {
    macos_27(&host::current().macos_version())
        .map(drop)
        .map_err(|e| e.message().to_owned())
}

/// A machine launched with a helper that runs the shell `script`, below `home`, its control sockets in `run`.
fn launched(home: &Path, run: &Path, script: &str) -> VzMachine {
    let helper = home.join("helper");
    std::fs::write(&helper, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = home.join("machine");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join(DISK), b"").unwrap();
    backend_over(&helper, run, stderr_progress())
        .launch_vz(&spec_in(&dir, InstanceId::random(), Lifetime::DiesWithOwner))
        .unwrap()
}

#[skuld::test(requires = [macos_27_host])]
fn a_helper_that_exits_before_it_listens_fails_the_start_with_its_output(#[fixture(unicode_home)] home: &Path) {
    let run = scratch_run();
    let mut machine = launched(home, run.path(), &format!("echo '{SAID}' >&2\nexit 1"));

    let error = machine.resume().expect_err("the helper exited");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.to_string().contains(SAID), "{error}");
}

/// The helper ends with a failure when Virtualization.framework stops the VM with an error: what the guest still had to
/// write may be lost.
#[skuld::test(requires = [macos_27_host])]
fn a_vm_that_fails_while_its_guest_shuts_down_fails_the_wait_for_its_end(#[fixture(unicode_home)] home: &Path) {
    let far = Instant::now() + Duration::from_secs(3600);
    let waits: [fn(&mut VzMachine, Instant) -> crate::Result<()>; 2] = [
        |machine, _| machine.await_end(),
        |machine, far| match machine.await_end_by(far).unwrap() {
            AwaitEndOutcome::Failed(error) => Err(error),
            other => panic!("{other:?}"),
        },
    ];
    for (n, wait) in waits.into_iter().enumerate() {
        let home = home.join(n.to_string());
        std::fs::create_dir(&home).unwrap();
        let run = scratch_run();
        let mut machine = launched(&home, run.path(), &format!("echo '{SAID}' >&2\nexit 1"));
        machine.helper.vm.resume().unwrap();

        let error = wait(&mut machine, far).expect_err("the VM failed");

        assert_eq!(error.kind(), ErrorKind::Io, "{n}: {error}");
        assert!(error.message().contains("exit status: 1"), "{n}: {error}");
        assert!(error.to_string().contains(SAID), "{n}: {error}");
        assert_eq!(error.serial_log(), Some(machine.serial_log()), "{n}: {error}");
        assert_eq!(machine.kill(None).unwrap(), KillOutcome::Ended, "{n}");
    }
}

#[skuld::test(requires = [macos_27_host])]
fn a_vm_whose_guest_shut_down_has_ended_well(#[fixture(unicode_home)] home: &Path) {
    let run = scratch_run();
    let mut machine = launched(home, run.path(), "exit 0");
    machine.helper.vm.resume().unwrap();

    machine.await_end().unwrap();
}
