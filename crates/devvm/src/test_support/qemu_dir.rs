//! The QEMU build and the `devvm-vz-helper` the VM tests run when [`QEMU_DIR_VAR`] and [`VZ_HELPER_VAR`] name them,
//! written into devvm's `config.yaml` as `qemu.path` and `vz_helper.path`.
//!
//! `devvm-cli/tests/vm_cli.rs` includes this file by `#[path]`, so both crates' VM tests run the same builds.

use std::path::{Path, PathBuf};

/// The directory holding a QEMU build's `bin/` and `share/`. When set, the VM tests use it instead of the pinned build
/// devvm downloads.
pub const QEMU_DIR_VAR: &str = "DEVVM_TEST_QEMU_DIR";

/// A `devvm-vz-helper` executable. When set, the VM tests use it instead of the pinned build devvm downloads. The
/// helper's own tests read it too.
pub const VZ_HELPER_VAR: &str = "DEVVM_VZ_HELPER";

/// The `qemu.path` (the build's `bin/`) that [`QEMU_DIR_VAR`] names, when it is set.
pub fn qemu_path_from_env() -> Option<PathBuf> {
    std::env::var_os(QEMU_DIR_VAR).map(|dir| PathBuf::from(dir).join("bin"))
}

/// The `vz_helper.path` that [`VZ_HELPER_VAR`] names, when it is set.
pub fn vz_helper_path_from_env() -> Option<PathBuf> {
    std::env::var_os(VZ_HELPER_VAR).map(PathBuf::from)
}

/// The text of a `config.yaml` that sets `qemu.path` and `vz_helper.path` to the paths given, and nothing else.
pub fn config_text(qemu_path: Option<&Path>, vz_helper_path: Option<&Path>) -> String {
    let section = |name: &str, path: Option<&Path>| match path {
        Some(path) => {
            let path = path.to_str().expect("a UTF-8 path");
            format!("{name}:\n  path: {}\n", serde_json::to_string(path).unwrap())
        }
        None => String::new(),
    };
    section("qemu", qemu_path) + &section("vz_helper", vz_helper_path)
}
