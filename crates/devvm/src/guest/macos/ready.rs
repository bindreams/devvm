//! Telling from the seed daemon's report whether a boot has finished.

use crate::exit::{ExitStatus, Output};
use crate::guest::Readiness;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;

/// Prints the seed daemon's report of this boot ([`super::seed::STATUS_FILE`]): `applied`, or what failed.
pub(super) const SEED_STATUS: &str = "cat /var/run/devvm/seed-status";

/// Reads the reply of [`SEED_STATUS`]. A complete `applied` report is readiness; anything else is an error that quotes
/// the report, or names the exit, stderr and any loss when there is no report.
pub(super) fn readiness(output: &Output) -> Result<Readiness> {
    let report = output.stdout_lossy();
    if output.status == ExitStatus::Code(0) && report == "applied\n" {
        return Ok(Readiness::Ready);
    }
    let report = report.trim();
    let headline = if report.is_empty() {
        "its boot daemon left no report"
    } else {
        report
    };
    let mut facts = Vec::new();
    if output.status != ExitStatus::Code(0) {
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
    let error = Error::new(
        ErrorKind::Io,
        format!("the guest did not apply its seed: {headline} (`{SEED_STATUS}`{facts})"),
    );
    Err(match &output.loss {
        Some(loss) => error.with_step_naming(loss, |loss| format!("the output was lost ({loss})")),
        None => error,
    })
}
