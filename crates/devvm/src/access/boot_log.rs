//! What the serial log of a booting guest says about a boot that cannot finish.

use std::path::Path;

use crate::progress::strip_ansi;
use crate::serial_log::{LINE_ENDS, LogFollower};

#[cfg(test)]
#[path = "boot_log_tests.rs"]
mod boot_log_tests;

/// Why a boot cannot finish, by the guest's console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeadEnd {
    /// The firmware found nothing to boot and waits at the prompt of the UEFI shell.
    FirmwareShell,
    /// The kernel panicked and stopped; its reason.
    KernelPanic(String),
}

impl std::fmt::Display for DeadEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeadEnd::FirmwareShell => f.write_str(
                "the guest's firmware stopped at the UEFI shell: it found nothing to boot (devvm boots UEFI only)",
            ),
            DeadEnd::KernelPanic(why) => write!(f, "the guest kernel panicked: {why}"),
        }
    }
}

impl std::error::Error for DeadEnd {}

/// The serial log of one boot, read as it grows.
pub(crate) struct BootLog {
    log: LogFollower,
    /// The last finished line with its line end, which can arrive in two reads.
    last_line: String,
    dead_end_of: fn(&str) -> Option<DeadEnd>,
    found: Option<DeadEnd>,
}

impl BootLog {
    /// The boot that writes the log at `path`. `dead_end_of` is the guest's
    /// ([`GuestOs::dead_end_of`](crate::guest::GuestOs::dead_end_of)); the UEFI shell is a dead end of every guest.
    pub(crate) fn new(path: &Path, dead_end_of: fn(&str) -> Option<DeadEnd>) -> BootLog {
        BootLog {
            log: LogFollower::new(path),
            last_line: String::new(),
            dead_end_of,
            found: None,
        }
    }

    /// Takes in what is new; `Some` once the log shows a dead end, the first one. A log that is not there yet shows
    /// none. An error is a read that failed, which says nothing about the boot.
    pub(crate) fn poll(&mut self) -> std::io::Result<Option<DeadEnd>> {
        if self.found.is_none() {
            let lines = self.log.finished_lines()?;
            let lines = String::from_utf8_lossy(&lines);
            self.last_line.push_str(&lines);
            self.last_line = last_line(&self.last_line).to_owned();
            self.found = lines
                .split(LINE_ENDS)
                .find_map(|line| (self.dead_end_of)(&strip_ansi(line)))
                .or_else(|| self.is_at_the_shell().then_some(DeadEnd::FirmwareShell));
        }
        Ok(self.found.clone())
    }

    /// Whether the firmware waits at the UEFI shell because it found nothing to run, a `startup.nsh` included.
    fn is_at_the_shell(&self) -> bool {
        self.last_line
            .strip_suffix("\r\n")
            .is_some_and(|line| strip_ansi(line).ends_with(COUNTDOWN_END))
            && is_shell_prompt(&String::from_utf8_lossy(self.log.unfinished()))
    }
}

/// How the line ends on which the UEFI shell counts down to its startup script.
const COUNTDOWN_END: &str = "to skip startup.nsh or any other key to continue.";

/// Whether `line`, unfinished and directly after the countdown, is the prompt at which the UEFI shell waits for a
/// command: a cursor position, then `Shell>` in colours. No `startup.nsh` ran then, since the echo of its first command
/// is the same prompt without the position; the exception is a script whose commands so far were hidden (`@`) and wrote
/// nothing but a cursor position.
fn is_shell_prompt(line: &str) -> bool {
    let Some(mut rest) = line.strip_prefix("\x1b[").and_then(|sequence| after(sequence, 'H')) else {
        return false;
    };
    let mut text = String::new();
    while let Some((before, sequence)) = rest.split_once("\x1b[") {
        text.push_str(before);
        let Some(colored) = after(sequence, 'm') else {
            return false;
        };
        rest = colored;
    }
    text.push_str(rest);
    text.trim_end() == "Shell>"
}

/// What follows an escape sequence of numbers that ends with `end`; `sequence` starts after its `ESC[`.
fn after(sequence: &str, end: char) -> Option<&str> {
    sequence
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
        .strip_prefix(end)
}

/// The last line of `text`, which ends with a line end, with that line end.
fn last_line(text: &str) -> &str {
    let line = text.strip_suffix('\n').unwrap_or(text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    &text[line.rfind(LINE_ENDS).map_or(0, |end| end + 1)..]
}
