//! Telling from the seed daemon's report whether a boot has finished.

use crate::exit::{ExitStatus, Output};
use crate::guest::Readiness;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;

/// Prints the seed daemon's report of this boot ([`super::seed::STATUS_FILE`]): `applied`, or what failed.
pub(super) const SEED_STATUS: &str = "cat /var/run/devvm/seed-status";

/// Reads the reply of [`SEED_STATUS`]. A complete `applied` report is readiness. A report a loss cut short (`cat`
/// exited 0, and the report is empty or has no final line end) is an error of the loss's kind that names it. Anything
/// else is an `io` error that quotes the report, or names the exit and stderr when there is no report, and names any
/// loss as a step.
pub(super) fn readiness(output: &Output) -> Result<Readiness> {
    let report = output.stdout_lossy();
    let exited_0 = output.status == ExitStatus::Code(0);
    if exited_0 && report == "applied\n" {
        return Ok(Readiness::Ready);
    }
    let mut facts = Vec::new();
    if !exited_0 {
        facts.push(output.status.describe());
    }
    let stderr = output.stderr_lossy();
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        facts.push(format!("stderr: {stderr}"));
    }
    let facts = if facts.is_empty() {
        String::new()
    } else {
        format!(": {}", facts.join("; "))
    };
    let sentence = |headline: &str| format!("the guest did not apply its seed: {headline} (`{SEED_STATUS}`{facts})");
    if let Some(loss) = &output.loss
        && exited_0
        && !report.ends_with('\n')
    {
        return Err(Error::naming(loss.kind(), loss, |loss| {
            sentence(&format!("the output was lost ({loss})"))
        }));
    }
    let report = report.trim();
    let headline = if report.is_empty() {
        "its boot daemon left no report"
    } else {
        report
    };
    let error = Error::new(ErrorKind::Io, sentence(headline));
    Err(match &output.loss {
        Some(loss) => error.with_step_naming(loss, |loss| format!("the output was lost ({loss})")),
        None => error,
    })
}
