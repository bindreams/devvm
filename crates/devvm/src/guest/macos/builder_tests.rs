//! `MacosBuilder::build_base` for what it refuses before anything downloads or launches.

use std::path::Path;
use std::sync::Arc;

use super::MacosBuilder;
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

#[skuld::test]
fn building_a_macos_guest_on_macos_26_names_the_macos_27_requirement(#[fixture(unicode_home)] home: &Path) {
    let env = env(home);
    let dirs = Dirs::under(home);
    let transport = Arc::new(RefusingTransport::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), env.progress.clone()));
    let backend = Arc::new(backend_over(
        &home.join("helper"),
        &home.join("run"),
        env.progress.clone(),
    ));
    let host: &'static RecordingHost = Box::leak(Box::new(RecordingHost::on_macos(26, 4)));
    let builder = MacosBuilder::new(fetcher, backend, host);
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

/// The source of the embedded `macos-27` recipe.
fn macos_27_source() -> crate::recipe::Source {
    embedded::get("macos-27").expect("macos-27 is embedded").source
}
