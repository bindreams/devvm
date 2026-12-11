//! What a macOS host does with a VM process: a session of its own, which nothing of devvm's terminal reaches and whose
//! frozen leader nothing continues, and no kill when its owner dies.

use std::ffi::{CStr, OsStr};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;

use super::contain_frozen_tests::owner;
use crate::contain::VmProcess;
use crate::test_support::fake_vm::{self, STARTED, await_port, connect_when_up, first_record};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::helper;

/// `<sys/ttycom.h>`; the `libc` crate does not have them for macOS.
const TIOCSCTTY: libc::c_ulong = 0x2000_7461;
const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;

/// Whether the process `pid` is stopped, as the kernel reports it.
fn is_stopped(pid: u32) -> bool {
    // SAFETY: a zeroed `proc_bsdinfo` is valid; `proc_pidinfo` writes at most the size it is given.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).unwrap();
    // SAFETY: as above.
    let read = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).unwrap(),
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    assert_eq!(read, size, "{}", std::io::Error::last_os_error());
    info.pbi_status == libc::SSTOP
}

/// A frozen VM leads a session of its own, so the kernel neither hangs it up nor continues it when its owner dies: it
/// stays frozen until it is killed by its record, which is what the reaper does.
#[skuld::test]
fn a_frozen_vm_whose_owner_is_killed_stays_frozen_until_killed_by_its_record(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("frozen-owner", home);
    let record = first_record(&mut owner);

    owner.kill().unwrap();
    owner.wait().unwrap();

    // The kernel signals an orphaned group as the owner exits, before the wait above returns.
    assert!(is_stopped(record.pid), "the VM stays frozen");
    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the frozen VM is still there");
    vm.kill().unwrap();
    assert!(VmProcess::attach(&record).unwrap().is_none());
    assert!(!home.join(STARTED).exists(), "the VM never ran");
}

/// Nothing kills a running VM whose owner is killed on macOS; the next devvm command reaps it by its record.
#[skuld::test]
fn a_running_dies_with_owner_vm_outlives_its_killed_owner(#[fixture(unicode_home)] home: &Path) {
    let mut owner = owner("contain-owner", home);
    let record = first_record(&mut owner);

    owner.kill().unwrap();
    owner.wait().unwrap();

    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the VM runs on after its owner died");
    assert!(connect_when_up(&vm, await_port(&vm, home)).starts_with("up "));
    vm.kill().unwrap();
}

/// Ctrl-C in the terminal that ran `devvm start` signals the launcher's whole process group; the VM it released runs
/// on. The launcher leads its own group here, as a shell's foreground job does.
#[skuld::test]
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

/// A new terminal's master and slave, each close-on-exec from the moment it exists, so a process another test spawns
/// meanwhile holds neither.
fn terminal() -> (File, File) {
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap_or_else(|e| panic!("cannot open {}: {e}", path.display()))
    };
    let master = open(Path::new("/dev/ptmx"));
    let fd = master.as_raw_fd();
    // SAFETY: `fd` is the master of a new terminal.
    assert_eq!(unsafe { libc::grantpt(fd) }, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: as above.
    assert_eq!(unsafe { libc::unlockpt(fd) }, 0, "{}", std::io::Error::last_os_error());
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: `name` is the 128 bytes `TIOCPTYGNAME` writes the slave's NUL-terminated path into.
    let named = unsafe { libc::ioctl(fd, TIOCPTYGNAME, name.as_mut_ptr()) };
    assert_ne!(named, -1, "{}", std::io::Error::last_os_error());
    // SAFETY: the ioctl wrote a NUL-terminated path.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    let slave = open(Path::new(OsStr::from_bytes(name.to_bytes())));
    (master, slave)
}

/// Closing the terminal that ran `devvm start` hangs up the session it controls; the VM it released, in a session of
/// its own, runs on. The launcher leads the terminal's session here, as a login shell's job does once the shell is gone.
#[skuld::test]
fn a_released_vm_survives_its_terminal_closing(#[fixture(unicode_home)] home: &Path) {
    let (master, slave) = terminal();
    let mut command = fake_vm::owner("release-owner", home, &["park"]);
    command.stdin(slave);
    // SAFETY: `setsid` and `ioctl` are async-signal-safe, and the closure touches nothing else.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, TIOCSCTTY, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut launcher = command.spawn().expect("the launcher should start");
    // The slave's last copy here goes with the command, so the master is the terminal's last tie to this process.
    drop(command);
    let record = first_record(&mut launcher);

    drop(master);
    let status = launcher.wait().unwrap();

    assert_eq!(
        status.signal(),
        Some(libc::SIGHUP),
        "the launcher ended by the hangup: {status}"
    );
    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the released VM outlives its terminal");
    assert!(connect_when_up(&vm, await_port(&vm, home)).starts_with("up "));
    vm.kill().unwrap();
}

/// devvm run inside another contained process tree still gives its VM a session of its own and its fd marker, so the
/// host's detach accepts it.
#[skuld::test]
fn a_vm_started_inside_another_contained_tree_is_accepted(#[fixture(unicode_home)] home: &Path) {
    let out = home.join("owner.out");
    let mut outer = helper::cosca_command("release-owner", &[&home.display().to_string()]);
    outer
        .contain()
        .fd(
            cosca::Fd::STDOUT,
            cosca::Stdio::from_file(File::create(&out).unwrap()),
        )
        .unwrap();
    let outer = outer.spawn().expect("the outer tree's root should start");
    assert!(outer.wait().unwrap().success(), "the owner started its VM");
    let line = std::fs::read_to_string(&out).unwrap();
    let record = serde_json::from_str(line.trim_end()).unwrap();

    let mut vm = VmProcess::attach(&record)
        .unwrap()
        .expect("the VM runs");
    assert!(connect_when_up(&vm, await_port(&vm, home)).starts_with("up "));
    vm.kill().unwrap();
    // Dropping the outer root kills what is left of its tree, so it goes after the VM was asked for.
    drop(outer);
}
