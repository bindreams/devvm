//! The seed daemon's script run on this Mac as the user, against the seed archive devvm writes, with its paths in a test
//! directory: the seed is a file among the test's `dev` entries. The commands only root can run on a guest (`dscl`,
//! `id`, `install`, `scutil`) are stubs that record their arguments; the script's own functions run.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::seed_tests::{HOST_PRIVATE, spec};
use super::{APPLY_SCRIPT, APPLY_SCRIPT_PATH, DAEMON, seed_files};
use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::media::SeedFile;
use crate::media::archive::write_seed_archive;
use crate::test_support::file_mode::mode;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::RecordingHost;

/// Root's commands, recorded one line each in `$recorded`.
const ROOT_COMMANDS: &str = r#"
recorded=$1/recorded
record() { printf '%s\n' "$*" >> "$recorded"; }
dscl() { record dscl "$@"; printf 'NFSHomeDirectory: /Users/user\n'; }
id() { record id "$@"; printf 'staff\n'; }
install() { record install "$@"; }
scutil() { record scutil "$@"; }
"#;

/// Runs the script's `main` with its directory at `<dir>/devvm`, its disks at `<dir>/dev`, its console at
/// `<dir>/console`, and `steps` defining shell functions over the script's own.
fn run(dir: &Path, steps: &str) -> Output {
    let functions = APPLY_SCRIPT
        .strip_suffix("main\n")
        .expect("the script ends by calling main");
    let script = format!(
        "{functions}
keys=$1/devvm
status=$keys/seed-status
seed=$keys/seed
devices=$1/dev
console=$1/console
{ROOT_COMMANDS}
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

/// Puts `bytes` at `<home>/dev/<name>`, a disk the script looks at.
fn disk(home: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let dev = home.join("dev");
    std::fs::create_dir_all(&dev).unwrap();
    let path = dev.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The seed archive of `files`.
fn archive(home: &Path, files: &[SeedFile]) -> Vec<u8> {
    let image = home.join("archive.img");
    write_seed_archive(&RecordingHost::new(), files, &image).unwrap();
    std::fs::read(image).unwrap()
}

/// This instance's seed.
fn seed(home: &Path) -> Vec<u8> {
    let media = MacosGuest
        .instance_seed(&RecordingHost::new(), &spec(home, 1))
        .unwrap()
        .media;
    std::fs::read(media.path).unwrap()
}

/// What the root commands were run with, one line each.
fn recorded(home: &Path) -> String {
    text(&home.join("recorded"))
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
#[skuld::test]
fn the_report_and_public_key_are_readable_by_anyone_and_the_private_key_only_by_root(
    #[fixture(unicode_home)] home: &Path,
) {
    disk(home, "rdisk2", &seed(home));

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
        "the seed's files, the private key among them, are read here"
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
    assert!(!home.join("console").exists(), "{}", text(&home.join("console")));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "devvm.seed: applied\n");
    assert_eq!(
        recorded(home),
        format!(
            "dscl . -read /Users/user NFSHomeDirectory
id -gn user
install -d -m 700 -o user -g staff /Users/user/.ssh
install -m 600 -o user -g staff {}/authorized_keys /Users/user/.ssh/authorized_keys
scutil --set HostName devvm-0a1b2c3d
scutil --set LocalHostName devvm-0a1b2c3d
scutil --set ComputerName devvm-0a1b2c3d
",
            keys.join("seed").display()
        )
    );
}

/// The seed is the whole disk whose archive starts with the marker; the daemon reads every disk's start to find it,
/// passing over those it cannot read.
#[skuld::test]
fn the_seed_is_the_whole_disk_that_starts_with_the_marker(#[fixture(unicode_home)] home: &Path) {
    let seed = seed(home);
    let unreadable = disk(home, "rdisk0", &seed);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut other = b"other-archive".to_vec();
    other.resize(seed.len(), 0);
    disk(home, "rdisk1", &other);
    disk(home, "rdisk1s1", &seed);
    disk(home, "rdisk2", &seed);
    disk(home, "rdisk3", &seed);

    let output = run(home, "main() { seed_device; }");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{}\n", home.join("dev").join("rdisk2").display())
    );
}

#[skuld::test]
fn without_a_disk_that_starts_with_the_marker_there_is_no_seed(#[fixture(unicode_home)] home: &Path) {
    disk(home, "rdisk0", &[0; 4096]);
    let mut prefixed = b"devvm-seed-not".to_vec();
    prefixed.resize(4096, 0);
    disk(home, "rdisk1", &prefixed);

    let output = run(home, "main() { seed_device; }");

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}

/// devvm reads the report once sshd answers, and sshd answers once the host key is in place.
#[skuld::test]
fn the_report_is_in_place_before_the_host_key(#[fixture(unicode_home)] home: &Path) {
    disk(home, "rdisk2", &seed(home));

    // The report as it stands when the private key is moved into place.
    let output = run(
        home,
        r#"mv() {
    if [ "$3" = "$keys/ssh_host_ed25519_key" ]; then
        cat "$status" > "$keys.at-key"
    fi
    command mv "$@"
}"#,
    );

    assert!(output.status.success(), "{output:?}");
    assert_eq!(text(&home.join("devvm.at-key")), "applied\n");
    assert_eq!(text(&home.join("devvm").join("ssh_host_ed25519_key")), HOST_PRIVATE);
}

#[skuld::test]
fn a_step_that_fails_is_named_in_the_report_and_on_the_console_and_the_host_key_is_still_installed(
    #[fixture(unicode_home)] home: &Path,
) {
    disk(home, "rdisk2", &seed(home));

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

/// Without the seed there is no host key, so sshd answers nobody and the console is the only place the report reaches.
#[skuld::test]
fn a_seed_that_cannot_be_read_is_reported_on_the_console_and_no_host_key_is_installed(
    #[fixture(unicode_home)] home: &Path,
) {
    let device = disk(home, "rdisk2", &seed(home)[..1024]);

    let output = run(
        home,
        &format!("wait_for_seed() {{ printf '%s\\n' '{}'; }}", device.display()),
    );

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "cannot read the seed\n");
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot read the seed\n");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.ends_with("devvm.seed: cannot read the seed\n") && log.contains("bsdtar"),
        "bsdtar's own output leads: {log}"
    );
    assert!(
        !names(&keys).iter().any(|name| name.starts_with("ssh_host")),
        "{:?}",
        names(&keys)
    );
}

