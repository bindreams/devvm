//! A VZ machine whose helper is a script, on a Mac: what devvm reports of a helper that fails.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::ErrorKind;
use crate::backend::Backend;
use crate::backend::vz::checks::macos_27;
use crate::backend::vz::storage::DISK;
use crate::contain::Lifetime;
use crate::host;
use crate::instance::record::InstanceId;
use crate::test_support::fixtures::{stderr_progress, unicode_home};
use crate::test_support::qemu::scratch_run;
use crate::test_support::vz::{backend_over, spec_in};

const SAID: &str = "devvm-vz-helper: cannot read hw.json";

/// A launch refuses a host older than macOS 27 before it starts the helper.
fn macos_27_host() -> Result<(), String> {
    macos_27(&host::current().macos_version())
        .map(drop)
        .map_err(|e| e.message().to_owned())
}

#[skuld::test(requires = [macos_27_host])]
fn a_helper_that_exits_before_it_listens_fails_the_start_with_its_output(#[fixture(unicode_home)] home: &Path) {
    let helper = home.join("helper");
    std::fs::write(&helper, format!("#!/bin/sh\necho '{SAID}' >&2\nexit 1\n")).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = home.join("machine");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join(DISK), b"").unwrap();
    let run = scratch_run();
    let backend = backend_over(&helper, run.path(), stderr_progress());
    let spec = spec_in(&dir, InstanceId::random(), Lifetime::DiesWithOwner);

    let mut machine = backend.launch(&spec).unwrap();
    let error = machine.resume().expect_err("the helper exited");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.to_string().contains(SAID), "{error}");
}
