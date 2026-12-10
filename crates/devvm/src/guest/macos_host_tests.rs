//! The macOS guest's commands run on a macOS host, which has the same `sysctl` and `sync`.

use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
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

#[skuld::test]
fn the_flush_runs_as_the_user_and_exits_zero() {
    stdout_of(&MacosGuest.flush_command());
}
