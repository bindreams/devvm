//! `MacosBuilder::build_base` for what it refuses before anything downloads or launches.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use secrecy::{ExposeSecret, SecretString};

use super::{
    Build, EDIT, EDIT_DIR, MacosBuilder, SSHD_CONFIG, WORK_DIR, await_first_login, base_disk_size, checked,
    flush_edited_disk, install_files, run_edit,
};
use crate::access::session::session_tests::arm_boot_bound;
use crate::access::{Deadline, SshSession, VmExit};
use crate::backend::vz::storage::DISK;
use crate::backend::{KillOutcome, MACOS_PROCESS_END_BOUND};
use crate::copy::heap_tests::sha256_of;
use crate::engine::engine_tests::running_machine;
use crate::exit::{ExitStatus, Output};
use crate::guest::BaseBuilder;
use crate::guest::macos::restore_image::FirstBoot;
use crate::guest::macos::restore_image::restore_image_tests::{image, system_version};
use crate::progress::NullProgress;
use crate::recipe::{Pin, Source, embedded};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{self, env, key, request};
use crate::test_support::fixtures::{build_ctx, unicode_home};
use crate::test_support::host::RecordingHost;
use crate::test_support::sshd::{ProbeReply, Rig};
use crate::test_support::transport::RefusingTransport;
use crate::test_support::vz::backend_over;
use crate::{Arch, ContentHash, Dirs, Error, ErrorKind};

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

/// How a build fails whose `macos-27` base does: not as a failure of the release it is for.
const NO_EDITOR: &str = "the macos-27 base, whose guest edits the installed disk: no base in this test";

/// A release older than macOS 27 takes the `macos-27` base to edit its disk, and is refused without it before its own disk
/// is made. That disk is there already, so a build that goes on to make it fails there.
#[skuld::test]
fn only_a_release_before_macos_27_needs_the_macos_27_base_and_before_its_disk_is_made(
    #[fixture(unicode_home)] home: &Path,
) {
    for (version, needs, fails) in [
        ("26.6.2", Some("macos-27"), NO_EDITOR),
        ("15.6.1", Some("macos-27"), NO_EDITOR),
        ("27.0", None, "cannot make the"),
    ] {
        let home = home.join(version);
        let env = env(&home);
        let (builder, transport) = builder(&home, 27);
        let ipsw = image(
            &home,
            "restore.ipsw",
            &[("SystemVersion.plist", &system_version(version))],
        );
        let pin = Pin {
            url: format!("https://example.com/{version}.ipsw"),
            hash: ContentHash::Sha256(sha256_of(&ipsw)),
        };
        Fetcher::new(Dirs::under(&home).downloads(), transport.clone(), env.progress.clone())
            .seed(
                &Artifact {
                    url: pin.url.clone(),
                    hash: pin.hash,
                },
                &ipsw,
            )
            .unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut ctx = build_ctx(&home, Arch::Arm64);
        ctx.bases = {
            let asked = asked.clone();
            Arc::new(move |name, _| {
                asked.lock().unwrap().push(name.to_owned());
                Err(Error::new(ErrorKind::Internal, "no base in this test"))
            })
        };
        let work = ctx.work.join(WORK_DIR);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join(DISK), "").unwrap();

        let error = env
            .store
            .build(&request(key(1)), None, |staging| {
                builder
                    .build_base(&Source::Ipsw(pin.clone()), &ctx, staging.dir)
                    .map(|meta| Built::from_meta(&meta))
            })
            .expect_err(version);

        assert!(error.message().contains(fails), "{version}: {error}");
        assert_eq!(*asked.lock().unwrap(), Vec::from_iter(needs), "{version}");
        assert_eq!(transport.asked(), Vec::<String>::new(), "{version}");
    }
}

