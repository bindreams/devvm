use super::{SSHD_CONFIG, SSHD_EXE};
use crate::RunAs;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::wrap::literal;
use crate::recipe::{Setting, UacMode};

#[skuld::test]
fn uac_auto_approve_is_an_elevated_command_that_pins_the_brokers_variable_in_sshds_configuration() {
    let command = WindowsGuest
        .setting_command(&Setting::Uac(UacMode::AutoApprove))
        .unwrap();

    assert_eq!(command.run_as, RunAs::Elevated);
    assert_eq!(command.cwd, None);
    // The script is a literal in the command, so its quotes are doubled.
    let script = command.argv.last().unwrap().replace("''", "'");
    for text in [
        "SSH_BROKER_ELEVATION=auto-approve",
        &literal(SSHD_CONFIG),
        &literal(SSHD_EXE),
    ] {
        assert!(script.contains(text), "{text}: {script}");
    }
    assert!(
        !script.contains("ConsentPromptBehaviorAdmin"),
        "UAC's policy stays as it is: {script}"
    );
    assert!(WindowsGuest.wrap(&command).is_ok(), "the script fits a command line");
}
