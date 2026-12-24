//! The helper's VM tests, on an Apple-silicon Mac on macOS 27 or later. Each starts the helper binary as devvm does and
//! drives it over its control socket. Every test joins the `vz_group` test group (see `test_groups/shared.rs`) and holds
//! `vz_slot`.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use devvm_vz_helper::protocol::{CONNECTION_BOUND, Event, Password, Provision, Request, VmState};

use crate::test_groups::{Group, MACOS_IPSW_VAR, vz_group};
use crate::test_harness::VZ;
use driver::{
    Bundle, EventReader, Helper, Signed, VM_END_BOUND, binary, has_open, open_serial_log, refuse_other_macos_vms,
    wait_for, wait_for_earlier_vms, wait_for_locks,
};
use guest::Guest;

#[path = "driver.rs"]
pub(crate) mod driver;
#[path = "guest.rs"]
mod guest;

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
/// starts each once the VMs of earlier tests have ended, by their serial logs' locks (see `devvm_vz_helper::protocol`).
struct Slot;

#[skuld::fixture(scope = test, serial = VZ, labels = [VZ])]
fn vz_slot(#[fixture(vz_group)] _group: &Group, #[fixture(alone)] _alone: &Alone) -> Result<Slot, String> {
    wait_for_earlier_vms()?;
    Ok(Slot)
}

/// No other program's macOS VM ran on the host when the suite started its first VM.
struct Alone;

