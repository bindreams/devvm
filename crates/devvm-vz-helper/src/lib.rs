//! The parts of `devvm-vz-helper` that are the same on every host. The VM itself is in the binary, which runs it on
//! Apple-silicon Macs only.
//!
//! The helper writes its log lines with [`log!`]: `eprintln!`, which panics when stderr cannot be written, is denied.

#![deny(clippy::print_stderr)]

pub mod accept;
pub mod args;
pub mod connection;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod failure;
pub mod file;
pub mod leases;
pub mod mac;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ns_error;
pub mod protocol;
pub mod relay;

/// Writes a line to stderr as `eprintln!` does, but ignores a failed write, where `eprintln!` panics.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

#[cfg(test)]
fn main() {
    let mut runner = skuld::TestRunner::new();
    runner.require_known_labels();
    runner.run();
}
