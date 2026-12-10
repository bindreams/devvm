//! The parts of `devvm-vz-helper` that are the same on every host. The VM itself is in the binary, which runs it on
//! Apple-silicon Macs only.

pub mod accept;
pub mod args;
pub mod connection;
pub mod file;
pub mod leases;
pub mod mac;
pub mod protocol;
pub mod relay;

#[cfg(test)]
fn main() {
    let mut runner = skuld::TestRunner::new();
    runner.require_known_labels();
    runner.run();
}
