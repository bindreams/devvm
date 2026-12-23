//! The console of a Linux guest whose kernel panicked.

use crate::access::boot_log::DeadEnd;

#[cfg(test)]
#[path = "panic_tests.rs"]
mod panic_tests;

/// The start of the last line of a Linux panic. Only an endless loop follows it (`kernel/panic.c`), while the opening
/// line, `Kernel panic - not syncing:`, is also printed by a kernel that then reboots.
const PANIC_END: &str = "---[ end Kernel panic - not syncing: ";

/// The panic whose last line is `line`.
pub(super) fn dead_end_of(line: &str) -> Option<DeadEnd> {
    let why = after_kernel_prefixes(line).strip_prefix(PANIC_END)?.trim_end();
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
