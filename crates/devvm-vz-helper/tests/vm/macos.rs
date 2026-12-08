//! The helper's VM tests, on an Apple-silicon Mac on macOS 27 or later. Each starts the helper binary as devvm does and
//! drives it over its control socket. Every test joins the `vz_group` test group (see `test_groups/shared.rs`) and holds
//! `vz_slot`: one test at a time, each started once the VMs of earlier tests have ended, and refused while another
//! program's macOS VM runs.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use devvm_vz_helper::protocol::{CONNECTION_BOUND, Event, Password, Provision, Request, VmState};

use crate::test_groups::{Group, MACOS_IPSW_VAR, vz_group};
use crate::test_harness::VZ;
use driver::{
    Bundle, EventReader, Helper, Signed, VM_END_BOUND, holders, runs, ssh_when_up, wait_for, wait_for_our_macos_vms,
};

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

/// Held by every test that boots a VM: macOS allows two running macOS VMs, so the suite runs one test at a time, starts
/// each once the previous test's VM process has ended, and refuses to start one beside another program's macOS VM.
struct Slot;

#[skuld::fixture(scope = test, serial = VZ, labels = [VZ])]
fn vz_slot(#[fixture(vz_group)] _group: &Group) -> Result<Slot, String> {
    wait_for_our_macos_vms()?;
    Ok(Slot)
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
    wait_for_our_macos_vms()?;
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
    start_relayed(helper, Some(provision()))
}

/// Starts `helper`'s VM, and returns its relay port once it runs.
fn start_relayed(helper: &mut Helper, provision: Option<Provision>) -> u16 {
    helper.send(&Request::Start { provision });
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

/// The guest's second boot renews the lease of its first while it is current: the relay takes the renewal.
#[skuld::test]
fn a_bundle_started_again_relays_ssh_again(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("again");
    for provision in [Some(provision()), None] {
        let mut helper = Helper::spawn(&signed.binary, &bundle, &["--relay"]);
        let port = start_relayed(&mut helper, provision);
        let version = ssh_when_up(port, PASSWORD, "sw_vers -productVersion", BOOT_BOUND);
        assert!(version.starts_with("27."), "{version:?}");
        helper.send(&Request::Kill);
        assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    }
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
    wait_for(VM_END_BOUND, "the killed helper's VM process exiting", || {
        vm.iter().all(|pid| !runs(&pid.to_string()))
    });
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

/// The files an install makes in its bundle.
const INSTALL_MADE: [&str; 3] = ["hw.json", "machine-id.bin", "aux.img"];

/// A bundle for an install: its directory and a sparse `disk.img` of `size`.
fn install_bundle(root: &Path, size: u64) -> Bundle {
    let bundle = Bundle {
        dir: root.join("install"),
    };
    std::fs::create_dir(&bundle.dir).unwrap();
    std::fs::File::create(bundle.disk())
        .and_then(|disk| disk.set_len(size))
        .unwrap();
    bundle
}

/// The next event that is not `progress`.
fn after_progress(helper: &mut Helper, awaiting: &str) -> Event {
    loop {
        match helper.next(INSTALL_BOUND, awaiting) {
            Event::Progress { .. } => {}
            event => return event,
        }
    }
}

fn assert_install_files_removed(bundle: &Bundle) {
    for name in INSTALL_MADE {
        assert!(!bundle.dir.join(name).exists(), "{name} is left");
    }
    assert!(bundle.disk().exists(), "devvm's disk.img is removed");
}

#[skuld::test]
fn killing_an_install_reports_an_error_and_removes_what_it_made(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
) {
    let ipsw = std::env::var(MACOS_IPSW_VAR).unwrap_or_else(|_| panic!("the group needs {MACOS_IPSW_VAR}"));
    let root = tempfile::tempdir().unwrap();
    let bundle = install_bundle(root.path(), DISK_SIZE);
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["--install", &ipsw]);
    helper.send(&Request::Start { provision: None });
    let Event::Progress { .. } = helper.next(INSTALL_BOUND, "the install's first progress") else {
        panic!("the install ended before it made progress")
    };
    for name in INSTALL_MADE {
        assert!(bundle.dir.join(name).exists(), "the install has not made {name}");
    }

    helper.send(&Request::Kill);
    let event = after_progress(&mut helper, "killing the install");
    assert!(matches!(event, Event::Error { .. }), "{event:?}");
    assert!(!helper.exit().success());
    assert_install_files_removed(&bundle);
}

/// The installer reports the end of the VM it installs on: the helper does not wait for it forever.
#[skuld::test]
fn an_install_whose_vm_process_ends_reports_an_error_and_removes_what_it_made(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
) {
    let ipsw = std::env::var(MACOS_IPSW_VAR).unwrap_or_else(|_| panic!("the group needs {MACOS_IPSW_VAR}"));
    let root = tempfile::tempdir().unwrap();
    let bundle = install_bundle(root.path(), DISK_SIZE);
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["--install", &ipsw]);
    helper.send(&Request::Start { provision: None });
    let Event::Progress { .. } = helper.next(INSTALL_BOUND, "the install's first progress") else {
        panic!("the install ended before it made progress")
    };
    let vm: Vec<u32> = holders(&bundle.disk())
        .into_iter()
        .filter(|pid| *pid != helper.pid())
        .collect();
    assert!(!vm.is_empty(), "no process outside the helper holds the install's disk");

    for pid in vm {
        let status = Command::new("kill").args(["-KILL", &pid.to_string()]).status().unwrap();
        assert!(status.success(), "kill {pid}: {status}");
    }
    let event = after_progress(&mut helper, "the install's end once its VM process was killed");
    assert!(matches!(event, Event::Error { .. }), "{event:?}");
    assert!(!helper.exit().success());
    assert_install_files_removed(&bundle);
}

