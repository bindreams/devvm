//! The base build's hold on the ISO, which only Windows can make deny writers (`Host::open_held_read`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use super::Bounds;
use super::builder_frozen_tests::{LICENSED, Launch, finished, guest};
use super::builder_tests::rig;
use crate::backend::fake::{FakeBackend, GuestScript};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::TestHost;

#[skuld::test]
fn the_iso_stays_held_until_qemu_has_opened_it_and_is_free_after(#[fixture(unicode_home)] home: &Path) {
    let writable = Arc::new(Mutex::new(Vec::new()));
    let seen = writable.clone();
    let iso = home.join("windows.iso");
    let probe: GuestScript = {
        let script = guest(vec![
            Launch::off(""),
            Launch::off("DEVVM-PROGRESS=specialize\r\n"),
            finished(LICENSED),
        ]);
        Arc::new(move |number, spec, power| {
            // Called as the machine's `resume` runs: before it returns, QEMU has not reported the ISO opened.
            let free = std::fs::OpenOptions::new().write(true).open(&iso).is_ok();
            seen.lock().unwrap().push(free);
            script(number, spec, power)
        })
    };
    let (rig, _) = rig(
        home,
        "single-image.iso",
        FakeBackend::new(&TestHost).with_guest(probe),
        Bounds::default(),
    );

    rig.build(None).unwrap();

    assert_eq!(*writable.lock().unwrap(), [false, true, true]);
    assert!(
        std::fs::OpenOptions::new().write(true).open(&rig.iso).is_ok(),
        "the hold is gone with the build"
    );
}
