use std::sync::Arc;

use super::Backends;
use crate::backend::Backend;
use crate::backend::fake::FakeBackend;
use crate::backend::qemu;
use crate::test_support::host::TestHost;
use crate::{ErrorKind, GuestKind};

/// The table of QEMU's guests, with `backend` in QEMU's place: what a Windows host has.
pub(crate) fn as_qemu(backend: Arc<dyn Backend>) -> Backends {
    Backends::new(qemu::by_guest(backend)).unwrap()
}

/// A table with no backends: every call that needs a VM fails as `NotSupported`.
pub(crate) fn no_backends() -> Backends {
    Backends::new(Vec::new()).unwrap()
}

/// A table that runs only `kind` guests, on `backend`: a call that asks for the backend of another kind fails.
pub(crate) fn only(kind: GuestKind, backend: Arc<dyn Backend>) -> Backends {
    Backends::new(vec![(kind, backend)]).unwrap()
}

/// Linux guests on `linux`, Windows guests on `windows`.
pub(crate) fn split(linux: Arc<dyn Backend>, windows: Arc<dyn Backend>) -> Backends {
    Backends::new(vec![(GuestKind::Linux, linux), (GuestKind::Windows, windows)]).unwrap()
}

fn fake() -> Arc<dyn Backend> {
    Arc::new(FakeBackend::new(&TestHost))
}

#[skuld::test]
fn for_guest_returns_the_backend_registered_for_the_kind() {
    let (linux, windows) = (fake(), fake());
    let table = split(linux.clone(), windows.clone());

    assert!(Arc::ptr_eq(table.for_guest(GuestKind::Linux).unwrap(), &linux));
    assert!(Arc::ptr_eq(table.for_guest(GuestKind::Windows).unwrap(), &windows));
}

#[skuld::test]
fn for_guest_on_an_unregistered_kind_is_not_supported_naming_kind_and_os() {
    let table = only(GuestKind::Linux, fake());

    let error = table
        .for_guest(GuestKind::Macos)
        .err()
        .expect("no backend runs macOS guests");

    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert_eq!(
        error.message(),
        format!(
            "macos guests cannot run on {} hosts in this build of devvm",
            std::env::consts::OS
        )
    );
}

#[skuld::test]
fn all_yields_a_backend_shared_by_two_kinds_once() {
    let (shared, other) = (fake(), fake());
    let table = Backends::new(vec![
        (GuestKind::Linux, shared.clone()),
        (GuestKind::Macos, other.clone()),
        (GuestKind::Windows, shared.clone()),
    ])
    .unwrap();

    let all: Vec<_> = table.all().collect();

    assert_eq!(all.len(), 2);
    assert!(Arc::ptr_eq(all[0], &shared) && Arc::ptr_eq(all[1], &other));
}

#[skuld::test]
fn an_empty_table_has_no_backends() {
    let table = no_backends();

    assert!(table.all().next().is_none());
    assert_eq!(
        table.for_guest(GuestKind::Linux).err().unwrap().kind(),
        ErrorKind::NotSupported
    );
}

#[skuld::test]
fn a_table_naming_a_kind_twice_is_an_internal_error_naming_the_kind() {
    let error = Backends::new(vec![
        (GuestKind::Windows, fake()),
        (GuestKind::Linux, fake()),
        (GuestKind::Windows, fake()),
    ])
    .err()
    .expect("Windows guests are named twice");

    assert_eq!(error.kind(), ErrorKind::Internal);
    assert_eq!(error.message(), "the backend table names windows guests twice");
}
