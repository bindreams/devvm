//! `MacosBuilder::build_base` for what it refuses before anything downloads or launches.

use std::path::Path;
use std::sync::Arc;

use super::{MacosBuilder, base_disk_size};
use crate::guest::BaseBuilder;
use crate::recipe::embedded;
use crate::store::fetch::Fetcher;
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{env, key, request};
use crate::test_support::fixtures::{build_ctx, unicode_home};
use crate::test_support::host::RecordingHost;
use crate::test_support::transport::RefusingTransport;
use crate::test_support::vz::backend_over;
use crate::{Arch, Dirs, ErrorKind};

/// A builder on a host of macOS `major`, whose downloads are refused, and the transport that refuses them.
fn builder(home: &Path, major: u32) -> (MacosBuilder, Arc<RefusingTransport>) {
    let env = env(home);
    let dirs = Dirs::under(home);
    let transport = Arc::new(RefusingTransport::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), env.progress.clone()));
    let backend = Arc::new(backend_over(
        &home.join("helper"),
        &home.join("run"),
        env.progress.clone(),
    ));
    let host: &'static RecordingHost = Box::leak(Box::new(RecordingHost::on_macos(major, 4)));
    (MacosBuilder::new(fetcher, backend, host), transport)
}

#[skuld::test]
fn building_a_macos_guest_on_macos_26_names_the_macos_27_requirement(#[fixture(unicode_home)] home: &Path) {
    let env = env(home);
    let (builder, transport) = builder(home, 26);
    let mut ctx = build_ctx(home, Arch::Arm64);
    ctx.progress = env.progress.clone();
    let source = macos_27_source();

    let error = env
        .store
        .build(&request(key(1)), None, |staging| {
            builder
                .build_base(&source, &ctx, staging.dir)
                .map(|meta| Built::from_meta(&meta))
        })
        .expect_err("a macOS 26 host builds no macOS guest");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("macOS 27"), "{error}");
    assert_eq!(transport.asked(), Vec::<String>::new());
}

/// A macOS guest cannot grow its system container into a larger disk, so the base is installed at the size its
/// instances get: the recipe's, rounded up to a sector, or 64 GiB.
#[skuld::test]
fn the_base_disk_is_the_recipes_size_rounded_up_to_a_sector_or_64_gib() {
    for (asked, size) in [
        (Some(20 << 30), 20 << 30),
        (Some(1000), 1024),
        (Some(1024), 1024),
        (None, 64 << 30),
    ] {
        assert_eq!(base_disk_size(asked).unwrap(), size, "{asked:?}");
    }
}

#[skuld::test]
fn a_disk_size_past_the_last_sector_a_file_can_hold_is_a_recipe_error() {
    let error = base_disk_size(Some(u64::MAX)).expect_err("no file holds u64::MAX rounded up");
    assert_eq!(error.kind(), ErrorKind::Recipe, "{error}");
}

/// The source of the embedded `macos-27` recipe.
fn macos_27_source() -> crate::recipe::Source {
    embedded::get("macos-27").expect("macos-27 is embedded").source
}
