//! The parts of `devvm-vz-helper` that are the same on every host: its arguments, the control socket's wire protocol
//! and what the helper holds for a connection, the files it makes in a bundle, the guest's MAC address, and the SSH
//! relay with its DHCP lease lookup. The VM itself is in the binary, which runs it on Apple-silicon Macs only.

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
