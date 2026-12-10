//! The seed daemon's script run on this Mac as the user, against the seed image devvm writes, with its paths in a test
//! directory. The steps only root can take on a guest (the authorized key, the hostname, growing the disk) answer as
//! each test states; the VM tests run them for real.

use std::path::Path;
use std::process::{Command, Output};

use super::APPLY_SCRIPT;
use super::seed_tests::{HOST_PRIVATE, spec};
use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::test_groups::{Group, disk_image};
use crate::test_harness::DISK_IMAGE;
use crate::test_support::disk_image::{AttachedDisk, attach_raw};
use crate::test_support::file_mode::mode;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::RecordingHost;

/// The root-only steps succeed unless a test redefines them after these.
const ROOT_STEPS: &str = "
install_authorized_key() { return 0; }
set_hostname() { return 0; }
grow_disk() { return 0; }
";

/// Runs the script's `main` with its directory at `<dir>/devvm`, its console at `<dir>/console`, and `steps` defining
/// shell functions over the script's own.
fn run(dir: &Path, steps: &str) -> Output {
    let functions = APPLY_SCRIPT
        .strip_suffix("main\n")
        .expect("the script ends by calling main");
    let script = format!(
        "{functions}
keys=$1/devvm
status=$keys/seed-status
mount_parent=$keys/seed
mount_point=$mount_parent/volume
console=$1/console
{ROOT_STEPS}
{steps}
main
"
    );
    Command::new("/bin/sh")
        .args(["-c", &script, "sh"])
        .arg(dir)
        .output()
        .unwrap()
}

/// This instance's seed image, attached as a disk the script finds by its CIDATA label.
fn attach_seed(home: &Path) -> AttachedDisk {
    let media = MacosGuest
        .instance_seed(&RecordingHost::new(), &spec(home, 1))
        .unwrap()
        .media;
    attach_raw(&media.path).unwrap()
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// `user` reads the report over SSH; sshd, as root, reads the private key, which nobody else may.
#[skuld::test(serial = DISK_IMAGE)]
fn the_report_and_public_key_are_readable_by_anyone_and_the_private_key_only_by_root(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = attach_seed(home);

    let output = run(home, "");

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "applied\n");
    assert_eq!(text(&keys.join("ssh_host_ed25519_key")), HOST_PRIVATE);
    assert_eq!(
        text(&keys.join("ssh_host_ed25519_key.pub")),
        "ssh-ed25519 AAAAhost devvm-host\n"
    );
    assert_eq!(mode(&keys), Some(0o755));
    assert_eq!(mode(&keys.join("seed-status")), Some(0o644));
    assert_eq!(mode(&keys.join("ssh_host_ed25519_key.pub")), Some(0o644));
    assert_eq!(mode(&keys.join("ssh_host_ed25519_key")), Some(0o600));
    assert_eq!(
        mode(&keys.join("seed")),
        Some(0o700),
        "the seed volume, which holds the private key, is mounted here"
    );
    assert_eq!(
        names(&keys),
        [
            "seed",
            "seed-status",
            "ssh_host_ed25519_key",
            "ssh_host_ed25519_key.pub"
        ]
    );
    assert!(!disk.attached(), "the seed was not ejected");
    assert!(!home.join("console").exists(), "{}", text(&home.join("console")));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "devvm.seed: applied\n");
}

/// Mounts the seed on `device` at `<home>/elsewhere`, as Disk Arbitration can before the daemon runs.
fn mount_elsewhere(home: &Path, device: &str) {
    let elsewhere = home.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mounted = Command::new("diskutil")
        .args(["mount", "-mountPoint"])
        .arg(&elsewhere)
        .arg(device)
        .output()
        .unwrap();
    assert!(mounted.status.success(), "{mounted:?}");
}

/// Disk Arbitration can mount the seed before the daemon runs, where every account can read its private host key. A
/// file open there does not keep it there.
#[skuld::test(serial = DISK_IMAGE)]
fn a_seed_mounted_elsewhere_is_applied_only_from_the_private_mount_point(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = attach_seed(home);
    let device = disk.device().unwrap().unwrap();
    mount_elsewhere(home, &device);
    let _held = std::fs::File::open(home.join("elsewhere").join("hostname")).unwrap();

    // The disk each place is on while the seed is applied.
    let output = run(
        home,
        "install_authorized_key() { stat -f %Sd \"$mount_point\" \"$keys/../elsewhere\" > \"$keys/../disks\"; }",
    );

    assert!(output.status.success(), "{output:?}");
    assert_eq!(text(&home.join("devvm").join("seed-status")), "applied\n");
    let disks = text(&home.join("disks"));
    let disks: Vec<&str> = disks.lines().collect();
    let seed = device.strip_prefix("/dev/").unwrap();
    assert_eq!(disks[0], seed, "the seed is not at the private mount point");
    assert_ne!(disks[1], seed, "the seed is still mounted elsewhere");
    assert!(!disk.attached(), "the seed was not ejected");
}

/// The seed sits where only root can reach it, so a seed left attached fails nothing; the log and console say so.
#[skuld::test(serial = DISK_IMAGE)]
fn a_seed_that_cannot_be_ejected_is_logged_and_the_report_says_applied(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = attach_seed(home);

    // A file open on the volume makes the eject fail for real.
    let output = run(home, "set_hostname() { exec 3< \"$seed/hostname\"; }");

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "applied\n");
    assert_eq!(text(&keys.join("ssh_host_ed25519_key")), HOST_PRIVATE);
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot eject the seed\n");
    let log = String::from_utf8_lossy(&output.stderr);
    let diskutil = log
        .strip_suffix("devvm.seed: cannot eject the seed\ndevvm.seed: applied\n")
        .unwrap_or_else(|| panic!("{log}"));
    let device = disk.device().unwrap().unwrap();
    assert!(
        diskutil.contains(device.strip_prefix("/dev/").unwrap()),
        "diskutil's own output leads: {log}"
    );
    assert!(disk.attached(), "the eject did not fail");
}

