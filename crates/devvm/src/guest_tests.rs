use std::path::Path;

use secrecy::SecretString;

use crate::backend::{KillOutcome, process_remains_text};
use crate::guest::fake::FakeGuests;
use crate::guest::{Guests, SeedKeys, after_kill};
use crate::recipe::Shell;
use crate::{Error, ErrorKind, GuestKind, Result};

#[skuld::test]
fn a_linux_guest_wraps_a_script_for_its_shell_and_refuses_cmd() {
    let os = FakeGuests.os(GuestKind::Linux).unwrap();
    let argv = |shell, script| os.shell_argv(shell, script).unwrap();
    assert_eq!(argv(None, "echo hi"), ["bash", "-c", "echo hi"]);
    assert_eq!(argv(Some(Shell::Bash), "echo hi"), ["bash", "-c", "echo hi"]);
    assert_eq!(argv(Some(Shell::Sh), "echo hi"), ["sh", "-c", "echo hi"]);
    assert_eq!(
        argv(Some(Shell::Pwsh), "Write-Output hi"),
        ["pwsh", "-NoProfile", "-Command", "Write-Output hi"]
    );
    let error = os.shell_argv(Some(Shell::Cmd), "dir").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Recipe);
    assert!(error.message().contains("cmd"), "{}", error.message());
}

#[skuld::test]
fn user_path_undoes_sftp_path() {
    let drive = FakeGuests.os_on_drive(GuestKind::Windows, "Z:");
    let root = std::path::Path::new("/srv/jail");
    let rooted = FakeGuests.os_rooted_at(GuestKind::Linux, root);
    for guest in [&drive, &rooted, &FakeGuests.os(GuestKind::Linux).unwrap()] {
        let typed: &[&str] = if std::ptr::eq(guest, &drive) {
            &["Z:/", "Z:/a", "Z:/a/b.txt"]
        } else {
            &["/", "/a", "/a/b.txt"]
        };
        for typed in typed {
            let sent = guest.sftp_path(typed, "/home");
            assert_eq!(guest.user_path(&sent), *typed, "{typed} was sent as {sent}");
        }
    }
    // A path the server reports from outside the root stays as it is.
    assert_eq!(rooted.user_path("/srv/jailbreak/a"), "/srv/jailbreak/a");
}

#[skuld::test]
fn debug_output_of_the_seed_keys_does_not_hold_the_private_key() {
    let keys = SeedKeys {
        client_public: "ssh-ed25519 CLIENT-PUBLIC".to_owned(),
        host_private: SecretString::from("HOST-PRIVATE-KEY-TEXT"),
        host_public: "ssh-ed25519 HOST-PUBLIC".to_owned(),
    };
    let shown = format!("{keys:?}");
    assert!(!shown.contains("HOST-PRIVATE-KEY-TEXT"), "{shown}");
    assert!(
        shown.contains("CLIENT-PUBLIC") && shown.contains("HOST-PUBLIC"),
        "{shown}"
    );
}

#[skuld::test]
fn the_fake_windows_guests_setting_is_the_real_ones_script_carried_by_a_shell_the_test_server_runs() {
    use crate::RunAs;
    use crate::recipe::{Setting, UacMode};
    let command = FakeGuests
        .os(GuestKind::Windows)
        .unwrap()
        .setting_command(&Setting::Uac(UacMode::AutoApprove))
        .unwrap();
    assert_eq!(command.run_as, RunAs::Elevated);
    assert_eq!(command.argv[..2], ["sh", "-c"]);
    for part in ["'SSH_BROKER_ELEVATION'", "'auto-approve'", "'Machine'"] {
        assert!(command.argv[2].contains(part), "{part}: {:?}", command.argv);
    }
}

/// The serial log of the killed VM.
fn log() -> &'static Path {
    Path::new("/x/serial.log")
}

#[skuld::test]
fn a_failed_launch_stays_the_headline_when_the_kill_failed_too() {
    let outcome: Result<()> = Err(Error::new(ErrorKind::Unavailable, "the guest failed to build the base"));

    let kill = Error::new(ErrorKind::Io, "cannot kill the VM").with_serial_log("/x/serial.log");

    let error = after_kill(outcome, Err(kill), log()).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(
        error.message(),
        "the guest failed to build the base; cleaning up failed as well, so a VM process that may still run remains \
         (io: cannot kill the VM) (serial log: /x/serial.log)"
    );
    assert_eq!(error.serial_log(), Some(Path::new("/x/serial.log")), "{error}");
}

#[skuld::test]
fn a_launch_that_went_well_is_the_kills_error_when_the_kill_failed() {
    let error = after_kill(Ok(5), Err(Error::new(ErrorKind::Io, "cannot kill the VM")), log()).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(error.message(), "cannot kill the VM");
}

#[skuld::test]
fn a_kill_that_worked_leaves_the_outcome_as_it_was() {
    assert_eq!(after_kill(Ok(5), Ok(KillOutcome::Ended), log()).unwrap(), 5);
    let failed: Result<()> = Err(Error::new(ErrorKind::Unavailable, "failed"));
    let error = after_kill(failed, Ok(KillOutcome::Ended), log()).unwrap_err();
    assert_eq!(error.message(), "failed");
}

#[skuld::test]
fn a_kill_that_leaves_the_hosts_process_is_named_and_no_success() {
    let remains = Ok(KillOutcome::ProcessRemains);
    let failed: Result<()> = Err(Error::new(ErrorKind::Unavailable, "failed"));

    let after_failure = after_kill(failed, remains, log()).unwrap_err();
    let after_success = after_kill(Ok(5), Ok(KillOutcome::ProcessRemains), log()).unwrap_err();

    let text = process_remains_text(log(), None);
    assert!(after_failure.message().starts_with("failed"), "{after_failure}");
    assert!(after_failure.message().contains(&text), "{after_failure}");
    assert!(after_success.message().contains(&text), "{after_success}");
}

#[skuld::test]
fn an_error_that_names_the_log_the_hosts_process_holds_does_not_repeat_its_path() {
    let failed: Result<()> = Err(Error::new(ErrorKind::Unavailable, "failed").with_serial_log(log()));

    let error = after_kill(failed, Ok(KillOutcome::ProcessRemains), log()).unwrap_err();

    let path = log().display().to_string();
    assert_eq!(error.message().matches(&path).count(), 1, "{error}");
    assert!(
        error
            .message()
            .contains("macOS's process for it still holds its serial log"),
        "{error}"
    );
}
