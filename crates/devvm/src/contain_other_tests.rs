use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;

use crate::contain::{Lifetime, VmProcess};
use crate::test_support::fake_vm::{self, await_port, connect_when_up, first_record};
use crate::test_support::fixtures::unicode_home;
use crate::{ErrorKind, host};

#[skuld::test]
fn spawning_frozen_is_refused_as_not_supported_before_anything_runs() {
    let dir = skuld::TempDir::new().unwrap();
    let error = fake_vm::spawn_frozen(host::current(), &dir, Lifetime::DiesWithOwner)
        .err()
        .expect("this host cannot spawn a process frozen");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(
        error.message().starts_with(&format!(
            "VMs cannot start on {} hosts in this version of devvm",
            std::env::consts::OS
        )),
        "{}",
        error.message()
    );
    assert!(!dir.join(fake_vm::STARTED).exists());
}

/// Ctrl-C in the terminal that ran `devvm start` signals the launcher's whole process group; the VM it released runs
/// on. The launcher leads its own group here, as a shell's foreground job does.
#[skuld::test(ignore = "needs a frozen spawn on macOS (bindreams/cosca#1095)")]
fn a_released_vm_survives_sigint_to_its_launchers_process_group(#[fixture(unicode_home)] home: &Path) {
    let mut launcher = fake_vm::owner("release-owner", home, &["park"])
        .process_group(0)
        .spawn()
        .expect("the launcher should start");
    let record = first_record(&mut launcher);
    let group = i32::try_from(launcher.id()).unwrap();

    // SAFETY: plain syscall; the group is the launcher's, which is parked and so still exists.
    assert_eq!(
        unsafe { libc::killpg(group, libc::SIGINT) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let status = launcher.wait().unwrap();

    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "the launcher ended by the SIGINT: {status}"
    );
    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the released VM outlives the SIGINT");
    assert!(connect_when_up(&vm, await_port(&vm, home)).starts_with("up "));
    vm.kill().unwrap();
}
