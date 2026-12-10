use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::recipe::{Setting, Shell, UacMode};
use crate::{Command, ErrorKind, RunAs};

/// VZ's stop request opens loginwindow's Shut Down dialog, which nothing headless answers; `shutdown` needs root.
#[skuld::test]
fn the_shutdown_command_runs_shutdown_as_root() {
    let command = MacosGuest.shutdown_command();
    assert_eq!(command.argv, ["shutdown", "-h", "now"]);
    assert_eq!(command.run_as, RunAs::Elevated);
    assert_eq!(command.cwd, None);
}

/// A volume mounted where the user cannot look it up is flushed too.
#[skuld::test]
fn the_flush_runs_as_root() {
    assert_eq!(MacosGuest.flush_command().run_as, RunAs::Elevated);
}

#[skuld::test]
fn a_macos_guest_refuses_every_setting_naming_itself_and_the_setting() {
    let error = MacosGuest
        .setting_command(&Setting::Uac(UacMode::AutoApprove))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Recipe);
    assert_eq!(error.message(), "a macos guest does not have the setting `set.uac`");
}

#[skuld::test]
fn shell_argv_runs_bash_by_default_and_has_no_cmd() {
    let argv = |shell, script| MacosGuest.shell_argv(shell, script).unwrap();
    assert_eq!(argv(None, "echo hi"), ["bash", "-c", "echo hi"]);
    assert_eq!(argv(Some(Shell::Sh), "echo hi"), ["sh", "-c", "echo hi"]);
    let error = MacosGuest.shell_argv(Some(Shell::Cmd), "dir").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Recipe);
    assert_eq!(error.message(), "the shell `cmd` does not exist in a macOS guest");
}

/// Measured on adjutant (macOS 27.2.1, Apple's OpenSSH 10.5p1 and Homebrew's 10.6): sshd ends the connection when an
/// exec request's command is 262122 bytes or longer; 262121 bytes run. The kernel's limit, ARG_MAX, is 1 MiB.
#[skuld::test]
fn a_shell_line_longer_than_sshd_takes_is_a_usage_error_naming_sshd() {
    const LONGEST_LINE: usize = 262_121;
    for run_as in [RunAs::User, RunAs::Elevated] {
        let sized = |padding: usize| Command {
            run_as,
            ..Command::new(["true", &"a".repeat(padding)])
        };
        let overhead = MacosGuest.wrap(&sized(0)).unwrap().len();
        let fits = MacosGuest.wrap(&sized(LONGEST_LINE - overhead)).unwrap();
        assert_eq!(fits.len(), LONGEST_LINE, "{run_as:?}");

        let error = MacosGuest.wrap(&sized(LONGEST_LINE - overhead + 1)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{run_as:?}");
        assert_eq!(
            error.message(),
            "the command is 262122 bytes as a shell command line, but the guest's sshd refuses a command line over \
             262121 bytes (quoting makes the line longer than the command)",
            "{run_as:?}"
        );
    }
}