#[skuld::test]
fn an_editor_guest_that_drops_the_connection_while_it_boots_is_connected_to_again(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::with(home, |options| {
        options.exec_replies = vec![ProbeReply::new(0, "applied\n", "")];
    });
    rig.sshd
        .install(&rig.keys.client_public, rig.keys.host_private.expose_secret());
    rig.sshd.drop_on_channel_opens(1);
    let (builder, _) = builder(home, 27);
    let ctx = build_ctx(home, Arch::Arm64);
    let build = Build::new(&builder, &ctx).unwrap();

    build
        .editor_session(&running_machine(home, rig.sshd.addr()), &rig.keys)
        .unwrap();

    assert_eq!(rig.sshd.connections(), 2);
}

/// The build's session as the account of a provisioned guest whose first commands answer `replies`, after `arrange`.
fn first_login(home: &Path, replies: Vec<ProbeReply>, arrange: impl FnOnce(&Rig)) -> (Rig, crate::Result<SshSession>) {
    let rig = Rig::with(home, |options| {
        options.password = Some(PASSWORD.to_owned());
        options.exec_replies = replies;
    });
    arrange(&rig);
    let (builder, _) = builder(home, 27);
    let ctx = build_ctx(home, Arch::Arm64);
    let session = Build::new(&builder, &ctx).unwrap().account_session(
        &running_machine(home, rig.sshd.addr()),
        &SecretString::from(PASSWORD),
        FirstBoot::Provisioned,
    );
    (rig, session)
}

/// The wait for the first login goes on over a new connection.
#[skuld::test]
fn a_provisioned_guest_that_drops_the_connection_before_its_first_login_is_connected_to_again(
    #[fixture(unicode_home)] home: &Path,
) {
    let (rig, session) = first_login(home, vec![ProbeReply::new(0, "", "")], |rig| {
        rig.sshd.drop_on_channel_opens(1);
    });

    session.unwrap();
    assert_eq!(rig.sshd.connections(), 2);
    let commands = rig.sshd.commands();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(commands[0].contains("Finder"), "{commands:?}");
}

#[skuld::test]
fn a_wait_for_the_first_login_that_fails_fails_the_build(#[fixture(unicode_home)] home: &Path) {
    let replies = vec![ProbeReply::new(3, "", ""), ProbeReply::new(0, "", "")];

    let (rig, session) = first_login(home, replies, |_| {});

    let error = session.err().expect("the wait's failure");
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("exit code 3"), "{error}");
    assert_eq!(rig.sshd.commands().len(), 1, "it was asked again");
}

/// The serial log of a guest that did not boot is named once: the copy that outlives the build.
#[skuld::test]
fn a_boot_that_fails_in_a_base_build_names_one_serial_log(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.password = Some(PASSWORD.to_owned()));
    let machine = running_machine(home, rig.sshd.addr());
    std::fs::write(&machine.serial_log, "booting\n").unwrap();
    let (builder, _) = builder(home, 27);
    let mut ctx = build_ctx(home, Arch::Arm64);
    ctx.boot_bound = Duration::ZERO;
    let build = Build::new(&builder, &ctx).unwrap();
    let password = SecretString::from(PASSWORD);

    for (guest, session) in [
        ("editor", build.editor_session(&machine, &rig.keys)),
        (
            "base",
            build.account_session(&machine, &password, FirstBoot::Provisioned),
        ),
    ] {
        let failed = session.err().expect(guest);
        assert_eq!(failed.kind(), ErrorKind::ConnectionLost, "{guest}: {failed}");

        let error = build
            .end(Err(failed), |_| Ok(KillOutcome::Ended), &machine.serial_log)
            .expect_err(guest);

        for once in ["(serial log: ", "the end of the serial log:"] {
            assert_eq!(error.message().matches(once).count(), 1, "{guest}: {error}");
        }
        let kept = error.serial_log().expect(guest);
        assert!(kept.starts_with(ctx.dirs.logs()), "{guest}: {error}");
    }
}

