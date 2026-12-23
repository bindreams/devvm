use crate::GuestKind;
use crate::access::boot_log::DeadEnd;
use crate::guest::GuestOs;
use crate::guest::linux::LinuxGuest;
use crate::guest::macos::MacosGuest;
use crate::guest::windows::WindowsGuest;

const PANIC: &str = "---[ end Kernel panic - not syncing: Attempted to kill init! exitcode=0x00000100 ]---";

#[skuld::test]
fn the_closing_panic_line_is_a_dead_end_naming_the_reason() {
    for before in [
        "",
        "[    2.718281] ",
        "[    2.718281][    T1] ",
        "[    2.718281][   C0] ",
    ] {
        let end = (LinuxGuest.dead_end_of())(&format!("{before}{PANIC}")).unwrap_or_else(|| panic!("{before:?}"));

        assert_eq!(
            end,
            DeadEnd::KernelPanic("Attempted to kill init! exitcode=0x00000100".to_owned())
        );
        assert_eq!(
            end.to_string(),
            "the guest kernel panicked: Attempted to kill init! exitcode=0x00000100"
        );
    }
}

#[skuld::test]
fn any_other_line_of_a_linux_console_is_no_dead_end() {
    for line in [
        "",
        // A kernel with `panic=5` reboots after this line.
        "[    2.7] Kernel panic - not syncing: VFS: Unable to mount root fs on unknown-block(0,0)",
        "[    2.8] Rebooting in 5 seconds..",
        "say ---[ end Kernel panic - not syncing: x ]---",
        "[user] ---[ end Kernel panic - not syncing: x ]---",
        "---[ end trace 0000000000000000 ]---",
    ] {
        assert_eq!((LinuxGuest.dead_end_of())(line), None, "{line:?}");
    }
}

#[skuld::test]
fn no_line_ends_the_boot_of_another_guest() {
    let guests: [(GuestKind, &dyn GuestOs); 2] = [(GuestKind::Windows, &WindowsGuest), (GuestKind::Macos, &MacosGuest)];
    for (kind, guest) in guests {
        for line in [PANIC, "DEVVM-BOOT-FAILED=the disk is full"] {
            assert_eq!((guest.dead_end_of())(line), None, "{kind:?}: {line:?}");
        }
    }
}
