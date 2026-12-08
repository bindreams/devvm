//! The helper's VM tests, on an Apple-silicon Mac on macOS 27 or later. Each starts the helper binary as devvm does and
//! drives it over its control socket. Every test joins the `vz_group` test group (see `test_groups/shared.rs`) and holds
//! `vz_slot`: one test at a time, and none while macOS VMs that are not the suite's run on the host.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use devvm_vz_helper::protocol::{Event, Password, Provision, Request, VmState};

use crate::test_groups::{Group, MACOS_IPSW_VAR, vz_group};
use crate::test_harness::VZ;
use driver::{Bundle, Helper, Signed, VM_END_BOUND, holders, ssh_when_up, vm_processes, wait_for};

#[path = "driver.rs"]
mod driver;

/// The failure bound of an install from a local restore image (about 3 minutes on the M5 Pro this was measured on).
const INSTALL_BOUND: Duration = Duration::from_secs(30 * 60);
/// The failure bound of a VM's start, and of its end once asked.
const VM_BOUND: Duration = Duration::from_secs(5 * 60);
/// The failure bound of a provisioned guest's first boot to SSH (16 to 21 seconds measured).
const BOOT_BOUND: Duration = Duration::from_secs(15 * 60);
/// The size of the installed disk, sparse.
const DISK_SIZE: u64 = 64 << 30;

const PASSWORD: &str = "devvm-test";

// Fixtures ============================================================================================================

/// Held by every test that boots a VM: macOS allows two running macOS VMs, so the suite runs one test at a time and
/// starts none while another program's macOS VMs run.
struct Slot;

#[skuld::fixture(scope = test, serial = VZ, labels = [VZ])]
fn vz_slot(#[fixture(vz_group)] _group: &Group) -> Result<Slot, String> {
    refuse_foreign_vms()?;
    Ok(Slot)
}

/// Every VM of the suite has ended before the next starts, so any VM running now is another program's.
fn refuse_foreign_vms() -> Result<(), String> {
    let running = vm_processes();
    if running.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "macOS VMs that are not this suite's are running on the host; stop them first: {}",
            running.join("; ")
        ))
    }
}

#[skuld::fixture(scope = process)]
fn signed() -> Result<Signed, String> {
    driver::sign()
}

/// A bundle with macOS installed from `DEVVM_MACOS_IPSW` by the helper, and the events of that install.
struct Installed {
    root: tempfile::TempDir,
    events: Vec<Event>,
}

#[skuld::fixture(scope = process, serial = VZ, labels = [VZ])]
fn installed(#[fixture(vz_group)] _group: &Group, #[fixture(signed)] signed: &Signed) -> Result<Installed, String> {
    let ipsw = std::env::var_os(MACOS_IPSW_VAR)
        .ok_or_else(|| format!("the group needs {MACOS_IPSW_VAR} to name a macOS 27 restore image (IPSW)"))?;
    refuse_foreign_vms()?;
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let bundle = Bundle {
        dir: root.path().join("base"),
    };
    std::fs::create_dir(&bundle.dir).map_err(|e| e.to_string())?;
    std::fs::File::create(bundle.disk())
        .and_then(|disk| disk.set_len(DISK_SIZE))
        .map_err(|e| e.to_string())?;

    let mut helper = Helper::spawn(
        &signed.binary,
        &bundle,
        &["--install", Path::new(&ipsw).to_str().unwrap()],
    );
    helper.send(&Request::Start { provision: None });
    let mut events = Vec::new();
    loop {
        let event = helper.next(INSTALL_BOUND, "installing macOS");
        let last = !matches!(event, Event::Progress { .. });
        events.push(event);
        if last {
            break;
        }
    }
    let status = helper.exit();
    if !status.success() || events.last() != Some(&Event::Installed) {
        return Err(format!("the install ended ({status}) with {:?}", events.last()));
    }
    std::fs::remove_file(bundle.control()).map_err(|e| e.to_string())?;
    Ok(Installed { root, events })
}

impl Installed {
    /// An APFS clone of the installed bundle, without its machine identifier: a machine of its own.
    fn clone_as(&self, name: &str) -> Bundle {
        let dir = self.root.path().join(name);
        let status = Command::new("cp")
            .arg("-cR")
            .arg(self.root.path().join("base"))
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "cp -cR: {status}");
        std::fs::remove_file(dir.join("machine-id.bin")).unwrap();
        Bundle { dir }
    }
}

fn provision() -> Provision {
    Provision {
        user: "user".to_owned(),
        password: Password::new(PASSWORD.to_owned()),
    }
}

/// Starts `helper`'s VM provisioned, and returns its relay port once it runs.
fn start_provisioned(helper: &mut Helper) -> u16 {
    helper.send(&Request::Start {
        provision: Some(provision()),
    });
    let Event::Relay { port } = helper.next(VM_BOUND, "starting the VM") else {
        panic!("the VM started without a relay")
    };
    assert_eq!(helper.next(VM_BOUND, "starting the VM"), Event::Running);
    port
}

// Tests ===============================================================================================================

#[skuld::test]
fn install_then_provisioned_start_reaches_running_and_relays_ssh(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    assert!(
        installed
            .events
            .iter()
            .any(|event| matches!(event, Event::Progress { .. })),
        "the install reported no progress: {:?}",
        installed.events
    );

    let bundle = installed.clone_as("ssh");
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["--relay"]);
    let port = start_provisioned(&mut helper);
    let version = ssh_when_up(port, PASSWORD, "sw_vers -productVersion", BOOT_BOUND);
    assert!(version.starts_with("27."), "{version:?}");

    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    assert!(helper.exit().success());
}

#[skuld::test]
fn killing_the_helper_ends_its_vm(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("killed");
    let mut helper = Helper::spawn(&signed.binary, &bundle, &[]);
    helper.send(&Request::Start { provision: None });
    assert_eq!(helper.next(VM_BOUND, "starting the VM"), Event::Running);
    helper.send(&Request::State);
    assert_eq!(
        helper.next(VM_BOUND, "asking for the state"),
        Event::State {
            state: VmState::Running,
            relay: None
        }
    );
    let vm: Vec<u32> = holders(&bundle.disk())
        .into_iter()
        .filter(|pid| *pid != helper.pid())
        .collect();
    assert!(!vm.is_empty(), "no process outside the helper holds the VM's disk");

    helper.kill_process();
    wait_for(VM_END_BOUND, "the killed helper's VM ending", || {
        holders(&bundle.disk()).is_empty()
    });
    assert!(vm_processes().is_empty(), "{:?}", vm_processes());
}

#[skuld::test]
fn a_usb_disk_attached_to_a_running_vm_appears_in_the_guest(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("usb");
    let stick = bundle.dir.join("stick.img");
    std::fs::File::create(&stick)
        .and_then(|file| file.set_len(64 << 20))
        .unwrap();
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["--relay"]);
    let port = start_provisioned(&mut helper);
    let before = ssh_when_up(port, PASSWORD, "diskutil list external physical", BOOT_BOUND);
    assert!(!before.contains("67.1 MB"), "{before}");

    helper.send(&Request::AttachUsb { disk: stick });
    assert_eq!(helper.next(VM_BOUND, "attaching the disk"), Event::UsbAttached);
    // `usb_attached` is the host's side; the guest finds the device after it.
    wait_for(VM_BOUND, "the guest listing the USB disk", || {
        ssh_when_up(port, PASSWORD, "diskutil list external physical", BOOT_BOUND).contains("67.1 MB")
    });

    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
}
