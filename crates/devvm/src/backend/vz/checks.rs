//! The lines of `devvm doctor` about macOS guests. None of them is asked by `availability`: macOS guests are what a Mac
//! runs beside Linux and Windows guests, so a Mac that cannot run them still runs VMs.

use super::install::{HELPER, HelperSource, LazyHelper};
use crate::backend::{Check, Detail};
use crate::host::Host;

#[cfg(test)]
#[path = "checks_tests.rs"]
mod checks_tests;

/// The lines for [`Detail::Full`]; none for [`Detail::Brief`], which is what `availability` asks.
pub(super) fn vz_checks(helper: &LazyHelper, host: &dyn Host, detail: Detail) -> Vec<Check> {
    match detail {
        Detail::Brief => Vec::new(),
        Detail::Full => vec![helper_check(helper), macos_check(&host.macos_version())],
    }
}

/// Where the helper comes from, without downloading it; failing when it cannot be had.
fn helper_check(helper: &LazyHelper) -> Check {
    Check {
        name: "vz helper".to_owned(),
        outcome: match helper.source() {
            Ok(HelperSource::Configured(path)) => Ok(format!("{HELPER} at {}", path.display())),
            Ok(HelperSource::Pinned(entry)) => Ok(format!(
                "{HELPER} {}, zip sha256 {}, downloaded on first use if not cached",
                entry.version, entry.sha256
            )),
            Err(e) => Err(e.message().to_owned()),
        },
    }
}

/// The macOS version of a host that runs macOS guests, or what it lacks: macOS guests are made from a macOS 27 base,
/// which only a macOS 27 host can provision.
pub(super) fn macos_27(version: &std::io::Result<Option<(u32, u32)>>) -> Result<(u32, u32), String> {
    match version {
        Ok(Some((major, minor))) if *major >= 27 => Ok((*major, *minor)),
        Ok(Some((major, minor))) => Err(format!(
            "macOS guests need macOS 27; this host runs macOS {major}.{minor}"
        )),
        Ok(None) => Err("macOS guests need macOS 27; this host is not macOS".to_owned()),
        Err(e) => Err(format!(
            "macOS guests need macOS 27; cannot tell this host's version: {e}"
        )),
    }
}

/// The macOS-27 requirement as a line that passes either way, saying what the host runs.
pub(super) fn macos_check(version: &std::io::Result<Option<(u32, u32)>>) -> Check {
    Check {
        name: "macos guests".to_owned(),
        outcome: Ok(match macos_27(version) {
            Ok((major, minor)) => format!("this host runs macOS {major}.{minor}"),
            Err(missing) => missing,
        }),
    }
}