/// macOS's process for a VM can outlast it. The build waits for it once, whether or not the machine did what it was for,
/// and says once that it remains.
#[skuld::test]
fn a_base_build_waits_once_and_with_a_limit_for_the_process_of_macos(#[fixture(unicode_home)] home: &Path) {
    let (builder, _) = builder(home, 27);
    let ctx = build_ctx(home, Arch::Arm64);
    let build = Build::new(&builder, &ctx).unwrap();
    let log = home.join("serial.log");
    std::fs::write(&log, "booting\n").unwrap();
    let failed = || Err(Error::new(ErrorKind::TimedOut, "it failed").with_serial_log(&log));
    let failure = Some((ErrorKind::TimedOut, "it failed"));
    let remains = Some((ErrorKind::Unavailable, "the VM has ended"));
    let rows = [
        ("went well, ends", Ok(()), KillOutcome::Ended, None),
        ("went well, remains", Ok(()), KillOutcome::ProcessRemains, remains),
        ("failed, ends", failed(), KillOutcome::Ended, failure),
        ("failed, remains", failed(), KillOutcome::ProcessRemains, failure),
    ];
    for (row, outcome, killed, expected) in rows {
        let mut asked = Vec::new();
        let before = Instant::now();
        let kill = |by| {
            asked.push(by);
            Ok(killed)
        };

        let ended = build.end(outcome, kill, &log);

        let after = Instant::now();
        let [Some(by)] = asked[..] else {
            panic!("{row}: {asked:?}");
        };
        let limit = before + MACOS_PROCESS_END_BOUND..=after + MACOS_PROCESS_END_BOUND;
        assert!(limit.contains(&by), "{row}");
        assert_eq!(ended.is_err(), expected.is_some(), "{row}: {ended:?}");
        if let (Err(error), Some((kind, headline))) = (ended, expected) {
            assert_eq!(error.kind(), kind, "{row}: {error}");
            assert!(error.message().starts_with(headline), "{row}: {error}");
            let named = error.message().matches("macOS's process for it still holds").count();
            assert_eq!(
                named,
                usize::from(killed == KillOutcome::ProcessRemains),
                "{row}: {error}"
            );
            let kept = error.serial_log().expect(row);
            assert!(kept.starts_with(ctx.dirs.logs()), "{row}: {error}");
        }
    }
}

/// The person asked for another release than the one of the guest that fails.
#[skuld::test]
fn an_edit_that_fails_says_that_the_editor_guest_failed(#[fixture(unicode_home)] home: &Path) {
    let env = env(home);
    let editor = layers_tests::build(&env, key(1), None);
    let (builder, _) = builder(home, 27);
    let ctx = build_ctx(home, Arch::Arm64);
    let build = Build::new(&builder, &ctx).unwrap();
    std::fs::create_dir(build.work.join(EDIT_DIR)).unwrap();

    let error = build
        .edit(&editor, &home.join(DISK), &SecretString::from(PASSWORD))
        .expect_err("the editor's directory is taken");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(
        error
            .message()
            .starts_with("the macos-27 guest that edits the installed disk: cannot create"),
        "{error}"
    );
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
fn macos_27_source() -> Source {
    embedded::get("macos-27").expect("macos-27 is embedded").source
}

const PASSWORD: &str = "the-build-password";

/// `send`, given a session and the host directory it stages in, copies [`PASSWORD`] to `guest_dir` as a private file and
/// names it neither in its one command, which is returned, nor in its error. The command is quoted by the errors of a
/// session and seen in the guest's `ps`. The test server runs no shell, so the command fails with an error that quotes
/// it.
fn assert_the_password_is_sent_only_in_a_file(
    home: &Path,
    guest_dir: &str,
    send: impl FnOnce(&SshSession, &RecordingHost, &Path) -> crate::Result<()>,
) -> (Rig, String) {
    let rig = Rig::new(home);
    let host = RecordingHost::new();
    let staging = home.join("staging");

    let error = send(&rig.connect(), &host, &staging).expect_err("the test server runs no shell");

    assert!(!format!("{error:?}").contains(PASSWORD), "{error:?}");
    let commands = rig.sshd.commands();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(!commands[0].contains(PASSWORD), "{}", commands[0]);
    assert_eq!(
        std::fs::read_to_string(rig.sshd.root().join(guest_dir).join("password")).unwrap(),
        format!("{PASSWORD}\n")
    );
    assert_eq!(host.private_writes(), [staging.join("password")]);
    assert!(!staging.exists(), "the host keeps no copy of the password");
    let command = commands[0].clone();
    (rig, command)
}

#[skuld::test]
fn installing_the_build_files_sends_neither_the_password_nor_a_file_in_the_command(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_, command) =
        assert_the_password_is_sent_only_in_a_file(home, ".devvm-provision", |session, host, staging| {
            install_files(session, host, &NullProgress, staging, &SecretString::from(PASSWORD))
        });

    assert!(!command.contains(SSHD_CONFIG.trim_end()), "{command}");
}

