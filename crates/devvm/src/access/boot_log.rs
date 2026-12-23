//! What the serial log of a booting guest says about a boot that cannot finish.

use std::path::Path;

use crate::progress::strip_ansi;
use crate::serial_log::{LINE_ENDS, LogFollower};

#[cfg(test)]
#[path = "boot_log_tests.rs"]
mod boot_log_tests;

/// The marker of a failed Windows boot task, which the error's text follows on the same line. The task sends it last,
/// and only when no restart or shutdown is due. It is not run again in the same boot, so sshd, which only the task
/// starts, never comes.
pub(crate) const BOOT_TASK_FAILED: &str = "DEVVM-BOOT-FAILED=";

/// The start of the last line of a Linux panic. In `kernel/panic.c` (`panic` in 5.4, `vpanic` in 6.18),
/// `pr_emerg("---[ end Kernel panic - not syncing: %s ]---\n", buf)` comes after the branch that reboots
/// (`panic_timeout != 0`) and after the jump to a crash kernel, and only an endless loop follows it. The opening line,
/// `Kernel panic - not syncing: ...`, is also printed by a kernel that then reboots.
const PANIC_END: &str = "---[ end Kernel panic - not syncing: ";

/// Why a boot cannot finish, by the guest's console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeadEnd {
    /// The firmware found nothing to boot and waits at the prompt of the UEFI shell.
    FirmwareShell,
    /// The kernel panicked and stopped; its reason.
    KernelPanic(String),
    /// The Windows boot task failed; its error.
    BootTaskFailed(String),
}

impl std::fmt::Display for DeadEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeadEnd::FirmwareShell => f.write_str(
                "the guest's firmware stopped at the UEFI shell: it found nothing to boot (devvm boots UEFI only)",
            ),
            DeadEnd::KernelPanic(why) => write!(f, "the guest kernel panicked: {why}"),
            DeadEnd::BootTaskFailed(why) => write!(f, "the guest's boot task failed: {why}"),
        }
    }
}

impl std::error::Error for DeadEnd {}

/// The part of a serial log that one boot writes, read as it grows.
#[derive(Debug)]
pub(crate) struct BootLog {
    log: LogFollower,
    found: Option<DeadEnd>,
}

impl BootLog {
    /// The boot that writes the log at `path` from its byte `from` on.
    pub(crate) fn new(path: &Path, from: u64) -> BootLog {
        BootLog {
            log: LogFollower::new(path, from),
            found: None,
        }
    }

    /// Takes in what is new; `Some` once the log shows a dead end, the first one. A log that is not there yet shows
    /// none. An error is a read that failed, which says nothing about the boot.
    pub(crate) fn poll(&mut self) -> std::io::Result<Option<DeadEnd>> {
        if self.found.is_none() {
            let lines = self.log.finished_lines()?;
            self.found = String::from_utf8_lossy(&lines)
                .split(LINE_ENDS)
                .find_map(dead_end_of)
                .or_else(|| {
                    is_shell_prompt(&String::from_utf8_lossy(self.log.unfinished())).then_some(DeadEnd::FirmwareShell)
                });
        }
        Ok(self.found.clone())
    }
}

/// The dead end a finished `line` states.
fn dead_end_of(line: &str) -> Option<DeadEnd> {
    let line = strip_ansi(line);
    if let Some(why) = line.strip_prefix(BOOT_TASK_FAILED) {
        return Some(DeadEnd::BootTaskFailed(why.trim().to_owned()));
    }
    let why = after_kernel_prefixes(&line).strip_prefix(PANIC_END)?.trim_end();
    Some(DeadEnd::KernelPanic(
        why.strip_suffix(" ]---").unwrap_or(why).to_owned(),
    ))
}

/// `line` without what the kernel writes before a message: the time, `[    1.234567]`, and the task or processor,
/// `[    T1]` or `[    C0]`.
fn after_kernel_prefixes(line: &str) -> &str {
    let mut rest = line.trim_start();
    while let Some((prefix, after)) = rest.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        if !prefix.chars().all(|c| c.is_ascii_digit() || " .TC".contains(c)) {
            break;
        }
        rest = after.trim_start();
    }
    rest
}

/// Whether `line`, the last of the log and unfinished, is the prompt at which the UEFI shell waits for a command: the
/// cursor set to a position, colours, then `Shell>` or the current directory (`FS0:\>`). In edk2's
/// `ShellPkg/Application/Shell/Shell.c`, `DoShellPrompt` sets the cursor before that prompt. The echo of a command of
/// `startup.nsh`, which may boot the guest, prints the same prompt without setting it (`RunScriptFileHandle`) and then
/// the command, so a read between the two sees the prompt last too.
fn is_shell_prompt(line: &str) -> bool {
    let Some(('H', mut rest)) = control_sequence(line) else {
        return false;
    };
    while let Some(('m', after)) = control_sequence(rest) {
        rest = after;
    }
    let prompt = strip_ansi(rest);
    let prompt = prompt.trim_end();
    prompt == "Shell>"
        || prompt
            .split_once(":\\")
            .is_some_and(|(volume, path)| volume.chars().all(|c| c.is_ascii_alphanumeric()) && path.ends_with('>'))
}

/// The final letter of the control sequence `text` starts with (`ESC [`, digits and semicolons, a letter), and what
/// follows it.
fn control_sequence(text: &str) -> Option<(char, &str)> {
    let rest = text
        .strip_prefix("\x1b[")?
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
    let last = rest.chars().next().filter(char::is_ascii_alphabetic)?;
    Some((last, &rest[1..]))
}
