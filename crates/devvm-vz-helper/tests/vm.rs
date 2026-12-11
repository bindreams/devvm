//! The helper's VM tests. They exist where the helper runs VMs: on Apple-silicon Macs.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "vm/macos.rs"]
mod macos;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../../devvm/src/test_groups/macos_vms.rs"]
mod macos_vms;
#[path = "../../devvm/src/test_groups/shared.rs"]
#[allow(
    dead_code,
    reason = "the settings of the groups that this binary does not run, and on other hosts all of them"
)]
mod test_groups;
#[path = "../../devvm/src/test_harness.rs"]
#[allow(dead_code, reason = "the labels of the groups that this binary does not run")]
mod test_harness;

skuld::default_labels!(test_harness::VZ);

fn main() {
    skuld::run_all();
}