/// Runs the daemon with `blocked`, one of its directories, taken by a file.
fn run_blocked(home: &Path, blocked: &Path) {
    disk(home, "rdisk2", &seed(home));
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(blocked, "").unwrap();

    let output = run(home, "");

    assert!(output.status.success(), "{output:?}");
    let said = format!("devvm.seed: cannot make {}\n", blocked.display());
    assert_eq!(text(&home.join("console")), said);
}

#[skuld::test]
fn a_key_directory_that_cannot_be_made_is_named_on_the_console(#[fixture(unicode_home)] home: &Path) {
    run_blocked(home, &home.join("devvm"));
}

/// The private key is read only into a directory root alone can open.
#[skuld::test]
fn a_seed_directory_that_cannot_be_made_is_named_on_the_console_and_nothing_is_read(
    #[fixture(unicode_home)] home: &Path,
) {
    run_blocked(home, &home.join("devvm").join("seed"));
    assert_eq!(names(&home.join("devvm")), ["seed"]);
}

/// The disk can appear after launchd starts the daemon; the log says once that it waits.
#[skuld::test]
fn the_wait_for_the_seed_is_logged_once(#[fixture(unicode_home)] home: &Path) {
    // Each call answers in turn: no seed disk three times, then the seed.
    let output = run(
        home,
        r#"
seed_device() {
    calls=$(cat "$keys.calls" 2>/dev/null || echo 0)
    calls=$((calls + 1))
    echo "$calls" > "$keys.calls"
    if [ "$calls" -le 3 ]; then
        return 1
    fi
    printf '/dev/rdisk-seed\n'
}
sleep() { :; }
main() { wait_for_seed; }
"#,
    );

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "/dev/rdisk-seed\n");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "devvm.seed: waiting for the seed disk\n"
    );
    assert_eq!(text(&home.join("devvm.calls")), "4\n");
}

#[skuld::test]
fn a_seed_without_a_host_key_is_reported_and_installs_no_private_key(#[fixture(unicode_home)] home: &Path) {
    let mut files = seed_files(&spec(home, 1)).unwrap();
    files.retain(|file| file.name != "ssh_host_ed25519_key");
    disk(home, "rdisk2", &archive(home, &files));

    let output = run(home, "");

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "cannot read the host key\n");
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot read the host key\n");
    assert_eq!(names(&keys), ["seed", "seed-status", "ssh_host_ed25519_key.pub"]);
}

/// Without a report devvm cannot tell why sshd answers nobody; the console can.
#[skuld::test]
fn a_report_that_cannot_be_written_is_on_the_console(#[fixture(unicode_home)] home: &Path) {
    disk(home, "rdisk2", &seed(home));
    let keys = home.join("devvm");
    std::fs::create_dir_all(keys.join("seed")).unwrap();
    let permissions = |mode| std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(mode)).unwrap();
    permissions(0o555);

    let output = run(home, "");

    permissions(0o755);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        text(&home.join("console")),
        "devvm.seed: cannot read the host key\ndevvm.seed: cannot write the report\n"
    );
    assert_eq!(names(&keys), ["seed"]);
}

/// The report was written before the key; the console says the key is missing.
#[skuld::test]
fn a_host_key_that_cannot_be_installed_is_on_the_console_and_leaves_no_copy(#[fixture(unicode_home)] home: &Path) {
    disk(home, "rdisk2", &seed(home));

    let output = run(
        home,
        r#"mv() {
    if [ "$3" = "$keys/ssh_host_ed25519_key" ]; then
        return 1
    fi
    command mv "$@"
}"#,
    );

    assert!(output.status.success(), "{output:?}");
    let keys = home.join("devvm");
    assert_eq!(text(&keys.join("seed-status")), "applied\n");
    assert_eq!(text(&home.join("console")), "devvm.seed: cannot install the host key\n");
    assert_eq!(names(&keys), ["seed", "seed-status", "ssh_host_ed25519_key.pub"]);
}

/// launchd runs a daemon with no `UserName` as root; its stdout and stderr are the log.
#[skuld::test]
fn launchd_runs_the_script_as_root_at_every_boot_with_its_output_in_the_log(#[fixture(unicode_home)] home: &Path) {
    let plist = home.join("devvm.seed.plist");
    std::fs::write(&plist, DAEMON).unwrap();
    let output = Command::new("plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&plist)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let daemon: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(
        daemon,
        serde_json::json!({
            "Label": "devvm.seed",
            "ProgramArguments": ["/bin/sh", APPLY_SCRIPT_PATH],
            "RunAtLoad": true,
            "StandardOutPath": "/var/log/devvm-seed.log",
            "StandardErrorPath": "/var/log/devvm-seed.log",
        })
    );
}
