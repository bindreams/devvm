use std::path::Path;

use super::{BootLog, DeadEnd};
use crate::serial_log::serial_log_tests::append;
use crate::test_support::fixtures::unicode_home;

/// The end of the console of a machine with a blank disk (edk2 in QEMU, x86-64), and the prompt after it.
const NOTHING_TO_BOOT: &str = "\x1b[07;01HPress \x1b[1m\x1b[37m\x1b[40mESC\x1b[0m\x1b[37m\x1b[40m in 1 seconds to skip \
                               \x1b[1m\x1b[33m\x1b[40mstartup.nsh\x1b[0m\x1b[37m\x1b[40m or any other key to continue.\r\n";
const PROMPT: &str = "\x1b[08;01H\x1b[1m\x1b[33m\x1b[40mShell> \x1b[0m\x1b[37m\x1b[40m";

/// The dead end of a boot whose whole console is `console`.
fn dead_end_in(home: &Path, console: &str) -> Option<DeadEnd> {
    let log = home.join("serial.log");
    std::fs::write(&log, console).unwrap();
    BootLog::new(&log, |_| None).poll().unwrap()
}

#[skuld::test]
fn the_uefi_prompt_directly_after_the_countdown_is_a_dead_end(#[fixture(unicode_home)] home: &Path) {
    for prompt in [PROMPT, "\x1b[08;01HShell> ", "\x1b[008;001HShell>"] {
        assert_eq!(
            dead_end_in(home, &format!("{NOTHING_TO_BOOT}{prompt}")),
            Some(DeadEnd::FirmwareShell),
            "{prompt:?}"
        );
    }
}

/// A `startup.nsh` ran, and may go on: its programs can leave the console as the prompt does.
#[skuld::test]
fn a_prompt_after_the_output_of_a_startup_script_is_not_a_dead_end(#[fixture(unicode_home)] home: &Path) {
    let fs0 = PROMPT.replace("Shell>", "FS0:\\>");
    for output in [
        "Shell> first.efi\r\n",
        "Shell> first.efi\r\n\x1b[05;01H",
        "\r\n",
        "\n",
        "text",
        "\x1b[2J",
        "\x1b[2J\x1b[01;01H",
        "\x1b[05;01H",
    ] {
        for prompt in [PROMPT, &fs0] {
            assert_eq!(
                dead_end_in(home, &format!("{NOTHING_TO_BOOT}{output}{prompt}")),
                None,
                "{output:?} {prompt:?}"
            );
        }
    }
    assert_eq!(dead_end_in(home, PROMPT), None);
}

#[skuld::test]
fn a_prompt_that_the_log_goes_on_after_is_not_a_dead_end(#[fixture(unicode_home)] home: &Path) {
    for after in ["fs0:\\boot.efi", "\r\n", "\r\nBdsDxe: loading Boot0001"] {
        assert_eq!(
            dead_end_in(home, &format!("{NOTHING_TO_BOOT}{PROMPT}{after}")),
            None,
            "{after:?}"
        );
    }
}

/// The shell echoes a command of `startup.nsh` in two writes; this is the log between them.
#[skuld::test]
fn the_echo_of_a_startup_script_is_not_a_dead_end(#[fixture(unicode_home)] home: &Path) {
    let echo = "\x1b[1m\x1b[33m\x1b[40mShell> \x1b[0m\x1b[37m\x1b[40m";
    // The second is after a hidden `@cls`, which clears the screen and then sets the cursor.
    for before in ["", "\x1b[2J\x1b[01;01H"] {
        assert_eq!(
            dead_end_in(home, &format!("{NOTHING_TO_BOOT}{before}{echo}")),
            None,
            "{before:?}"
        );
    }
}

#[skuld::test]
fn a_prompt_is_found_wherever_a_poll_cuts_the_console(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let console = format!("BdsDxe: starting\r\n{NOTHING_TO_BOOT}{PROMPT}");
    for cut in 0..console.len() {
        std::fs::write(&log, &console[..cut]).unwrap();
        let mut boot = BootLog::new(&log, |_| None);
        boot.poll().unwrap();
        append(&log, &console.as_bytes()[cut..]);

        assert_eq!(boot.poll().unwrap(), Some(DeadEnd::FirmwareShell), "cut at {cut}");
    }
}

#[skuld::test]
fn the_words_inside_another_line_are_no_prompt(#[fixture(unicode_home)] home: &Path) {
    for console in ["\x1b[08;01Hmy Shell> ", "\x1b[08;01H<b>FS0:\\</b> "] {
        let console = format!("{NOTHING_TO_BOOT}{console}");
        assert_eq!(dead_end_in(home, &console), None, "{console:?}");
    }
}

/// The dead end of a guest that writes `STOPPED: ` and its reason.
fn stopped(line: &str) -> Option<DeadEnd> {
    Some(DeadEnd::KernelPanic(line.strip_prefix("STOPPED: ")?.to_owned()))
}

#[skuld::test]
fn a_finished_line_is_the_guests_to_judge_without_its_escape_sequences(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    append(&log, b"booting\r\nSTOPPED: \x1b[31;1mno \x1b[0mdisk\r\nmore\r\n");

    assert_eq!(
        BootLog::new(&log, stopped).poll().unwrap(),
        Some(DeadEnd::KernelPanic("no disk".to_owned()))
    );
}

#[skuld::test]
fn a_line_still_being_written_is_no_verdict(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let mut boot = BootLog::new(&log, stopped);
    append(&log, b"STOPPED: the disk");
    assert_eq!(boot.poll().unwrap(), None);

    append(&log, b" is full\n");

    assert_eq!(
        boot.poll().unwrap(),
        Some(DeadEnd::KernelPanic("the disk is full".to_owned()))
    );
}

#[skuld::test]
fn an_empty_or_missing_log_has_no_dead_end(#[fixture(unicode_home)] home: &Path) {
    assert_eq!(BootLog::new(&home.join("serial.log"), |_| None).poll().unwrap(), None);
    assert_eq!(dead_end_in(home, ""), None);
}

#[skuld::test]
fn a_read_that_fails_is_an_error_not_a_verdict(#[fixture(unicode_home)] home: &Path) {
    // A directory where the log should be: opening or reading it fails on every host.
    BootLog::new(home, |_| None).poll().unwrap_err();
}
