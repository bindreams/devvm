//! The macOS guest's commands run on a macOS host, which has the same `sysctl`, `df` and `osascript`.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::test_support::fixtures::unicode_home;
use crate::{Command, RunAs};

/// The command's stdout, run here as the user; panics unless it exits 0.
fn stdout_of(command: &Command) -> String {
    assert_eq!(command.run_as, RunAs::User, "an elevated command cannot run here");
    let output = std::process::Command::new(&command.argv[0])
        .args(&command.argv[1..])
        .output()
        .unwrap_or_else(|e| panic!("cannot run {:?}: {e}", command.argv));
    assert!(output.status.success(), "{:?}: {output:?}", command.argv);
    String::from_utf8(output.stdout).unwrap()
}

#[skuld::test]
fn the_boot_id_is_a_uuid_that_stays_the_same_within_a_boot() {
    let first = stdout_of(&MacosGuest.boot_id_command());
    let id = first.trim();
    assert_eq!(id.len(), 36, "{first:?}");
    assert_eq!(id.matches('-').count(), 4, "{first:?}");
    assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()), "{first:?}");
    assert_eq!(stdout_of(&MacosGuest.boot_id_command()), first);
}

/// The flush run here as the user, with `stub_dir` (if any) first on `PATH`.
fn flush(stub_dir: Option<&Path>) -> Output {
    let argv = MacosGuest.flush_command().argv;
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(dir) = stub_dir {
        let path = std::env::var("PATH").unwrap();
        command.env("PATH", format!("{}:{path}", dir.display()));
    }
    command.output().unwrap()
}

/// A `df` in `dir` that prints `output` and exits with `status`.
fn stub_df(dir: &Path, output: &str, status: i32) {
    std::fs::write(dir.join("df.out"), output).unwrap();
    let df = dir.join("df");
    std::fs::write(&df, format!("#!/bin/sh\ncat \"$0.out\"\nexit {status}\n")).unwrap();
    std::fs::set_permissions(&df, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `df`'s JSON listing of local file systems mounted on `mount_points`.
fn df_json(mount_points: &[&str]) -> String {
    let filesystems: Vec<_> = mount_points
        .iter()
        .map(|point| serde_json::json!({ "name": "/dev/disk9s9", "mounted-on": point }))
        .collect();
    serde_json::json!({ "storage-system-information": { "filesystem": filesystems } }).to_string()
}

#[skuld::test]
fn the_flush_syncs_every_local_volume_and_exits_zero() {
    let output = flush(None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[skuld::test]
fn a_volume_the_flush_cannot_sync_fails_it_naming_the_volume(#[fixture(unicode_home)] dir: &Path) {
    let missing = dir.join("missing");
    stub_df(dir, &df_json(&[missing.to_str().unwrap(), "/"]), 0);

    let output = flush(Some(dir));

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("cannot flush {}: No such file or directory\n", missing.display())
    );
}

#[skuld::test]
fn a_flush_whose_df_fails_fails(#[fixture(unicode_home)] dir: &Path) {
    stub_df(dir, &df_json(&["/"]), 1);

    let output = flush(Some(dir));

    assert!(!output.status.success(), "{output:?}");
}