#[skuld::fixture(scope = process, serial = VZ, labels = [VZ])]
fn alone(#[fixture(vz_group)] _group: &Group) -> Result<Alone, String> {
    refuse_other_macos_vms()?;
    Ok(Alone)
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
fn installed(
    #[fixture(vz_group)] _group: &Group,
    #[fixture(alone)] _alone: &Alone,
    #[fixture(signed)] signed: &Signed,
) -> Result<Installed, String> {
    let ipsw = std::env::var_os(MACOS_IPSW_VAR)
        .ok_or_else(|| format!("the group needs {MACOS_IPSW_VAR} to name a macOS 27 restore image (IPSW)"))?;
    wait_for_earlier_vms()?;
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
        &["install", "--ipsw", Path::new(&ipsw).to_str().unwrap()],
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
    // The clones copy the disk.
    helper.wait_for_vm_end()?;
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

/// Starts `helper`'s VM provisioned, and returns its guest once the VM runs.
fn start_provisioned(helper: &mut Helper) -> Guest {
    start_relayed(helper, Some(provision()))
}

/// Starts `helper`'s VM, and returns its guest once the VM runs.
fn start_relayed(helper: &mut Helper, provision: Option<Provision>) -> Guest {
    helper.send(&Request::Start { provision });
    let Event::Relay { port } = helper.next(VM_BOUND, "starting the VM") else {
        panic!("the VM started without a relay")
    };
    assert_eq!(helper.next(VM_BOUND, "starting the VM"), Event::Running);
    Guest::new(port, PASSWORD)
}

/// Waits for the VM of `helper`, which has ended, to exit.
fn assert_vm_ends(helper: &Helper) {
    let serial_log = helper.serial_log();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(wait_for_locks(&serial_log)));
    match receiver.recv_timeout(VM_END_BOUND) {
        Ok(ended) => ended.unwrap(),
        Err(e) => panic!("the VM ran {VM_END_BOUND:?} after its helper ended: {e}"),
    }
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
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run", "--relay"]);
    let guest = start_provisioned(&mut helper);
    let version = guest.when_up("sw_vers -productVersion", BOOT_BOUND);
    assert!(version.starts_with("27."), "{version:?}");

    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    assert!(helper.exit().success());
}

/// The guest's second boot renews the lease of its first while it is current: the relay takes the renewal. The first
/// run ends with the guest shutting itself down, which keeps what its provisioning wrote; a kill may lose it.
#[skuld::test]
fn a_bundle_started_again_relays_ssh_again(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("again");
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run", "--relay"]);
    let guest = start_provisioned(&mut helper);
    let version = guest.when_up("sw_vers -productVersion", BOOT_BOUND);
    assert!(version.starts_with("27."), "{version:?}");
    // The connection may end before ssh reports the command's status.
    guest.run(&guest.as_root("shutdown -h now"));
    assert_eq!(helper.next(VM_BOUND, "the guest shutting down"), Event::Stopped);
    assert!(helper.exit().success());
    assert_eq!(bundle.ended_with(), Some(Event::Stopped));
    helper.wait_for_vm_end().unwrap();

    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run", "--relay"]);
    let guest = start_relayed(&mut helper, None);
    let version = guest.when_up("sw_vers -productVersion", BOOT_BOUND);
    assert!(version.starts_with("27."), "{version:?}");
    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    assert!(helper.exit().success());
    assert_eq!(bundle.ended_with(), None, "a killed VM looks like one that ended");
}

/// The kill comes before the start completes.
#[skuld::test]
fn killing_a_vm_while_it_starts_reports_stopped_and_its_vm_ends(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("kill-starting");
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run"]);
    helper.send_all(&[&Request::Start { provision: None }, &Request::Kill]);
    assert_eq!(helper.next(VM_BOUND, "killing the starting VM"), Event::Stopped);
    assert!(helper.exit().success());
    assert_vm_ends(&helper);
}

#[skuld::test]
fn killing_the_helper_ends_its_vm(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("killed");
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run"]);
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
    assert!(bundle.disk_locked(), "the running VM does not hold its disk locked");

    helper.kill_process();
    assert_vm_ends(&helper);
}

/// A serial log another process holds locked (the VM process of an earlier helper that still ends) is waited for: the
/// helper leaves it as it is, and starts its VM once the lock is free.
#[skuld::test]
fn a_helper_waits_for_a_serial_log_another_process_holds_locked_then_starts(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    const MARKER: &[u8] = b"the earlier VM's output\n";
    let bundle = installed.clone_as("log-held");
    let (_, mut held) = open_serial_log(&bundle.serial_log());
    held.lock().unwrap();
    held.write_all(MARKER).unwrap();
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run"]);
    // It opens the serial log, then waits for the lock.
    wait_for(VM_BOUND, "the helper opening its serial log", || {
        helper.has_exited() || has_open(helper.pid(), &bundle.serial_log())
    });
    helper.send(&Request::Start { provision: None });

    assert_eq!(
        helper.arrived(),
        None,
        "an event while another process holds the serial log"
    );
    assert_eq!(
        std::fs::read(bundle.serial_log()).unwrap(),
        MARKER,
        "the helper emptied a serial log another process holds"
    );
    held.unlock().unwrap();
    assert_eq!(helper.next(VM_BOUND, "starting the VM"), Event::Running);
    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    assert!(helper.exit().success());
    assert_vm_ends(&helper);
}

/// Each extra disk is told apart in the guest by its size.
#[skuld::test]
fn extra_disks_reach_the_guest_and_a_read_only_one_refuses_writes(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    const READ_ONLY_SIZE: u64 = 32 << 20;
    const WRITABLE_SIZE: u64 = 48 << 20;
    let bundle = installed.clone_as("disks");
    let read_only = bundle.dir.join("read-only.img");
    let writable = bundle.dir.join("writable.img");
    for (path, size) in [(&read_only, READ_ONLY_SIZE), (&writable, WRITABLE_SIZE)] {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(b"devvm-before").unwrap();
        file.set_len(size).unwrap();
    }
    let read_only_arg = format!("{},ro", read_only.display());
    let writable_arg = writable.display().to_string();
    let mut helper = Helper::spawn(
        &signed.binary,
        &bundle,
        &["run", "--relay", "--disk", &read_only_arg, "--disk", &writable_arg],
    );
    let guest = start_provisioned(&mut helper);
    guest.when_up("true", BOOT_BOUND);

    let disks = guest.disks("");
    let of_size = |size: u64| {
        let found: Vec<&str> = disks
            .iter()
            .filter(|(_, bytes)| *bytes == size)
            .map(|(disk, _)| disk.as_str())
            .collect();
        let [disk] = found[..] else {
            panic!("not one disk of {size} bytes in the guest: {disks:?}")
        };
        disk.replace("/dev/disk", "/dev/rdisk")
    };
    let (read_only_disk, writable_disk) = (of_size(READ_ONLY_SIZE), of_size(WRITABLE_SIZE));
    let write = |disk: &str| {
        guest.run(&guest.as_root(&format!(
            "printf devvm-after > /tmp/block && dd if=/tmp/block of={disk} bs=512 count=1 conv=sync"
        )))
    };
    let first_bytes = |disk: &str| guest.check(&guest.as_root(&format!("dd if={disk} bs=512 count=1 | head -c 12")));

    let refused = write(&read_only_disk);
    assert!(
        !refused.status.success(),
        "the read-only disk took a write: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
    assert_eq!(first_bytes(&read_only_disk), "devvm-before");
    let written = write(&writable_disk);
    assert!(
        written.status.success(),
        "the writable disk refused a write: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert_eq!(first_bytes(&writable_disk), "devvm-after\0");

    helper.send(&Request::Kill);
    assert_eq!(helper.next(VM_BOUND, "killing the VM"), Event::Stopped);
    assert!(helper.exit().success());
    assert_vm_ends(&helper);
    assert_eq!(&std::fs::read(&read_only).unwrap()[..12], b"devvm-before");
}

/// The framework refuses the disk before there is a VM.
#[skuld::test]
fn a_start_on_a_damaged_disk_fails_with_apples_error_and_names_the_disk(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let bundle = installed.clone_as("damaged");
    // An empty file would pass as a disk.
    std::fs::write(bundle.disk(), [b'x'; 1000]).unwrap();
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run"]);
    helper.send(&Request::Start { provision: None });
    let event = helper.next(VM_BOUND, "starting a VM on a damaged disk");
    let Event::Error { message, errors } = &event else {
        panic!("a VM started on a damaged disk: {event:?}")
    };
    assert!(!errors.is_empty(), "no error of Apple's: {event:?}");
    assert!(message.contains(&bundle.disk().display().to_string()), "{message}");
    assert_eq!(helper.exit().code(), Some(1));
    assert_eq!(bundle.ended_with().as_ref(), Some(&event));
    assert_vm_ends(&helper);
}

/// devvm passes the helper's error on as it is, so the refusal names the disk.
#[skuld::test]
fn a_disk_another_running_vm_uses_is_refused_naming_it(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    let first = installed.clone_as("shares-first");
    let second = installed.clone_as("shares-second");
    let disk = first.dir.join("shared.img");
    std::fs::File::create(&disk).unwrap().set_len(32 << 20).unwrap();
    let disk_arg = disk.display().to_string();
    let mut running = Helper::spawn(&signed.binary, &first, &["run", "--disk", &disk_arg]);
    running.send(&Request::Start { provision: None });
    assert_eq!(running.next(VM_BOUND, "starting the first VM"), Event::Running);

    let mut refused = Helper::spawn(&signed.binary, &second, &["run", "--disk", &disk_arg]);
    refused.send(&Request::Start { provision: None });
    let event = refused.next(VM_BOUND, "starting a VM on a disk another VM uses");
    let Event::Error { message, errors } = &event else {
        panic!("a VM started on a disk another VM uses: {event:?}")
    };
    assert!(!errors.is_empty(), "no error of Apple's: {event:?}");
    assert!(message.contains(&disk_arg), "{message}");
    let own = second.disk().display().to_string();
    assert!(!message.contains(&own), "{message}");
    assert!(!refused.exit().success());
    assert_vm_ends(&refused);

    running.send(&Request::Kill);
    assert_eq!(running.next(VM_BOUND, "killing the first VM"), Event::Stopped);
    assert!(running.exit().success());
    assert_vm_ends(&running);
}

#[skuld::test]
fn a_usb_disk_attached_to_a_running_vm_appears_in_the_guest(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
    #[fixture(installed)] installed: &Installed,
) {
    const STICK_SIZE: u64 = 64 << 20;
    let bundle = installed.clone_as("usb");
    let stick = bundle.dir.join("stick.img");
    std::fs::File::create(&stick)
        .and_then(|file| file.set_len(STICK_SIZE))
        .unwrap();
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["run", "--relay"]);
    let guest = start_provisioned(&mut helper);
    guest.when_up("true", BOOT_BOUND);
    let before = guest.disks("external physical");

    helper.send(&Request::AttachUsb { disk: stick });
    assert_eq!(helper.next(VM_BOUND, "attaching the disk"), Event::UsbAttached);
    // `usb_attached` is the host's side; the guest finds the device after it.
    wait_for(VM_BOUND, "the guest listing the USB disk", || {
        guest
            .disks("external physical")
            .iter()
            .any(|disk| !before.contains(disk) && disk.1 == STICK_SIZE)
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

fn ipsw() -> String {
    std::env::var(MACOS_IPSW_VAR).unwrap_or_else(|_| panic!("the group needs {MACOS_IPSW_VAR}"))
}

#[skuld::test]
fn killing_an_install_reports_an_error_and_removes_what_it_made(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
) {
    let root = tempfile::tempdir().unwrap();
    let bundle = install_bundle(root.path(), DISK_SIZE);
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["install", "--ipsw", &ipsw()]);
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
    assert_eq!(bundle.ended_with(), None, "a killed install looks like one that ended");
    assert_install_files_removed(&bundle);
    assert_vm_ends(&helper);
}

/// A disk too small for macOS: the framework's installer refuses it.
#[skuld::test]
fn a_failed_install_reports_its_error_and_removes_what_it_made(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(signed)] signed: &Signed,
) {
    let root = tempfile::tempdir().unwrap();
    let bundle = install_bundle(root.path(), 64 << 20);
    let mut helper = Helper::spawn(&signed.binary, &bundle, &["install", "--ipsw", &ipsw()]);
    helper.send(&Request::Start { provision: None });
    let event = after_progress(&mut helper, "installing onto a small disk");
    let Event::Error { errors, .. } = &event else {
        panic!("macOS installed onto a small disk: {event:?}")
    };
    assert!(!errors.is_empty(), "no error of Apple's: {event:?}");
    assert!(!helper.exit().success());
    assert_eq!(bundle.ended_with().as_ref(), Some(&event));
    assert_install_files_removed(&bundle);
}

// The control socket, with no VM ======================================================================================

/// The mode of a helper that makes no VM: an install not yet started, of a restore image that does not exist. It needs
/// no signature.
const IDLE: &[&str] = &["install", "--ipsw", "/nonexistent/macos.ipsw"];

fn idle_helper(bundle: &Bundle) -> Helper {
    Helper::spawn(&binary(), bundle, IDLE)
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
    // The first connection is never read: its answers pile up until the helper closes it, which then takes no more
    // requests. Requests go in batches, so the helper has many still to carry out when it does.
    while helper.try_send(&Request::State, 1000).is_ok() {}

    // The first connection's answers went nowhere: the next one's first event answers its kill.
    let first = EventReader::new(next).next(ANSWER_BOUND, "awaiting kill's answer");
    assert_eq!(first, Some(Event::Stopped));
    assert!(helper.exit().success());
    let stderr = helper.stderr();
    assert!(
        stderr.contains("dropped the control connection: an event does not fit in its"),
        "{stderr}"
    );
}

#[skuld::test]
fn a_client_whose_request_line_fills_the_bound_is_dropped_and_the_next_one_can_kill_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    let mut next = UnixStream::connect(bundle.control()).unwrap();
    next.write_all(b"{\"op\":\"kill\"}\n").unwrap();
    // One line with no end: the helper reads all of it before it closes the connection.
    helper.send_bytes(&vec![b' '; CONNECTION_BOUND]).unwrap();

    let first = EventReader::new(next).next(ANSWER_BOUND, "awaiting kill's answer");
    assert_eq!(first, Some(Event::Stopped));
    assert!(helper.exit().success());
    let stderr = helper.stderr();
    assert!(
        stderr.contains("dropped the control connection: a request line reached"),
        "{stderr}"
    );
}

#[skuld::test]
fn a_client_that_ends_inside_a_request_line_has_it_discarded_and_the_next_one_can_kill_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    let mut next = UnixStream::connect(bundle.control()).unwrap();
    next.write_all(b"{\"op\":\"kill\"}\n").unwrap();
    helper.send_bytes(b"{\"op\":").unwrap();
    helper.end_sending();

    let first = EventReader::new(next).next(ANSWER_BOUND, "awaiting kill's answer");
    assert_eq!(first, Some(Event::Stopped));
    assert!(helper.exit().success());
    let stderr = helper.stderr();
    assert!(
        stderr.contains("the control connection ended inside a request line: 6 bytes discarded"),
        "{stderr}"
    );
}

#[skuld::test]
fn a_helper_that_cannot_write_its_stderr_still_ends_with_its_last_event() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    // A pipe nobody reads: each write to it fails.
    let (unread, stderr) = std::io::pipe().unwrap();
    drop(unread);
    let mut helper = Helper::spawn_with_stderr(&binary(), &bundle, IDLE, Some(stderr.into()));
    // The helper logs that it cannot remove its socket as it ends.
    std::fs::remove_file(bundle.control()).unwrap();
    helper.send(&Request::Kill);

    assert_eq!(helper.next(ANSWER_BOUND, "killing the helper"), Event::Stopped);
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
    // Far more than the socket buffers hold, and half of what the helper holds for a connection; read only once all
    // are sent.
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
fn a_refused_request_is_in_the_log_too() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    helper.send(&Request::AttachUsb {
        disk: bundle.dir.join("stick.img"),
    });
    let refused = helper.next(ANSWER_BOUND, "attaching a disk with no VM");
    let Event::Error { message, .. } = &refused else {
        panic!("{refused:?}")
    };
    helper.send(&Request::Kill);
    assert_eq!(helper.next(ANSWER_BOUND, "killing the helper"), Event::Stopped);
    assert!(helper.exit().success());
    let stderr = helper.stderr();
    assert!(stderr.contains(&format!("devvm-vz-helper: {message}\n")), "{stderr}");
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

/// A forced end must not look like a guest that shut down.
#[skuld::test]
fn a_killed_helper_leaves_no_ending() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = idle_helper(&bundle);
    helper.send(&Request::Kill);
    assert_eq!(helper.next(ANSWER_BOUND, "killing the helper"), Event::Stopped);
    assert!(helper.exit().success());
    assert_eq!(bundle.ended_with(), None);
}

