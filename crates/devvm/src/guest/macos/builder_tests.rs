//! `MacosBuilder::build_base` for what it refuses before anything downloads or launches.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;

use super::{MacosBuilder, SSHD_CONFIG, await_first_login, base_disk_size, flush_edited_disk, install_files};
use crate::access::session::session_tests::arm_boot_bound;
use crate::access::{BootBound, VmExit};
use crate::guest::BaseBuilder;
use crate::progress::NullProgress;
use crate::recipe::embedded;
use crate::store::fetch::Fetcher;
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{env, key, request};
use crate::test_support::fixtures::{build_ctx, unicode_home};
use crate::test_support::host::RecordingHost;
use crate::test_support::sshd::Rig;
use crate::test_support::transport::RefusingTransport;
use crate::test_support::vz::backend_over;
use crate::{Arch, Dirs, ErrorKind, host};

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

/// The restore image is about 25 GiB: what refuses the build without it refuses before the download.
#[skuld::test]
fn a_build_the_recipe_or_the_helper_refuses_fails_before_the_image_downloads(#[fixture(unicode_home)] home: &Path) {
    let cases: [(&str, Arch, Option<u64>, ErrorKind, &str); 4] = [
        ("an amd64 guest", Arch::Amd64, None, ErrorKind::NotSupported, "arm64"),
        (
            "a disk past the last sector",
            Arch::Arm64,
            Some(u64::MAX),
            ErrorKind::Recipe,
            "more than a file can hold",
        ),
        (
            "an empty disk",
            Arch::Arm64,
            Some(0),
            ErrorKind::Recipe,
            "at least 32 GiB",
        ),
        (
            "a disk too small for macOS",
            Arch::Arm64,
            Some((32 << 30) - 512),
            ErrorKind::Recipe,
            "at least 32 GiB",
        ),
    ];
    for (what, arch, disk, kind, says) in cases {
        let home = home.join(what);
        let env = env(&home);
        let (builder, transport) = builder(&home, 27);
        let mut ctx = build_ctx(&home, arch);
        ctx.progress = env.progress.clone();
        ctx.resources.disk = disk;

        let error = env
            .store
            .build(&request(key(1)), None, |staging| {
                builder
                    .build_base(&macos_27_source(), &ctx, staging.dir)
                    .map(|meta| Built::from_meta(&meta))
            })
            .expect_err(what);

        assert_eq!(error.kind(), kind, "{what}: {error}");
        assert!(error.message().contains(says), "{what}: {error}");
        assert_eq!(transport.asked(), Vec::<String>::new(), "{what}: {error}");
    }
}

/// The base is installed at the size its instances get ([`super::BASE_DISK`]).
#[skuld::test]
fn the_base_disk_is_the_recipes_size_rounded_up_to_a_sector_or_64_gib() {
    for (asked, size) in [
        (Some(40 << 30), 40 << 30),
        (Some((32 << 30) + 1000), (32 << 30) + 1024),
        (Some(32 << 30), 32 << 30),
        (None, 64 << 30),
    ] {
        assert_eq!(base_disk_size(asked).unwrap(), size, "{asked:?}");
    }
}

/// 32 GiB: a base installed at that size on 2026-12-17 built, and its instance booted with 2.8 GiB free.
#[skuld::test]
fn a_disk_smaller_than_macos_installs_on_is_a_recipe_error_naming_the_floor() {
    for asked in [0, 1 << 20, (32 << 30) - 512] {
        let error = base_disk_size(Some(asked)).expect_err("too small for macOS");
        assert_eq!(error.kind(), ErrorKind::Recipe, "{asked}: {error}");
        assert!(error.message().contains("at least 32 GiB"), "{asked}: {error}");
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

/// The command is quoted by the errors of a session and seen in the guest's `ps`: the build's password and the files
/// travel over SFTP, and the command names only where they are. The test server runs no shell, so the command fails
/// with an error that quotes it.
#[skuld::test]
fn installing_the_build_files_sends_neither_the_password_nor_a_file_in_the_command(
    #[fixture(unicode_home)] home: &Path,
) {
    const PASSWORD: &str = "the-build-password";
    let rig = Rig::new(home);
    let session = rig.connect();

    let error = install_files(
        &session,
        host::current(),
        &NullProgress,
        &home.join("provision"),
        &SecretString::from(PASSWORD),
    )
    .expect_err("the test server runs no shell");

    assert!(!format!("{error:?}").contains(PASSWORD), "{error:?}");
    let commands = rig.sshd.commands();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(!commands[0].contains(PASSWORD), "{}", commands[0]);
    assert!(!commands[0].contains(SSHD_CONFIG.trim_end()), "{}", commands[0]);
    let copied = rig.sshd.root().join(".devvm-provision");
    assert_eq!(
        std::fs::read_to_string(copied.join("password")).unwrap(),
        format!("{PASSWORD}\n")
    );
    assert!(
        !home.join("provision").exists(),
        "the host keeps no copy of the password"
    );
}

/// The boot bound covers the first boot, which has ended once the build has connected: provisioning past it is not
/// cut off.
#[skuld::test]
fn installing_the_build_files_is_not_ended_by_a_boot_bound_that_has_passed(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(BootBound::start(Duration::from_secs(3600)).unwrap()),
        )
        .expect("connects within the bound");
    arm_boot_bound(&session, Duration::ZERO);

    let error = install_files(
        &session,
        host::current(),
        &NullProgress,
        &home.join("provision"),
        &SecretString::from("the-build-password"),
    )
    .expect_err("the test server runs no shell");

    assert_ne!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert_eq!(rig.sshd.commands().len(), 1, "{error}");
}

/// The boot bound covers the first console login of a provisioned guest, which ends after sshd first answers.
#[skuld::test]
fn a_boot_bound_that_passes_before_the_first_login_says_the_login_did_not_finish(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.hold_exec = true);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(BootBound::start(Duration::from_secs(3600)).unwrap()),
        )
        .expect("connects within the bound");

    let error = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| await_first_login(&session));
        rig.sshd.wait_for_commands(1);
        arm_boot_bound(&session, Duration::ZERO);
        waiting.join().unwrap().expect_err("the bound has passed")
    });

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    let message = error.message();
    assert!(
        message.starts_with("the account's first login did not finish"),
        "{error}"
    );
    assert!(message.contains("within the boot bound"), "{error}");
}

/// The test server knows no `sudo`, so the flush ends with a failure status: the edit does not count as done.
#[skuld::test]
fn an_edited_disk_whose_flush_fails_fails_the_edit(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();

    let error = flush_edited_disk(&session, "/edit").expect_err("the flush failed");

    assert!(
        error.message().starts_with("the edited disk cannot be flushed"),
        "{error}"
    );
}
