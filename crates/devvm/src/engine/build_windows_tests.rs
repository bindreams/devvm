//! `Engine::build`'s hold on the ISO, which only Windows can make deny writers (`Host::open_held_read`).

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::build_tests::fixture;
use crate::recipe::Recipe;
use crate::test_support::fixtures::{single_image_iso, unicode_home};
use crate::{Arch, BuildOptions};

#[skuld::test]
fn the_iso_is_held_while_the_root_layer_is_built_and_not_while_a_step_runs(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let iso = home.join("win.iso");
    std::fs::copy(single_image_iso(Arch::host()), &iso).unwrap();
    // Say whether the ISO could be written when the root layer is built, and when each step's guest is waited for.
    let probe = |log: &Arc<Mutex<Vec<bool>>>| {
        let (log, iso) = (log.clone(), iso.clone());
        move || {
            log.lock()
                .unwrap()
                .push(OpenOptions::new().write(true).open(&iso).is_ok())
        }
    };
    let (base, steps) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
    fx.guests.on_base(probe(&base));
    fx.guests.on_ready(probe(&steps));
    let recipe = Recipe::parse(
        "from: { iso: win.iso }
steps:
  - run: echo one
",
        &home.join("r.devvm.yaml"),
    )
    .unwrap();

    fx.engine.build(&recipe, &BuildOptions::default()).unwrap();

    assert_eq!(
        *base.lock().unwrap(),
        [false],
        "the ISO was not held while the root layer was built"
    );
    assert_eq!(
        *steps.lock().unwrap(),
        [true],
        "the ISO was still held while the step ran"
    );
}
