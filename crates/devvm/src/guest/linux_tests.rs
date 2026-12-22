use std::path::Path;
use std::sync::Arc;

use crate::backend::fake::{FakeBackend, FakeStorage};
use crate::backend::{DeviceProfile, DiskBus, NetModel, SerialPort, Video};
use crate::guest::linux::{LinuxBuilder, LinuxGuest, QemuGuests};
use crate::guest::macos::builder::MacosBuilder;
use crate::guest::windows::builder::{Bounds, WindowsBuilder};
use crate::guest::{GuestOs, Guests, Readiness};
use crate::progress::NullProgress;
use crate::recipe::{Setting, Shell, UacMode};
use crate::store::fetch::{Fetcher, HttpTransport};
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::TestHost;
use crate::test_support::sshd::Rig;
use crate::test_support::vz::backend_over;
use crate::{Arch, Command, Dirs, ErrorKind, GuestKind, RunAs};

#[skuld::test]
fn a_linux_guest_has_no_cmd_and_says_so() {
    let error = LinuxGuest.shell_argv(Some(Shell::Cmd), "dir").unwrap_err();
    assert_eq!(error.message(), "the shell `cmd` does not exist in a Linux guest");
}

/// Linux refuses a single argument of 131072 bytes or more (`MAX_ARG_STRLEN`, with the NUL), measured in ubuntu:24.04
/// and bash:5.2.
#[skuld::test]
fn a_shell_line_longer_than_one_argument_of_the_kernel_is_a_usage_error_naming_the_kernel() {
    const LONGEST_LINE: usize = 131_071;
    for run_as in [RunAs::User, RunAs::Elevated] {
        let sized = |padding: usize| Command {
            run_as,
            ..Command::new(["true", &"a".repeat(padding)])
        };
        let overhead = LinuxGuest.wrap(&sized(0)).unwrap().len();
        let fits = LinuxGuest.wrap(&sized(LONGEST_LINE - overhead)).unwrap();
        assert_eq!(fits.len(), LONGEST_LINE, "{run_as:?}");

        let error = LinuxGuest.wrap(&sized(LONGEST_LINE - overhead + 1)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{run_as:?}");
        assert_eq!(
            error.message(),
            "the command is 131072 bytes as a shell command line, but the guest's kernel refuses any single argument \
             over 131071 bytes (quoting makes the line longer than the command)",
            "{run_as:?}"
        );
    }
}

#[skuld::test]
fn semantics_version_is_one() {
    assert_eq!(LinuxGuest.semantics_version(), 1);
}

#[skuld::test]
fn virtio_devices_and_a_guest_that_reboots_inside_its_process() {
    for arch in [Arch::Amd64, Arch::Arm64] {
        assert_eq!(
            LinuxGuest.device_profile(arch),
            DeviceProfile {
                disk: DiskBus::Virtio,
                net: NetModel::Virtio,
                video: Video::None,
                serial: SerialPort::Uart,
                no_reboot: false,
            },
            "{arch:?}"
        );
    }
}

// The `Guests` and `GuestOs` implementations ==========================================================================

fn guests(home: &Path) -> QemuGuests {
    let fetcher = Arc::new(Fetcher::new(
        Dirs::under(home).downloads(),
        Arc::new(HttpTransport::new().unwrap()),
        Arc::new(NullProgress),
    ));
    QemuGuests::new(
        Arc::new(LinuxBuilder::new(fetcher.clone(), Arc::new(FakeStorage::default()))),
        Arc::new(WindowsBuilder::new(
            fetcher,
            Arc::new(FakeBackend::new(&TestHost)),
            &TestHost,
            Bounds::default(),
        )),
    )
}

fn os(home: &Path) -> Arc<dyn GuestOs> {
    guests(home).os(GuestKind::Linux).unwrap()
}

#[skuld::test]
fn the_guests_serve_linux_and_windows_and_build_macos_only_with_the_macos_builder(
    #[fixture(unicode_home)] home: &Path,
) {
    let guests = guests(home);
    guests.os(GuestKind::Linux).unwrap();
    guests.os(GuestKind::Windows).unwrap();
    guests.os(GuestKind::Macos).unwrap();
    guests.builder(GuestKind::Linux).unwrap();
    guests.builder(GuestKind::Windows).unwrap();
    let error = guests.builder(GuestKind::Macos).err().unwrap();
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(error.message().contains(GuestKind::Macos.as_str()), "{error}");

    let fetcher = Arc::new(Fetcher::new(
        Dirs::under(home).downloads(),
        Arc::new(HttpTransport::new().unwrap()),
        Arc::new(NullProgress),
    ));
    let backend = backend_over(&home.join("helper"), &home.join("run"), Arc::new(NullProgress));
    let guests = guests.with_macos(Arc::new(MacosBuilder::new(fetcher, Arc::new(backend), &TestHost)));
    guests.builder(GuestKind::Macos).unwrap();
}

#[skuld::test]
fn a_linux_guest_refuses_every_setting_naming_itself_and_the_setting() {
    let error = LinuxGuest
        .setting_command(&Setting::Uac(UacMode::AutoApprove))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Recipe);
    assert!(
        error.message().contains("linux") && error.message().contains("set.uac"),
        "{error}"
    );
}

