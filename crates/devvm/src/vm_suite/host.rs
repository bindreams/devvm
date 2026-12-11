//! The host against its real hypervisor.

use crate::Arch;
use crate::host;
use crate::test_groups::{Group, vm_group};

#[skuld::test]
fn guest_reset_is_available_on_this_host(#[fixture(vm_group)] _group: &Group) {
    if let Err(unavailable) = host::current().guest_reset(Arch::host()) {
        panic!(
            "this host cannot reset a running guest, which the reboot tests need: {unavailable}; {}",
            vm_group::OPT_OUT
        );
    }
}