/// A disk too small for macOS: the framework's installer refuses it.
#[skuld::test]
fn a_failed_install_reports_its_error_and_removes_what_it_made(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
) {
    let ipsw = std::env::var(MACOS_IPSW_VAR).unwrap_or_else(|_| panic!("the group needs {MACOS_IPSW_VAR}"));
    let root = tempfile::tempdir().unwrap();
    let bundle = install_bundle(root.path(), 64 << 20);
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["--install", &ipsw]);
    helper.send(&Request::Start { provision: None });
    let event = after_progress(&mut helper, "installing onto a small disk");
    assert!(matches!(event, Event::Error { .. }), "{event:?}");
    assert!(!helper.exit().success());
    assert_install_files_removed(&bundle);
}

// The control socket, with no VM ======================================================================================

/// The helper as built, unsigned: with `--install` it makes no VM until `start`.
fn unsigned() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_devvm-vz-helper"))
}

/// A helper that has made no VM: an install not yet started, of a restore image that does not exist.
fn idle_helper(bundle: &Bundle) -> Helper {
    Helper::spawn(unsigned(), bundle, &["--install", "/nonexistent/macos.ipsw"])
}

/// The failure bound of an idle helper's answer.
const ANSWER_BOUND: Duration = Duration::from_secs(60);

#[skuld::test]
fn a_client_that_stops_reading_is_dropped_and_the_next_one_can_kill_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    // Waits in the listen queue, to be served once the first connection ends.
    let mut next = UnixStream::connect(bundle.control()).unwrap();
    next.write_all(b"{\"op\":\"kill\"}\n").unwrap();
    // Answers pile up unread until the helper closes the connection, which then takes no more requests. Requests go in
    // batches, so the helper has many still to carry out when it does.
    while helper.try_send(&Request::State, 1000).is_ok() {}

    // The first connection's answers went nowhere: the next one's first event answers its kill.
    let first = EventReader::new(next).next(ANSWER_BOUND, "awaiting kill's answer");
    assert_eq!(first, Some(Event::Stopped));
    assert!(helper.exit().success());
}

#[skuld::test]
fn a_client_that_reads_late_gets_every_answer_then_the_last_event() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    let state = Event::State {
        state: VmState::Created,
        relay: None,
    };
    // Far more than the socket buffers hold, and half of what the helper holds for a connection.
    let answers = CONNECTION_BOUND / state.to_line().len() / 2;
    for _ in 0..answers {
        helper.send(&Request::State);
    }
    helper.send(&Request::Kill);

    for n in 0..answers {
        assert_eq!(helper.next(ANSWER_BOUND, &format!("reading answer {n}")), state);
    }
    assert_eq!(helper.next(ANSWER_BOUND, "reading kill's answer"), Event::Stopped);
    assert!(helper.exit().success());
}

#[skuld::test]
fn answers_keep_the_order_of_the_lines_they_answer() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    let states = 100;
    let mut lines = serde_json::to_string(&Request::State).unwrap();
    lines.push('\n');
    let mut lines = lines.repeat(states);
    lines.push_str("not a request\n");
    helper.send_bytes(lines.as_bytes()).unwrap();

    let state = Event::State {
        state: VmState::Created,
        relay: None,
    };
    for n in 0..states {
        assert_eq!(helper.next(ANSWER_BOUND, &format!("reading answer {n}")), state);
    }
    let error = helper.next(ANSWER_BOUND, "reading the last line's answer");
    assert!(matches!(error, Event::Error { .. }), "{error:?}");
    helper.send(&Request::Kill);
    assert_eq!(helper.next(ANSWER_BOUND, "killing the helper"), Event::Stopped);
    assert!(helper.exit().success());
}

#[skuld::test]
fn the_helper_removes_its_control_socket_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    helper.send(&Request::Kill);
    assert_eq!(helper.next(ANSWER_BOUND, "killing the helper"), Event::Stopped);
    assert!(helper.exit().success());
    assert!(!bundle.control().exists(), "{} is left", bundle.control().display());
}

#[skuld::test]
fn the_helper_removes_its_control_socket_when_its_bundle_cannot_run() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let status = Command::new(unsigned())
        .arg("--control")
        .arg(bundle.control())
        .arg("--bundle")
        .arg(&bundle.dir)
        .args(["--cpus", "4", "--memory", "8192"])
        .arg("--serial-log")
        .arg(bundle.serial_log())
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1), "a bundle without hw.json");
    assert!(!bundle.control().exists(), "{} is left", bundle.control().display());
}
