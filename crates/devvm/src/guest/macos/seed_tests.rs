use std::path::Path;

use secrecy::SecretString;

use super::{APPLY_SCRIPT, APPLY_SCRIPT_PATH, DAEMON, HOST_KEY_DIR, SSHD_CONFIG, STATUS_FILE, seed_files};
use crate::backend::{MediaFormat, MediaKind};
use crate::guest::macos::MacosGuest;
use crate::guest::{GuestOs, SeedKeys, SeedSpec};
use crate::instance::record::InstanceId;
use crate::media::archive::MARKER;
use crate::media::archive::archive_tests::members;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::RecordingHost;

pub(super) const HOST_PRIVATE: &str =
    "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n";

fn id(byte: u8) -> InstanceId {
    hex::encode([byte; 16]).parse().unwrap()
}

pub(super) fn spec(dir: &Path, instance: u8) -> SeedSpec {
    SeedSpec {
        hostname: "devvm-0a1b2c3d".to_owned(),
        dir: dir.to_path_buf(),
        instance_id: id(instance),
        keys: SeedKeys {
            client_public: "ssh-ed25519 AAAAclient devvm-client".to_owned(),
            host_private: SecretString::from(HOST_PRIVATE),
            host_public: "ssh-ed25519 AAAAhost devvm-host".to_owned(),
        },
    }
}

#[skuld::test]
fn macos_seed_holds_keys_and_hostname_privately(#[fixture(unicode_home)] home: &Path) {
    let host = RecordingHost::new();
    let media = MacosGuest.instance_seed(&host, &spec(home, 1)).unwrap().media;

    assert_eq!(host.private_writes(), std::slice::from_ref(&media.path));
    assert_eq!(media.path.parent(), Some(home));
    assert_eq!(media.kind, MediaKind::Disk);
    assert!(media.readonly);
    assert_eq!(media.format, MediaFormat::Raw);
    let files: Vec<(String, String)> = members(&std::fs::read(&media.path).unwrap())
        .into_iter()
        .map(|(name, _, _, bytes)| (name, String::from_utf8(bytes).unwrap()))
        .collect();
    assert_eq!(files[0], (MARKER.to_owned(), String::new()));
    let file = |name: &str, text: &str| (name.to_owned(), text.to_owned());
    assert_eq!(
        files[1..],
        [
            file("authorized_keys", "ssh-ed25519 AAAAclient devvm-client\n"),
            file("ssh_host_ed25519_key", HOST_PRIVATE),
            file("ssh_host_ed25519_key.pub", "ssh-ed25519 AAAAhost devvm-host\n"),
            file("hostname", "devvm-0a1b2c3d\n"),
        ]
    );
}

#[skuld::test]
fn the_seed_files_are_the_four_the_boot_daemon_reads_and_only_one_holds_the_private_key() {
    let files = seed_files(&spec(Path::new(""), 1)).unwrap();
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "authorized_keys",
            "ssh_host_ed25519_key",
            "ssh_host_ed25519_key.pub",
            "hostname"
        ]
    );
    for file in &files {
        assert!(
            APPLY_SCRIPT.contains(&format!("\"$seed/{}\"", file.name)),
            "the boot daemon does not read {}",
            file.name
        );
        assert_eq!(
            String::from_utf8_lossy(&file.bytes).contains("PRIVATE KEY"),
            file.name == "ssh_host_ed25519_key",
            "{}",
            file.name
        );
    }
}

/// OpenSSH refuses a key file whose last line is unterminated.
#[skuld::test]
fn a_macos_private_key_without_a_final_newline_gets_one() {
    let mut seed = spec(Path::new(""), 1);
    seed.keys.host_private = SecretString::from(HOST_PRIVATE.trim_end());
    let files = seed_files(&seed).unwrap();
    assert_eq!(files[1].bytes, HOST_PRIVATE.as_bytes());
}

#[skuld::test]
fn the_macos_seed_is_identical_for_the_same_instance_and_differs_between_instances(
    #[fixture(unicode_home)] home: &Path,
) {
    let first = home.join("first");
    let second = home.join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let host = RecordingHost::new();
    let image = |dir: &Path, instance: u8, hostname: &str| {
        let mut seed = spec(dir, instance);
        seed.hostname = hostname.to_owned();
        std::fs::read(MacosGuest.instance_seed(&host, &seed).unwrap().media.path).unwrap()
    };
    assert_eq!(image(&first, 1, "a"), image(&second, 1, "a"));
    assert_ne!(image(&first, 1, "a"), image(&second, 1, "b"));
}

#[skuld::test]
fn a_macos_seed_with_an_empty_key_is_an_error_naming_it(#[fixture(unicode_home)] home: &Path) {
    type Blank = fn(&mut SeedKeys);
    let blanks: [(&str, Blank); 3] = [
        ("client_public", |keys| keys.client_public.clear()),
        ("host_private", |keys| keys.host_private = SecretString::from("")),
        ("host_public", |keys| keys.host_public.clear()),
    ];
    for (name, blank) in blanks {
        let mut empty = spec(home, 1);
        blank(&mut empty.keys);
        let error = MacosGuest
            .instance_seed(&RecordingHost::new(), &empty)
            .err()
            .unwrap_or_else(|| panic!("a seed with an empty `{name}` was made"));
        assert_eq!(error.kind(), crate::ErrorKind::Internal, "{name}");
        assert!(error.message().contains(name), "{name}: {}", error.message());
    }
}

/// The paths repeated across the plist, the script and sshd's configuration agree with the constants.
#[skuld::test]
fn the_daemon_runs_the_script_and_sshd_reads_the_host_key_the_script_writes() {
    assert!(
        DAEMON.contains(&format!("<string>{APPLY_SCRIPT_PATH}</string>")),
        "{DAEMON}"
    );
    assert!(
        APPLY_SCRIPT.contains(&format!("keys={HOST_KEY_DIR}\n")),
        "{APPLY_SCRIPT}"
    );
    assert!(
        APPLY_SCRIPT.contains(&format!("status={STATUS_FILE}\n")),
        "{APPLY_SCRIPT}"
    );
    assert!(APPLY_SCRIPT.contains(&format!("marker={MARKER}\n")), "{APPLY_SCRIPT}");
    let host_keys: Vec<&str> = SSHD_CONFIG.lines().filter(|line| line.starts_with("HostKey")).collect();
    assert_eq!(host_keys, [format!("HostKey {HOST_KEY_DIR}/ssh_host_ed25519_key")]);
}