#[skuld::test(serial = DISK_IMAGE)]
fn a_step_that_fails_is_named_in_the_report_and_on_the_console_and_the_host_key_is_still_installed(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let _disk = attach_seed(home);

    let output = run(home, "set_hostname() { return 1; }");

    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "cannot set the hostname\n");
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot set the hostname\n");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "devvm.seed: cannot set the hostname\n"
    );
    assert_eq!(text(&keys.join("ssh_host_ed25519_key")), HOST_PRIVATE);
}

/// A seed the daemon cannot mount privately may be mounted where anyone can read it, files open there or not.
#[skuld::test(serial = DISK_IMAGE)]
fn a_seed_that_cannot_be_mounted_privately_is_ejected_and_reported(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = attach_seed(home);
    mount_elsewhere(home, &disk.device().unwrap().unwrap());
    let _held = std::fs::File::open(home.join("elsewhere").join("hostname")).unwrap();

    let output = run(home, "mount_seed() { return 1; }");

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "cannot mount the seed\n");
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot mount the seed\n");
    assert_eq!(names(&keys), ["seed", "seed-status"]);
    assert!(!disk.attached(), "the seed was not ejected");
}

/// Without the seed there is no host key, so sshd answers nobody and the console is the only place the report reaches.
#[skuld::test]
fn a_seed_that_cannot_be_mounted_or_ejected_is_reported_on_the_console_and_no_host_key_is_installed(
    #[fixture(unicode_home)] home: &Path,
) {
    run(home, "wait_for_seed() { printf '/dev/devvm-no-such-disk\\n'; }");

    let keys = home.join("devvm");
    assert_eq!(
        text(&keys.join("seed-status")),
        "cannot mount the seed\ncannot eject the seed\n"
    );
    assert_eq!(
        text(&home.join("console")),
        "devvm.seed: cannot mount the seed\ndevvm.seed: cannot eject the seed\n"
    );
    assert_eq!(names(&keys), ["seed", "seed-status"]);
}

/// Runs the daemon with `blocked`, one of its directories, taken by a file, and the seed mounted where anyone can read
/// it, a file open there.
fn run_blocked(home: &Path, blocked: &Path) -> AttachedDisk {
    let disk = attach_seed(home);
    mount_elsewhere(home, &disk.device().unwrap().unwrap());
    let _held = std::fs::File::open(home.join("elsewhere").join("hostname")).unwrap();
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(blocked, "").unwrap();

    let output = run(home, "");

    assert!(output.status.success(), "{output:?}");
    let said = format!("devvm.seed: cannot make {}\n", blocked.display());
    assert_eq!(text(&home.join("console")), said);
    disk
}

/// Without its mount point the seed cannot be applied, and it may be mounted where anyone can read it.
#[skuld::test(serial = DISK_IMAGE)]
fn a_key_directory_that_cannot_be_made_is_named_on_the_console_and_the_seed_is_ejected(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = run_blocked(home, &home.join("devvm"));
    assert!(!disk.attached(), "the seed was not ejected");
}

#[skuld::test(serial = DISK_IMAGE)]
fn a_mount_point_that_cannot_be_made_is_named_on_the_console_and_the_seed_is_ejected(
    #[fixture(disk_image)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let disk = run_blocked(home, &home.join("devvm").join("seed"));
    assert!(!disk.attached(), "the seed was not ejected");
}

#[skuld::test]
fn a_key_directory_that_cannot_be_made_and_a_seed_that_cannot_be_ejected_are_both_on_the_console(
    #[fixture(unicode_home)] home: &Path,
) {
    std::fs::write(home.join("devvm"), "").unwrap();

    run(home, "wait_for_seed() { printf '/dev/devvm-no-such-disk\\n'; }");

    let said = format!(
        "devvm.seed: cannot make {}\ndevvm.seed: cannot eject the seed\n",
        home.join("devvm").display()
    );
    assert_eq!(text(&home.join("console")), said);
}

/// The log says why the daemon waits once for each new reason, and keeps what diskutil said.
#[skuld::test]
fn the_wait_for_the_seed_logs_each_new_reason_once(#[fixture(unicode_home)] home: &Path) {
    // Each call answers in turn: no seed disk twice, no disk list twice, then the seed.
    let output = run(
        home,
        r#"
seed_device() {
    calls=$(cat "$keys.calls" 2>/dev/null || echo 0)
    calls=$((calls + 1))
    echo "$calls" > "$keys.calls"
    case $calls in
        1|2) return 1 ;;
        3|4) echo "diskutil: no Disk Arbitration" >&2; return 2 ;;
        *) printf '/dev/devvm-seed\n' ;;
    esac
}
main() { wait_for_seed; }
"#,
    );

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "/dev/devvm-seed\n");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "devvm.seed: waiting for the seed disk\n\
         diskutil: no Disk Arbitration\n\
         devvm.seed: cannot list the disks\n\
         diskutil: no Disk Arbitration\n"
    );
}

#[skuld::test]
fn a_disk_list_diskutil_refuses_is_told_from_an_absent_seed(#[fixture(unicode_home)] home: &Path) {
    let output = run(
        home,
        "diskutil() { echo \"diskutil: no Disk Arbitration\" >&2; return 1; }\nmain() { seed_device; }",
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "diskutil: no Disk Arbitration\n"
    );
}