#[skuld::test]
fn the_trait_object_wraps_and_describes_like_the_linux_guest(#[fixture(unicode_home)] home: &Path) {
    let os = os(home);
    let cmd = Command::new(["echo", "hi"]);
    let wrapped = os.wrap(&cmd).unwrap();
    assert_eq!(wrapped, r#"bash -lc 'exec -- '\''echo'\'' '\''hi'\'''"#);
    assert_eq!(os.boot_id_command().argv, ["cat", "/proc/sys/kernel/random/boot_id"]);
    assert_eq!(os.flush_command().argv[..2], ["sh", "-c"]);
    assert_eq!(os.semantics_version(), 1);
    assert_eq!(os.device_profile(Arch::host()).disk, DiskBus::Virtio);
    assert_eq!(os.shell_argv(Some(Shell::Sh), "true").unwrap(), ["sh", "-c", "true"]);
}

/// Ubuntu's cloud image mounts `/boot/efi` readable by root only, so a flush run as the user fails on every build.
#[skuld::test]
fn the_flush_runs_as_root_so_a_mount_point_the_user_cannot_open_still_flushes() {
    assert_eq!(LinuxGuest.flush_command().run_as, RunAs::Elevated);
}

#[skuld::test]
fn split_root_knows_one_root_and_no_drives(#[fixture(unicode_home)] home: &Path) {
    let os = os(home);
    for (path, root, rest) in [
        ("/", "/", ""),
        ("/a/b", "/", "a/b"),
        ("//a", "/", "a"),
        ("///a/b", "/", "a/b"),
        ("a/b", "", "a/b"),
        ("", "", ""),
        ("./a", "", "./a"),
        ("C:/x", "", "C:/x"),
        (r"\server\share", "", r"\server\share"),
    ] {
        let (found, tail) = os.split_root(path).unwrap();
        assert_eq!((found.as_str(), tail), (root, rest), "{path:?}");
    }
}

#[skuld::test]
fn file_names_follow_the_unix_rules(#[fixture(unicode_home)] home: &Path) {
    let os = os(home);
    for name in ["a?b", "a:b", "CON", "trailing.", "a b", "\u{416}", &"x".repeat(255)] {
        assert_eq!(os.file_name_problem(name), None, "{name:?}");
    }
    for name in ["", "a/b", "a\0b", &"x".repeat(256)] {
        assert!(os.file_name_problem(name).is_some(), "{name:?}");
    }
}

fn ready_with(home: &Path, code: u32, reply: &str) -> crate::Result<Readiness> {
    let reply = reply.to_owned();
    let rig = Rig::with(home, |options| options.cloud_init = Some((code, reply)));
    let session = rig.connect();
    os(home).wait_ready(&session)
}

#[skuld::test]
fn wait_ready_runs_cloud_inits_status_and_reads_its_reply(#[fixture(unicode_home)] home: &Path) {
    assert_eq!(
        ready_with(
            home,
            0,
            r#"{"status": "done", "extended_status": "done", "errors": []}"#
        )
        .unwrap(),
        Readiness::Ready
    );
    let degraded = ready_with(
        home,
        2,
        r#"{"status": "done", "extended_status": "degraded done", "errors": [], "recoverable_errors": {"WARNING": ["x"]}}"#,
    )
    .unwrap();
    assert!(
        matches!(&degraded, Readiness::Degraded(text) if text.contains("degraded done")),
        "{degraded:?}"
    );
    let error = ready_with(home, 1, r#"{"status": "error", "errors": ["boom"]}"#).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(error.message().contains("boom"), "{}", error.message());
}

#[skuld::test]
fn wait_ready_on_a_guest_without_cloud_init_is_an_error_carrying_the_output(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let error = os(home).wait_ready(&rig.connect()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(error.message().contains("127"), "{}", error.message());
}
