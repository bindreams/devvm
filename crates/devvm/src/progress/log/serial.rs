//! Copies of serial logs that outlive their guests.

use std::path::{Path, PathBuf};

use super::{extend_copy, keep_copy};
use crate::Error;
use crate::store::layers::Clock;

#[cfg(test)]
#[path = "serial_tests.rs"]
mod serial_tests;

/// [`copy_serial_log`], with the last lines of `serial` added to the error.
pub(crate) fn keep_serial_log(
    logs: &Path,
    clock: &dyn Clock,
    serial: &Path,
    last: &mut Option<PathBuf>,
    warn: &mut dyn FnMut(&str),
    error: Error,
) -> Error {
    copy_serial_log(logs, clock, serial, last, warn, error).with_log_tail("the serial log", serial)
}

/// `error` of the guest whose serial log is `serial`: the log copied to `logs` ([`keep_copy`]) and the error's path set
/// to the copy. A failed copy is added to the error, after the original failure; the error then names the earlier copy,
/// if any. The error for a log that is not there names none.
///
/// `last` is this launch's earlier copy, if any: it is extended ([`extend_copy`]) or, if it cannot be, replaced by a new
/// one, with a warning when that is for an error. On return it is the copy the error names, or `None` when there is none.
///
/// Call it while no one can remove or replace `serial`: for an instance's log, under its op lock.
pub(crate) fn copy_serial_log(
    logs: &Path,
    clock: &dyn Clock,
    serial: &Path,
    last: &mut Option<PathBuf>,
    warn: &mut dyn FnMut(&str),
    error: Error,
) -> Error {
    let earlier = last.take();
    let extended = earlier.clone().filter(|copy| {
        extend_copy(copy, serial).unwrap_or_else(|e| {
            warn(&e.to_string());
            false
        })
    });
    let copy = match extended {
        Some(copy) => Ok(Some(copy)),
        None => keep_copy(logs, clock, serial, warn),
    };
    match copy {
        Ok(Some(copy)) => {
            *last = Some(copy.clone());
            error.with_serial_log(copy)
        }
        Ok(None) => error.without_serial_log(),
        Err(e) => {
            *last = earlier.filter(|copy| copy.is_file());
            // The guest may be removed next, and its log with it.
            let error = match last {
                Some(copy) => error.with_serial_log(&*copy),
                None => error.without_serial_log(),
            };
            error.with_step(format_args!("the serial log was not kept: {e}"))
        }
    }
}

/// [`keep_serial_log`] or [`copy_serial_log`].
pub(crate) type KeepLog = fn(&Path, &dyn Clock, &Path, &mut Option<PathBuf>, &mut dyn FnMut(&str), Error) -> Error;
