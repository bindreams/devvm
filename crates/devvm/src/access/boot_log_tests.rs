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
    BootLog::new(&log, 0).poll().unwrap()
}

#[skuld::test]
fn the_uefi_prompt_as_the_last_line_is_a_dead_end(#[fixture(unicode_home)] home: &Path) {
    // The last two are of a shell whose `startup.nsh` chose a file system and ended.
    for prompt in [
        PROMPT,
        "\x1b[08;01HShell> ",
        "\x1b[08;01HShell>",
        "\x1b[08;01H\x1b[1m\x1b[33m\x1b[40mFS0:\\> \x1b[0m\x1b[37m\x1b[40m",
        "\x1b[008;001HFS0:\\EFI\\BOOT\\> ",
    ] {
        assert_eq!(
            dead_end_in(home, &format!("{NOTHING_TO_BOOT}{prompt}")),
            Some(DeadEnd::FirmwareShell),
            "{prompt:?}"
        );
    }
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
    assert_eq!(dead_end_in(home, &format!("{NOTHING_TO_BOOT}{echo}")), None);
    // After a `cls` of the script, which clears the screen and then sets the cursor.
    assert_eq!(dead_end_in(home, &format!("cls\r\n\x1b[2J\x1b[01;01H{echo}")), None);
}

#[skuld::test]
fn a_prompt_split_across_two_polls_is_found_when_complete(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let mut boot = BootLog::new(&log, 0);
    append(&log, format!("{NOTHING_TO_BOOT}\x1b[08;01H\x1b[1mShe").as_bytes());
    assert_eq!(boot.poll().unwrap(), None);

    append(&log, b"ll> ");

    assert_eq!(boot.poll().unwrap(), Some(DeadEnd::FirmwareShell));
}

#[skuld::test]
fn the_closing_panic_line_is_a_dead_end_naming_the_reason(#[fixture(unicode_home)] home: &Path) {
    let line = "---[ end Kernel panic - not syncing: Attempted to kill init! exitcode=0x00000100 ]---";
    for before in [
        "",
        "[    2.718281] ",
        "[    2.718281][    T1] ",
        "[    2.718281][   C0] ",
    ] {
        let end = dead_end_in(home, &format!("Booting\r\n{before}{line}\r\n"));

        assert_eq!(
            end,
            Some(DeadEnd::KernelPanic(
                "Attempted to kill init! exitcode=0x00000100".to_owned()
            )),
            "{before:?}"
        );
        assert_eq!(
            end.unwrap().to_string(),
            "the guest kernel panicked: Attempted to kill init! exitcode=0x00000100"
        );
    }
}

/// A kernel with `panic=5` reboots after the opening line.
#[skuld::test]
fn the_opening_panic_line_alone_is_no_verdict(#[fixture(unicode_home)] home: &Path) {
    let console = "[    2.7] Kernel panic - not syncing: VFS: Unable to mount root fs on unknown-block(0,0)\r\n\
                   [    2.8] Rebooting in 5 seconds..\r\n";
    assert_eq!(dead_end_in(home, console), None);
}

#[skuld::test]
fn a_failed_windows_boot_task_is_a_dead_end_naming_the_error(#[fixture(unicode_home)] home: &Path) {
    let end = dead_end_in(
        home,
        "DEVVM-SEED-WRITTEN=x\n\nDEVVM-BOOT-FAILED=\x1b[31;1mResize-Partition: \x1b[0mnot enough space\n",
    );

    assert_eq!(
        end,
        Some(DeadEnd::BootTaskFailed("Resize-Partition: not enough space".to_owned()))
    );
    assert_eq!(
        end.unwrap().to_string(),
        "the guest's boot task failed: Resize-Partition: not enough space"
    );
}

#[skuld::test]
fn the_words_inside_another_line_are_no_verdict(#[fixture(unicode_home)] home: &Path) {
    for console in [
        "say ---[ end Kernel panic - not syncing: x ]---\r\n",
        "[user] ---[ end Kernel panic - not syncing: x ]---\r\n",
        "---[ end trace 0000000000000000 ]---\r\n",
        "say DEVVM-BOOT-FAILED=x\r\n",
        "DEVVM-WARNING=DEVVM-BOOT-FAILED=x\r\n",
        "\x1b[08;01Hmy Shell> ",
        "\x1b[08;01H<b>FS0:\\</b> ",
        // A macOS guest's.
        "panic(cpu 0 caller 0xfffffe0012345678): initproc exited -- exit reason namespace 2\r\n",
    ] {
        assert_eq!(dead_end_in(home, console), None, "{console:?}");
    }
}

#[skuld::test]
fn a_line_still_being_written_is_no_verdict(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let mut boot = BootLog::new(&log, 0);
    append(&log, b"DEVVM-BOOT-FAILED=the disk");
    assert_eq!(boot.poll().unwrap(), None);

    append(&log, b" is full\n");

    assert_eq!(
        boot.poll().unwrap(),
        Some(DeadEnd::BootTaskFailed("the disk is full".to_owned()))
    );
}

#[skuld::test]
fn an_empty_or_missing_log_has_no_dead_end(#[fixture(unicode_home)] home: &Path) {
    assert_eq!(BootLog::new(&home.join("serial.log"), 0).poll().unwrap(), None);
    assert_eq!(dead_end_in(home, ""), None);
}

#[skuld::test]
fn a_read_that_fails_is_an_error_not_a_verdict(#[fixture(unicode_home)] home: &Path) {
    // A directory where the log should be: opening or reading it fails on every host.
    BootLog::new(home, 0).poll().unwrap_err();
}
