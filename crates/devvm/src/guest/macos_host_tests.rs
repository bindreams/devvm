//! The macOS guest's commands run on a macOS host, which has the same `sysctl`, `df` and `osascript`.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

use crate::backend::MediaKind;
use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::guest::macos::builder::{edited_disk_is_mounted_command, first_login_command};
use crate::media::write_cidata_image;
use crate::test_groups::{Group, disk_image};
use crate::test_harness::DISK_IMAGE;
use crate::test_support::disk_image::{AttachedDisk, attach_raw};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::RecordingHost;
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

/// `argv` to run here as the user, with `stub_dir` (if any) first on `PATH`.
fn host_command(argv: &[String], stub_dir: Option<&Path>) -> std::process::Command {
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(dir) = stub_dir {
        let path = std::env::var("PATH").unwrap();
        command.env("PATH", format!("{}:{path}", dir.display()));
    }
    command
}

/// The flush run here as the user, with `stub_dir` (if any) first on `PATH`.
fn flush(stub_dir: Option<&Path>) -> Output {
    host_command(&MacosGuest.flush_command().argv, stub_dir)
        .output()
        .unwrap()
}

/// An executable `name` in `dir` that runs `script`.
fn stub(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `df` in `dir` that prints `output` and exits with `status`.
fn stub_df(dir: &Path, output: &str, status: i32) {
    std::fs::write(dir.join("df.out"), output).unwrap();
    stub(dir, "df", &format!("cat \"$0.out\"\nexit {status}"));
}

/// `df`'s JSON listing of local file systems mounted on `mount_points`.
fn df_json(mount_points: &[&str]) -> String {
    let filesystems: Vec<_> = mount_points
        .iter()
        .map(|point| serde_json::json!({ "name": "/dev/disk9s9", "mounted-on": point }))
        .collect();
    serde_json::json!({ "storage-system-information": { "filesystem": filesystems } }).to_string()
}

/// Every volume this Mac has mounted, the test disk images among them.
#[skuld::test(serial = DISK_IMAGE)]
fn the_flush_syncs_every_local_volume_and_exits_zero() {
    let output = flush(None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// A volume `df` listed and that was unmounted before its sync holds nothing left to write back.
#[skuld::test]
fn a_volume_unmounted_after_df_listed_it_is_skipped(#[fixture(unicode_home)] dir: &Path) {
    stub_df(dir, &df_json(&[dir.join("unmounted").to_str().unwrap(), "/"]), 0);

    let output = flush(Some(dir));

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// A FAT volume mounted read-only at `point`.
fn mount_read_only(dir: &Path, point: &Path) -> AttachedDisk {
    let image = dir.join("fat.img");
    write_cidata_image(&RecordingHost::new(), &[], MediaKind::Disk, true, 0, &image).unwrap();
    let disk = attach_raw(&image).unwrap();
    std::fs::create_dir(point).unwrap();
    disk.mount(point, true).unwrap();
    disk
}

/// A read-only volume has nothing to write back.
#[skuld::test(serial = DISK_IMAGE)]
fn a_read_only_volume_is_skipped(#[fixture(disk_image)] _group: &Group, #[fixture(unicode_home)] dir: &Path) {
    let point = dir.join("seed");
    let _disk = mount_read_only(dir, &point);
    stub_df(dir, &df_json(&[point.to_str().unwrap(), "/"]), 0);

    let output = flush(Some(dir));

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// Only a volume known to be gone is skipped: one whose mount point the flush cannot reach may still be mounted.
#[skuld::test]
fn a_volume_the_flush_cannot_reach_fails_it_naming_the_volume(#[fixture(unicode_home)] dir: &Path) {
    let locked = dir.join("locked");
    let point = locked.join("volume");
    std::fs::create_dir_all(&point).unwrap();
    stub_df(dir, &df_json(&[point.to_str().unwrap(), "/"]), 0);
    let permissions = |mode| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
    permissions(0o000);

    let output = flush(Some(dir));

    permissions(0o755);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("cannot flush {}: Permission denied\n", point.display())
    );
}

#[skuld::test]
fn a_flush_whose_df_fails_fails(#[fixture(unicode_home)] dir: &Path) {
    stub_df(dir, &df_json(&["/"]), 1);

    let output = flush(Some(dir));

    assert!(!output.status.success(), "{output:?}");
}

/// [`edited_disk_is_mounted_command`] run here, after an edit in `dir` that named `volume`.
fn edited_disk_is_mounted(dir: &Path, volume: &str) -> Output {
    std::fs::write(dir.join("edited"), format!("{volume}\n")).unwrap();
    let argv = edited_disk_is_mounted_command(dir.to_str().unwrap()).argv;
    host_command(&argv, None).output().unwrap()
}

/// The flush skips a volume that is gone or read-only, so it did not flush an edited disk that is either.
#[skuld::test]
fn an_edited_disk_passes_only_while_mount_lists_its_volume_there_writable(#[fixture(unicode_home)] dir: &Path) {
    let mounts = std::process::Command::new("mount").output().unwrap();
    let mounts = String::from_utf8(mounts.stdout).unwrap();
    let volume_on = |point: &str| {
        let on = format!(" on {point} (");
        let line = mounts.lines().find(|line| line.contains(&on)).unwrap();
        line.split_once(" (").unwrap().0.to_owned()
    };
    // `/` is the sealed system volume, mounted read-only.
    let writable = volume_on("/System/Volumes/Data");
    let read_only = volume_on("/");
    let elsewhere = writable.replace(" on /", " on /Volumes/Data");

    let output = edited_disk_is_mounted(dir, &writable);
    assert!(output.status.success(), "{writable}: {output:?}");

    for (volume, says) in [(read_only, "mounted read-only"), (elsewhere, "not mounted any more")] {
        let output = edited_disk_is_mounted(dir, &volume);
        assert_eq!(output.status.code(), Some(1), "{volume}: {output:?}");
        assert_eq!(String::from_utf8(output.stderr).unwrap(), format!("{says}: {volume}\n"));
    }
}

/// Finder makes the account's Trash after it has started. `stat` and `pgrep` answer that `user` is at the console with a
/// running Finder; the first `sleep` of the wait makes the Trash, and a second one, after a wait that missed it, kills
/// the waiting shell.
#[skuld::test]
fn the_wait_for_the_first_login_lasts_until_the_account_has_its_trash(#[fixture(unicode_home)] home: &Path) {
    stub(home, "stat", "echo user");
    stub(home, "pgrep", "exit 0");
    stub(home, "sleep", r#"mkdir "$HOME/.Trash" || kill "$PPID""#);

    let output = host_command(&first_login_command("user").argv, Some(home))
        .env("HOME", home)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(home.join(".Trash").is_dir(), "the wait ended with no Trash");
}
