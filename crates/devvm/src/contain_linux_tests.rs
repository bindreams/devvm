use crate::contain::Lifetime;
use crate::test_support::fake_vm;
use crate::{ErrorKind, host};

#[skuld::test]
fn spawning_frozen_is_refused_as_not_supported_before_anything_runs() {
    let dir = skuld::TempDir::new().unwrap();
    let error = fake_vm::spawn_frozen(host::current(), &dir, Lifetime::DiesWithOwner)
        .err()
        .expect("this host cannot spawn a process frozen");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(
        error.message().starts_with(&format!(
            "VMs cannot start on {} hosts in this version of devvm",
            std::env::consts::OS
        )),
        "{}",
        error.message()
    );
    assert!(!dir.join(fake_vm::STARTED).exists());
}
