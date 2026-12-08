use crate::ErrorKind;
use crate::host;
use crate::instance::locks::Locks;
use crate::store::lock::FileLock;
use crate::test_support::exfat::{ExfatVolume, exfat_drive};

#[skuld::test]
fn an_exfat_volume_has_no_posix_unlink_rename_and_a_lock_take_there_is_not_supported(
    #[fixture(exfat_drive)] volume: &ExfatVolume,
) {
    let state = volume.root().join("state");
    std::fs::create_dir(&state).unwrap();

    let lock = FileLock::open(&state.join("probe.lock")).unwrap();
    assert!(!lock.volume_has_posix_unlink_rename().unwrap());

    let locks = Locks::new(state.join("locks"), host::current());
    let error = locks.excluding_readers(&mut || {}, || ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
    assert!(error.message().contains("NTFS or ReFS"), "{}", error.message());
}
