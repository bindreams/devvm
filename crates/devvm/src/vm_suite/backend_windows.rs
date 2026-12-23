//! The QEMU backend on a Windows host: what only Windows can ask of a process it starts.

use std::path::Path;
use std::sync::Arc;

use super::QemuTarget;
use crate::backend::contract::ContractTarget;
use crate::backend::qemu::sidecar::QemuInstall;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::qemu::qemu_sidecar;
use crate::vm_suite::os;

#[skuld::test]
fn vm_qemu_spawned_through_the_backend_has_no_console_and_no_window(
    #[fixture(qemu_sidecar)] install: &Arc<QemuInstall>,
    #[fixture(unicode_home)] home: &Path,
) {
    let target = QemuTarget::new(install);
    let (spec, _parent) = target.prepared(home, 0, |_| {});
    let mut machine = target.backend().launch(&spec).unwrap();
    machine.resume().unwrap();
    let pid = machine.record().process.pid;

    // A process with a console has a `conhost.exe` child; a detached one has none. QEMU has no children of its own.
    let children = os::children_of(pid);
    assert!(
        children.is_empty(),
        "QEMU has a console (a child process):\n{}",
        children.join("\n")
    );
    assert_eq!(os::windows_of(pid), 0, "QEMU has a window");
    machine.kill(None).unwrap();
}