#[skuld::test]
fn editing_the_disk_sends_the_password_only_in_a_file_and_runs_the_script_on_it(#[fixture(unicode_home)] home: &Path) {
    let (rig, command) = assert_the_password_is_sent_only_in_a_file(home, ".devvm-edit", |session, host, staging| {
        run_edit(session, host, &NullProgress, staging, &SecretString::from(PASSWORD))
    });

    let words = command.replace(['\'', '\\'], "");
    assert!(
        words.ends_with("exec -- sh /.devvm-edit/edit /.devvm-edit user"),
        "{command}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.sshd.root().join(".devvm-edit/edit")).unwrap(),
        EDIT
    );
}

/// The boot bound covers the first console login of a provisioned guest, which ends after sshd first answers.
#[skuld::test]
fn a_boot_bound_that_passes_before_the_first_login_says_the_login_did_not_finish(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.hold_exec = true);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(Deadline::start(Duration::from_secs(3600)).unwrap()),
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
    assert!(message.contains("it did not happen within 0s"), "{error}");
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

/// The flush skips a volume that is gone or read-only, so a flush that succeeded is not enough.
#[skuld::test]
fn an_edited_disk_that_is_not_mounted_writable_after_its_flush_fails_the_edit(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| {
        options.exec_replies = vec![
            ProbeReply::new(0, "", ""),
            ProbeReply::new(1, "", "mounted read-only: /dev/disk9s5 on /Volumes/Data\n"),
        ];
    });
    let session = rig.connect();

    let error = flush_edited_disk(&session, "/edit").expect_err("the disk is read-only");

    assert!(
        error.message().starts_with("the edited disk may not be flushed"),
        "{error}"
    );
    assert!(error.message().contains("mounted read-only: /dev/disk9s5"), "{error}");
    let commands = rig.sshd.commands();
    assert_eq!(commands.len(), 2, "{commands:?}");
    assert!(commands[0].contains("sync_volume_np"), "{commands:?}");
}

#[skuld::test]
fn a_failed_command_whose_output_was_lost_says_so() {
    let output = |loss| Output {
        status: ExitStatus::Code(1),
        stdout: Vec::new(),
        stderr: b"cannot edit\n".to_vec(),
        loss,
    };

    let whole = checked(&output(None), "the edit failed").unwrap_err();
    let cut = checked(
        &output(Some(Error::new(ErrorKind::ConnectionLost, "the channel closed early"))),
        "the edit failed",
    )
    .unwrap_err();

    assert_eq!(whole.kind(), ErrorKind::Unavailable, "{whole}");
    assert!(whole.message().contains("cannot edit"), "{whole}");
    assert!(!whole.message().contains("lost"), "{whole}");
    assert_eq!(cut.kind(), ErrorKind::Unavailable, "{cut}");
    assert!(cut.message().contains("cannot edit"), "{cut}");
    assert!(cut.message().contains("the output was lost"), "{cut}");
    assert!(cut.message().contains("the channel closed early"), "{cut}");
}
