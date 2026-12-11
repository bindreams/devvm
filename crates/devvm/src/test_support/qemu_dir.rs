//! The QEMU build the VM tests run when [`QEMU_DIR_VAR`] names one, written into devvm's `config.yaml` as `qemu.path`.
//!
//! The lib declares this file as a module of `test_support`, and `devvm-cli/tests/vm_cli.rs` includes it by `#[path]`, so
//! the library's VM tests and the `devvm` executable's run the same build.

use std::path::{Path, PathBuf};

/// The directory holding a QEMU build's `bin/` and `share/`. When set, the VM tests use it instead of the pinned build
/// devvm downloads.
pub const QEMU_DIR_VAR: &str = "DEVVM_TEST_QEMU_DIR";

/// The `qemu.path` (the build's `bin/`) that [`QEMU_DIR_VAR`] names, when it is set.
pub fn qemu_path_from_env() -> Option<PathBuf> {
    std::env::var_os(QEMU_DIR_VAR).map(|dir| PathBuf::from(dir).join("bin"))
}

/// The text of a `config.yaml` that sets `qemu.path` to `path`, or sets nothing.
pub fn config_text(qemu_path: Option<&Path>) -> String {
    match qemu_path {
        Some(path) => {
            let path = path.to_str().expect("a UTF-8 QEMU path");
            format!("qemu:\n  path: {}\n", serde_json::to_string(path).unwrap())
        }
        None => String::new(),
    }
}
