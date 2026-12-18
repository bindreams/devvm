//! Helpers shared by the unit tests (compiled only for `cfg(test)`).

pub mod alloc;
pub mod callers;
pub mod claimed;
#[cfg(target_os = "macos")]
pub mod disk_image;
#[cfg(windows)]
pub mod exfat;
pub mod fake_vm;
pub mod file_mode;
#[cfg(windows)]
pub mod file_security;
pub mod fixtures;
pub mod helper;
pub mod host;
pub mod http;
pub mod manual_exit;
pub mod name_change;
pub mod name_folding;
pub mod other_account;
#[cfg(windows)]
pub mod private_files;
pub mod qemu;
pub mod qemu_dir;
pub mod refusing;
#[cfg(unix)]
pub mod root;
pub mod roots;
pub mod sshd;
pub mod stub_backend;
pub mod symlink;
pub mod transport;
pub mod unix_files;
pub mod vz;
pub mod wrapped_programs;

// `roots.rs` names `super::UNICODE_DIR`, as it does in the test binary that includes it.
use fixtures::UNICODE_DIR;