#[skuld::test]
fn a_helper_that_cannot_write_its_ending_logs_why_and_still_sends_its_last_event() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle {
        dir: dir.path().to_owned(),
    };
    let mut helper = Helper::spawn(&binary(), &bundle, &["run"]);
    // Another helper's, which this one must not replace.
    std::fs::write(bundle.ending(), Event::Stopped.to_line()).unwrap();
    helper.send(&Request::State);

    let event = helper.next(ANSWER_BOUND, "asking a helper whose bundle has no hw.json");
    assert!(matches!(event, Event::Error { .. }), "{event:?}");
    assert_eq!(helper.exit().code(), Some(1));
    assert_eq!(bundle.ended_with(), Some(Event::Stopped), "the file was replaced");
    let stderr = helper.stderr();
    let logged = format!("devvm-vz-helper: cannot write {}: ", bundle.ending().display());
    assert!(stderr.contains(&logged), "{stderr}");
}

#[skuld::test]
fn a_helper_whose_bundle_cannot_run_answers_the_first_request_with_why_and_leaves_it_as_its_ending() {
    for request in [Request::Start { provision: None }, Request::State] {
        let dir = tempfile::tempdir().unwrap();
        let bundle = Bundle {
            dir: dir.path().to_owned(),
        };
        let mut helper = Helper::spawn(&binary(), &bundle, &["run"]);
        helper.send(&request);

        let event = helper.next(ANSWER_BOUND, "asking a helper whose bundle has no hw.json");
        let Event::Error { message, errors } = &event else {
            panic!("{request:?}: {event:?}")
        };
        assert!(
            message.contains("cannot read") && message.contains("hw.json"),
            "{message}"
        );
        assert_eq!(errors, &[], "the helper's own failure");
        assert_eq!(helper.exit().code(), Some(1));
        assert_eq!(bundle.ended_with().as_ref(), Some(&event));
        assert!(!bundle.control().exists(), "{} is left", bundle.control().display());
        let stderr = helper.stderr();
        assert!(stderr.contains(message), "{stderr}");
    }
}
