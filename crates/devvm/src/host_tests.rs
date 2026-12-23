use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::OtherHost;
use super::{
    Comparison, FileId, HeldFile, HoldOutcome, Host, MakePrivateError, MakePrivateOutcome, current, host_exit_width,
    major_minor, require_macos,
};
use crate::exit::ExitWidth;
use crate::test_groups::{Group, PINNED_CHILD, acp_1252, symlinks};
use crate::test_support::file_mode;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::helper;
use crate::test_support::host::TestHost;
use crate::test_support::other_account::a_directory_of_another_account;
use crate::test_support::symlink::symlink;
use crate::{Arch, ErrorKind};
#[cfg(windows)]
use skuld::env;

#[skuld::test]
fn unsupported_host_exit_width_is_low_byte() {
    assert_eq!(OtherHost.exit_width(), ExitWidth::LowByte);
}

#[skuld::test]
fn unsupported_host_names_itself_in_unavailable() {
    let missing = OtherHost.accelerator(Arch::host()).unwrap_err().missing;
    assert_eq!(
        missing,
        format!(
            "{} hosts are not supported in this version of devvm",
            std::env::consts::OS
        )
    );
}

#[skuld::test]
fn a_mac_has_the_macos_it_needs_from_the_required_major_version_on() {
    type Version = std::io::Result<Option<(u32, u32)>>;
    type Outcome = Result<(u32, u32), &'static str>;
    let cases: [(Version, Outcome); 7] = [
        (Ok(Some((15, 6))), Err("it needs macOS 26; this Mac runs macOS 15.6")),
        (Ok(Some((25, 9))), Err("it needs macOS 26; this Mac runs macOS 25.9")),
        (Ok(Some((26, 0))), Ok((26, 0))),
        (Ok(Some((26, 4))), Ok((26, 4))),
        (Ok(Some((27, 3))), Ok((27, 3))),
        (Ok(None), Err("it needs macOS 26; this host is not macOS")),
        (
            Err(std::io::Error::other("sysctl said no")),
            Err("it needs macOS 26; cannot tell this Mac's version: sysctl said no"),
        ),
    ];
    for (version, expected) in cases {
        let found = require_macos(26, "it needs macOS 26", "this Mac", &version);
        assert_eq!(
            found.map_err(|e| (e.kind(), e.message().to_owned())),
            expected.map_err(|why| (ErrorKind::Unavailable, why.to_owned())),
            "{version:?}"
        );
    }
}

/// What the `console-window` helper says about its own console: whether it has a window, and whether it has a console
/// at all. Not how many processes share the console: other tests start and end processes on it meanwhile.
#[derive(Debug, PartialEq, Eq)]
struct ConsoleFacts {
    window: String,
    attached: bool,
}

/// The helper's own console facts when started from `cmd`.
fn console_facts(mut cmd: cosca::Command) -> ConsoleFacts {
    let output = cmd.output().expect("the helper should run");
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let field = |name: &str| {
        text.split(' ')
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_else(|| panic!("the helper printed no {name}: {text}"))
            .to_owned()
    };
    ConsoleFacts {
        window: field("window="),
        attached: field("console=") != "0",
    }
}

fn console_window_command() -> cosca::Command {
    helper::cosca_command("console-window", &[])
}

/// A child that was not detached, started with `CREATE_NO_WINDOW`: on Windows it has a console of its own with no
/// window, whether or not this process has a console. Without the flag, a parent with no console would give it a new
/// console with a window.
fn undetached_control() -> ConsoleFacts {
    let mut cmd = console_window_command();
    cmd.no_window();
    let facts = console_facts(cmd);
    assert!(
        facts.attached,
        "a child that is not detached should have a console: {facts:?}"
    );
    assert_ne!(facts.window, "window", "the control should have no window: {facts:?}");
    facts
}

#[skuld::test]
fn unsupported_host_detach_changes_nothing() {
    let mut cmd = console_window_command();
    cmd.no_window();
    OtherHost.detach(&mut cmd).unwrap();
    assert_eq!(console_facts(cmd), undetached_control());
}

#[skuld::test]
fn current_host_exit_width_matches_the_os() {
    let expected = if cfg!(windows) {
        ExitWidth::Full32
    } else {
        ExitWidth::LowByte
    };
    assert_eq!(host_exit_width(), expected);
    assert_eq!(current().exit_width(), expected);
}

#[cfg(windows)]
#[skuld::test]
fn windows_host_exit_width_is_full32() {
    assert_eq!(super::windows::WindowsHost.exit_width(), ExitWidth::Full32);
}

#[cfg(windows)]
#[skuld::test]
fn windows_host_detach_leaves_the_child_without_a_console() {
    // With `no_window`, a detach that stopped detaching gives the child a windowless console, never a window.
    let mut cmd = console_window_command();
    cmd.no_window();
    super::windows::WindowsHost.detach(&mut cmd).unwrap();

    let detached = console_facts(cmd);
    undetached_control();
    assert!(!detached.attached, "a detached child has no console: {detached:?}");
}

#[skuld::test]
fn test_host_accelerates_with_tcg_and_detaches_like_the_current_host() {
    let host = TestHost;
    assert!(matches!(host.accelerator(Arch::host()), Ok(super::Accel::Tcg)));
    assert_eq!(host.exit_width(), current().exit_width());
    let (mut ours, mut current_hosts) = (console_window_command(), console_window_command());
    ours.no_window();
    current_hosts.no_window();
    host.detach(&mut ours).unwrap();
    current().detach(&mut current_hosts).unwrap();
    assert_eq!(console_facts(ours), console_facts(current_hosts));
}

#[cfg(windows)]
#[skuld::test]
fn quiet_sets_create_no_window() {
    let mut cmd = helper::command("console-window", &[]);
    current().quiet(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(output.status.success());
    // A console of its own (only this process is on it) that has no window. Without the flag the child shares its
    // parent's console, or gets a new one with a window when the parent has none.
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "window=none console=1");
}

#[cfg(not(windows))]
#[skuld::test]
fn quiet_leaves_a_command_runnable() {
    let mut cmd = helper::command("console-window", &[]);
    current().quiet(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "window=n/a console=n/a");
}

#[skuld::test]
fn unsupported_host_has_no_system_dirs() {
    assert!(OtherHost.system_dirs().is_none());
}

#[cfg(windows)]
#[skuld::test]
fn windows_host_system_dirs_come_from_the_os_and_not_the_environment(#[fixture(env)] env: &skuld::EnvGuard) {
    for name in ["SystemRoot", "SYSTEMROOT", "windir", "WINDIR"] {
        env.set(name, "Z:/not/windows");
    }
    let dirs = super::windows::WindowsHost
        .system_dirs()
        .expect("Windows has system directories");
    assert!(dirs.root.is_dir(), "{}", dirs.root.display());
    assert!(dirs.system32.is_dir(), "{}", dirs.system32.display());
    assert!(dirs.system32.starts_with(&dirs.root));
    assert!(dirs.system32.join("kernel32.dll").is_file());
    assert_ne!(dirs.root, Path::new("Z:/not/windows"));
}

#[skuld::test]
fn write_private_is_create_new_and_owner_only(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("private key");
    current().write_private(&path, b"secret").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"secret");
    assert_eq!(file_mode::mode(&path), cfg!(unix).then_some(0o600));
    #[cfg(windows)]
    assert_private_file_is_the_users_alone(home);

    let error = current().write_private(&path, b"other").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"secret",
        "an existing file is left alone"
    );
}

#[skuld::test]
fn write_private_returns_the_file_it_made_open_after_its_bytes(#[fixture(unicode_home)] home: &Path) {
    use std::io::Write;

    let path = home.join("private log");
    let mut file = current().write_private(&path, b"first ").unwrap();
    file.write_all(b"second").unwrap();
    drop(file);
    assert_eq!(std::fs::read(&path).unwrap(), b"first second");
}

#[skuld::test]
fn write_private_returns_a_file_that_appends_after_it_is_cut_from_outside(#[fixture(unicode_home)] home: &Path) {
    use std::io::Write;

    let path = home.join("private log");
    let mut file = current().write_private(&path, b"first").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    file.write_all(b"second").unwrap();
    drop(file);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"second",
        "a record after a cut lands at the new end, not behind a hole"
    );
}

/// Writes a private file into a directory that hands `BUILTIN\Users` read to what is created in it, as a directory
/// under `C:\Users` does. OpenSSH for Windows ignores a private key whose DACL lets anyone else read it.
#[cfg(windows)]
fn assert_private_file_is_the_users_alone(home: &Path) {
    use crate::host::windows::user::current_sid;
    use crate::test_support::file_security::{Security, set_protected_dacl};
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    const USERS: &str = "S-1-5-32-545";
    let me = current_sid().unwrap();
    let shared = home.join("shared");
    std::fs::create_dir(&shared).unwrap();
    set_protected_dacl(&shared, &format!("D:P(A;OICI;FA;;;{me})(A;OICI;GR;;;BU)"));

    let ordinary = shared.join("ordinary");
    std::fs::write(&ordinary, b"x").unwrap();
    let inherited = Security::of(&ordinary).allowed_sids();
    assert!(
        inherited.iter().any(|sid| sid == USERS),
        "a new file in the directory must inherit Users read: {inherited:?}"
    );

    let key = shared.join("key");
    current().write_private(&key, b"secret").unwrap();
    let security = Security::of(&key);
    assert!(security.dacl_is_protected(), "the DACL must be protected");
    let [entry] = security.allowed().try_into().unwrap_or_else(|entries: Vec<_>| {
        panic!("the DACL must have one entry, not {}", entries.len());
    });
    assert_eq!(entry.sid, me);
    assert_eq!(entry.mask, FILE_ALL_ACCESS, "the entry must grant full access");
    assert_eq!(entry.flags, 0, "the entry must have no inherit flags");
    // The default owner: the user, or Administrators for an elevated token. OpenSSH accepts both.
    let owner = security.owner();
    assert!(
        owner == me || owner == "S-1-5-32-544",
        "the owner must be the user or Administrators, not {owner}"
    );
}

#[skuld::test]
fn make_private_takes_an_existing_file_to_the_users_alone(#[fixture(unicode_home)] home: &Path) {
    let loose = home.join("loose");
    std::fs::create_dir(&loose).unwrap();
    #[cfg(windows)]
    let me = crate::test_support::private_files::let_other_accounts_write_below(&loose);
    let path = loose.join("older key");
    std::fs::write(&path, b"secret").unwrap();
    file_mode::set_mode(&path, 0o644);

    assert_eq!(current().make_private(&path).unwrap(), MakePrivateOutcome::Changed);

    assert_eq!(file_mode::mode(&path), cfg!(unix).then_some(0o600));
    #[cfg(windows)]
    crate::test_support::private_files::assert_is_the_users_alone(&path, &me);
    assert_eq!(std::fs::read(&path).unwrap(), b"secret", "the contents are left alone");
    assert_eq!(
        current().make_private(&path).unwrap(),
        MakePrivateOutcome::Unchanged,
        "a file that is private already is left as it is"
    );
}

#[skuld::test]
fn make_private_leaves_a_file_write_private_made(#[fixture(unicode_home)] home: &Path) {
    let loose = home.join("loose");
    std::fs::create_dir(&loose).unwrap();
    #[cfg(windows)]
    crate::test_support::private_files::let_other_accounts_write_below(&loose);
    let path = loose.join("key");
    current().write_private(&path, b"secret").unwrap();

    assert_eq!(current().make_private(&path).unwrap(), MakePrivateOutcome::Unchanged);
}

/// A link at a key's name is nothing devvm made: it is refused on every host, and what it leads to keeps its
/// permissions.
#[skuld::test]
fn make_private_of_a_link_is_refused_and_leaves_what_it_leads_to(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let loose = home.join("loose");
    std::fs::create_dir(&loose).unwrap();
    #[cfg(windows)]
    crate::test_support::private_files::let_other_accounts_write_below(&loose);
    let target = loose.join("target");
    std::fs::write(&target, b"secret").unwrap();
    file_mode::set_mode(&target, 0o644);
    #[cfg(windows)]
    let allowed_before = crate::test_support::file_security::Security::of(&target).allowed_sids();
    let link = loose.join("client");
    symlink(&target, &link);

    let error = current().make_private(&link).unwrap_err();

    let MakePrivateError::Check(source) = &error else {
        panic!("a link is not looked through, so its protection is not known: {error:?}")
    };
    assert_eq!(source.kind(), std::io::ErrorKind::InvalidInput, "{source}");
    assert!(source.to_string().ends_with("is a link"), "{source}");
    assert_eq!(file_mode::mode(&target), cfg!(unix).then_some(0o644));
    #[cfg(windows)]
    assert_eq!(
        crate::test_support::file_security::Security::of(&target).allowed_sids(),
        allowed_before,
        "the file the link leads to is not restricted"
    );
}

#[skuld::test]
fn make_private_of_a_missing_file_is_not_found(#[fixture(unicode_home)] home: &Path) {
    let error = current().make_private(&home.join("absent")).unwrap_err();
    let MakePrivateError::Check(source) = &error else {
        panic!("a missing file has no protection to look at: {error:?}")
    };
    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
}

#[skuld::test]
fn set_mtime_sets_the_time_of_a_directory_and_of_a_read_only_file(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("dir");
    std::fs::create_dir(&dir).unwrap();
    let file = home.join("read-only.txt");
    std::fs::write(&file, "x").unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    for path in [&dir, &file] {
        current().set_mtime(path, 1_000_000_000).unwrap();
        let since = std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(since.as_secs(), 1_000_000_000, "{}", path.display());
    }
    // Removable again, whatever the platform makes of a read-only file.
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "a temporary file in the test's own directory"
    )]
    {
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&file, permissions).unwrap();
    }
}

/// The whole second a time falls in, counted from 1970 and rounded down: what is kept on every file system, whatever
/// finer resolution it has.
fn whole_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        Err(before) => {
            let ago = before.duration();
            -(ago.as_secs() as i64) - i64::from(ago.subsec_nanos() > 0)
        }
    }
}

/// A date before 1970, a whole second or with a fraction, and a date after it with a fraction, each land in the second
/// they fall in. `SystemTime` cannot hold a time before 1601 on Windows, so none is tried.
#[skuld::test]
fn set_modified_sets_dates_before_1970_and_dates_with_a_fraction(#[fixture(unicode_home)] home: &Path) {
    let file = home.join("dated.txt");
    std::fs::write(&file, b"x").unwrap();
    for (before, secs, nanos) in [
        (true, 86_400, 0),
        (true, 86_400, 250_000_000),
        (true, 631_152_000, 0),
        (false, 1_000_000_000, 750_000_000),
    ] {
        let time = if before {
            UNIX_EPOCH - Duration::new(secs, nanos)
        } else {
            UNIX_EPOCH + Duration::new(secs, nanos)
        };
        crate::host::set_modified(&file, time).unwrap();
        let stored = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(whole_seconds(stored), whole_seconds(time), "{time:?}");
    }
}

/// A copy writes into a temporary it created: one whose name is taken is someone else's, and is left as it is.
#[skuld::test]
fn create_new_with_mode_refuses_a_file_that_is_there(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("taken");
    std::fs::write(&path, b"theirs").unwrap();
    let error = current().create_new_with_mode(&path, 0o644).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), b"theirs");
}

#[skuld::test]
fn a_failed_cleanup_of_a_partial_file_is_named_next_to_the_write_error(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("key");
    let write_error = std::io::Error::new(std::io::ErrorKind::StorageFull, "the disk is full");

    let error = super::after_failed_write(&path, write_error, || {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is locked",
        ))
    });

    assert_eq!(
        error.kind(),
        std::io::ErrorKind::StorageFull,
        "the write error stays the error"
    );
    let text = error.to_string();
    assert!(text.contains("the disk is full"), "{text}");
    assert!(
        text.contains("key") && text.contains("the file is locked"),
        "the partial file and why it stays are not named: {text}"
    );
}

#[skuld::test]
fn a_cleaned_up_partial_file_leaves_the_write_error_as_it_was(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("key");
    std::fs::write(&path, b"half").unwrap();

    let error = super::after_failed_write(&path, std::io::Error::other("the disk is full"), || {
        std::fs::remove_file(&path)
    });

    assert_eq!(error.to_string(), "the disk is full");
    assert!(!path.exists());
}

#[cfg(windows)]
#[skuld::test]
fn a_second_failure_while_replacing_a_file_is_named_next_to_the_first() {
    let first = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied");
    let second = std::io::Error::other("the attribute is locked");
    let error = super::windows::also_failed(first, "clearing the read-only attribute", second);
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "the first failure stays the kind"
    );
    let text = error.to_string();
    for part in [
        "access denied",
        "clearing the read-only attribute",
        "the attribute is locked",
    ] {
        assert!(text.contains(part), "{part} is missing: {text}");
    }
}

// Replacing a file ====================================================================================================

/// What a copy meets in a destination tree: a symlink to a directory where the guest has a file or a file symlink.
#[skuld::test]
fn replace_file_replaces_a_symlink_to_a_directory_and_leaves_the_directory(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let real = home.join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("held"), "kept").unwrap();
    let link_to_file = home.join("target.txt");
    std::fs::write(&link_to_file, "pointed at").unwrap();
    for (n, as_link) in [false, true].into_iter().enumerate() {
        let (from, to) = (home.join(format!("from{n}")), home.join(format!("to{n}")));
        symlink(&real, &to);
        if as_link {
            symlink(&link_to_file, &from);
        } else {
            std::fs::write(&from, "new").unwrap();
        }
        current().replace_file(&from, &to).unwrap();
        let meta = std::fs::symlink_metadata(&to).unwrap();
        assert_eq!(meta.file_type().is_symlink(), as_link, "link source: {as_link}");
        assert!(!std::fs::metadata(&to).unwrap().is_dir(), "link source: {as_link}");
        assert!(!from.exists(), "link source: {as_link}");
        assert_eq!(std::fs::read_to_string(real.join("held")).unwrap(), "kept");
    }
}

// Publishing a directory ==============================================================================================

/// Runs `check` on the host this build runs on and on the host that only the tests of the shared rules use.
fn on_both_hosts(check: impl Fn(&dyn Host)) {
    check(current());
    check(&OtherHost);
}

/// A directory `name` below `home` holding the file `held`.
fn dir_with_a_file(home: &Path, name: &str) -> std::path::PathBuf {
    let dir = home.join(name);
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("held"), name).unwrap();
    dir
}

#[skuld::test]
fn publish_dir_moves_a_directory_to_a_name_nobody_has(#[fixture(unicode_home)] home: &Path) {
    on_both_hosts(|host| {
        let (from, to) = (dir_with_a_file(home, "from"), home.join("to"));
        host.publish_dir(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read_to_string(to.join("held")).unwrap(), "from");
        std::fs::remove_dir_all(&to).unwrap();
    });
}

#[skuld::test]
fn publish_dir_never_replaces_what_is_there_not_even_an_empty_directory(#[fixture(unicode_home)] home: &Path) {
    on_both_hosts(|host| {
        let from = dir_with_a_file(home, "from");
        let empty = home.join("empty");
        std::fs::create_dir(&empty).unwrap();
        let file = home.join("file");
        std::fs::write(&file, "mine").unwrap();
        for taken in [&empty, &file] {
            let error = host.publish_dir(&from, taken).unwrap_err();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists,
                "{}: {error}",
                taken.display()
            );
        }
        assert!(
            empty.read_dir().unwrap().next().is_none(),
            "the empty directory is still empty"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(
            std::fs::read_to_string(from.join("held")).unwrap(),
            "from",
            "the source is untouched"
        );
        std::fs::remove_dir_all(&from).unwrap();
        std::fs::remove_dir_all(&empty).unwrap();
        std::fs::remove_file(&file).unwrap();
    });
}

#[skuld::test]
fn sync_dir_flushes_a_directory_that_exists(#[fixture(unicode_home)] home: &Path) {
    on_both_hosts(|host| host.sync_dir(home).unwrap());
}

/// Where a directory is flushed through a handle (Unix), a directory that is not there is an error, so the call is not
/// a stub that answers `Ok`. NTFS journals its directories and flushes nothing.
#[skuld::test]
fn sync_dir_of_a_missing_directory_fails_where_directories_are_flushed(#[fixture(unicode_home)] home: &Path) {
    let missing = home.join("missing");
    let error = current().sync_dir(&missing);
    match cfg!(unix) {
        true => assert_eq!(error.unwrap_err().kind(), std::io::ErrorKind::NotFound),
        false => error.unwrap(),
    }
}

// The ANSI code page ==================================================================================================

/// The locale whose ANSI code page is 1252 on every host, whatever the host's own locale.
const PINNED_LOCALE: &str = "en-US";

const GROUP_TEST: &str = "the_host_code_page_is_1252";

/// Needs the ANSI code page to be 1252: a host whose own is, and the child the pinning test starts. Fails on any other
/// host unless the group is off. Repeats the group's precondition, so a group that passed without the code page being
/// 1252 fails here.
#[skuld::test]
fn the_host_code_page_is_1252(#[fixture(acp_1252)] _group: &Group) {
    assert_eq!(current().ansi_code_page(), Some(1252));
}

#[skuld::test]
fn ansi_code_page_is_some_on_windows_and_none_elsewhere() {
    assert_eq!(current().ansi_code_page().is_some(), cfg!(windows));
    assert_eq!(OtherHost.ansi_code_page(), None);
}

/// A manifest that gives the process the ANSI code page of a locale. Windows reads `<exe>.manifest` for an executable
/// that has no embedded manifest, which the lib test binary does not.
fn pinning_manifest(locale: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">{locale}</activeCodePage>
    </windowsSettings>
  </application>
</assembly>
"#
    )
}

fn can_pin_code_page_1252() -> Result<(), String> {
    if std::env::var_os(PINNED_CHILD).is_some() {
        return Err(format!("{PINNED_CHILD} is set: this is the pinned run"));
    }
    match current().ansi_code_page() {
        None => Err("this host has no ANSI code page".to_owned()),
        Some(1252) => Err("this host's ANSI code page is already 1252".to_owned()),
        Some(_) => Ok(()),
    }
}

/// Whether the libtest report in `stdout` lists `test` as passed (`test <name> ... ok`, padded between the words).
fn reports_passed(stdout: &str, test: &str) -> bool {
    stdout.lines().any(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        words == ["test", test, "...", "ok"]
    })
}

/// Covers 1252 on a host whose own code page is another: runs the whole lib suite in a copy of this binary whose
/// manifest pins `en-US`. Requires the child's report to list the group test as passed, so a pin that did not take
/// fails.
#[skuld::test(requires = [can_pin_code_page_1252])]
fn the_lib_suite_passes_in_a_process_pinned_to_acp_1252() {
    let dir = skuld::TempDir::new().unwrap_or_else(|e| panic!("cannot create a temp dir for the pinned binary: {e}"));
    let exe = dir.join("devvm-lib-acp-1252.exe");
    let this_exe = std::env::current_exe().unwrap_or_else(|e| panic!("cannot find the path of this test binary: {e}"));
    std::fs::copy(&this_exe, &exe)
        .unwrap_or_else(|e| panic!("cannot copy {} to {}: {e}", this_exe.display(), exe.display()));
    let manifest = dir.join("devvm-lib-acp-1252.exe.manifest");
    std::fs::write(&manifest, pinning_manifest(PINNED_LOCALE))
        .unwrap_or_else(|e| panic!("cannot write the manifest {}: {e}", manifest.display()));

    let mut cmd = std::process::Command::new(&exe);
    cmd.env("DEVVM_TEST_VM", "0")
        .env("DEVVM_TEST_EXFAT_VOLUME", "0")
        .env("DEVVM_TEST_ACP_1252", "1")
        .env(PINNED_CHILD, PINNED_LOCALE)
        .env_remove("SKULD_LABELS")
        .env_remove(helper::HELPER_VAR)
        .arg("--color=never");
    current().quiet(&mut cmd);
    let output = cmd.output().unwrap_or_else(|e| {
        panic!(
            "cannot start {} with activeCodePage={PINNED_LOCALE}: {e}",
            exe.display()
        )
    });
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "the lib suite failed at ANSI code page 1252 (manifest activeCodePage={PINNED_LOCALE}; {}):
{stdout}
{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        reports_passed(&stdout, GROUP_TEST),
        "the pinned run (manifest activeCodePage={PINNED_LOCALE}) exited 0 but its report does not list {GROUP_TEST} \
         as passed, so nothing shows it ran at 1252:\n{stdout}",
    );
}

#[skuld::test]
fn only_windows_compares_environment_variable_names_without_case() {
    let ignores_case = cfg!(windows);
    for host in [current(), &TestHost as &dyn Host] {
        assert_eq!(
            host.env_name_strip_prefix("git_dir".as_ref(), "GIT_").is_some(),
            ignores_case
        );
        assert_eq!(
            host.env_name_strip_prefix("GIT_DIR".as_ref(), "GIT_").as_deref(),
            Some("DIR")
        );
    }
    assert_eq!(OtherHost.env_name_strip_prefix("git_dir".as_ref(), "GIT_"), None);
    assert_eq!(
        OtherHost.env_name_strip_prefix("GIT_".as_ref(), "GIT_").as_deref(),
        Some("")
    );
    assert_eq!(OtherHost.env_name_strip_prefix("GIT".as_ref(), "GIT_"), None);
}

#[skuld::test]
fn an_unsupported_host_puts_the_runtime_directory_under_tmpdir_per_user() {
    let tmp = std::env::temp_dir();
    let var = |name: &str| (name == "TMPDIR").then(|| tmp.clone().into_os_string());
    let dir = OtherHost.run_dir_default(&var).unwrap();
    assert_eq!(dir, tmp.join("devvm-run-0"));
}

// The runtime directory -----------------------------------------------------------------------------------------------

#[skuld::test]
fn create_runtime_dir_makes_the_directory_and_accepts_it_again(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("run");
    current().create_runtime_dir(&dir).unwrap();
    assert!(dir.is_dir());
    current().create_runtime_dir(&dir).unwrap();
}

#[skuld::test]
fn create_runtime_dir_makes_one_level_and_a_missing_parent_is_not_found(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("missing").join("run");
    let error = current().create_runtime_dir(&dir).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    assert!(!home.join("missing").exists());
}

#[skuld::test]
fn a_file_at_the_runtime_dir_path_is_refused(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("run");
    std::fs::write(&path, b"mine").unwrap();
    let error = current().create_runtime_dir(&path).unwrap_err();
    assert!(error.to_string().contains("not a directory"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
}

/// A directory the test user does not own: `C:\ProgramData` is owned by the system, `/` by root. Nothing is written
/// into it.
#[skuld::test]
fn a_directory_owned_by_someone_else_is_refused_naming_the_owner() {
    let system = a_directory_of_another_account();
    let error = current().create_runtime_dir(&system).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{error}");
    let text = error.to_string();
    assert!(text.contains(&system.display().to_string()), "{text}");
    assert!(text.contains("is owned by") && text.contains("not by you"), "{text}");
}

/// The check `create_runtime_dir` applies to a directory that exists, without making one.
#[skuld::test]
fn accept_runtime_dir_makes_nothing_and_a_missing_directory_is_not_found(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("run");
    let error = current().accept_runtime_dir(&dir).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    assert!(!dir.exists());
}

#[skuld::test]
fn accept_runtime_dir_accepts_the_directory_create_runtime_dir_made(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("run");
    current().create_runtime_dir(&dir).unwrap();
    current().accept_runtime_dir(&dir).unwrap();
}

#[skuld::test]
fn accept_runtime_dir_refuses_a_file(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("run");
    std::fs::write(&path, b"mine").unwrap();
    let error = current().accept_runtime_dir(&path).unwrap_err();
    assert!(error.to_string().contains("not a directory"), "{error}");
}

#[skuld::test]
fn accept_runtime_dir_refuses_a_directory_owned_by_someone_else_naming_the_owner() {
    let system = a_directory_of_another_account();
    let error = current().accept_runtime_dir(&system).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{error}");
    let text = error.to_string();
    assert!(text.contains(&system.display().to_string()), "{text}");
    assert!(text.contains("is owned by") && text.contains("not by you"), "{text}");
}

// File identity -------------------------------------------------------------------------------------------------------

#[skuld::test]
fn file_id_is_equal_for_one_file_and_differs_between_two_that_exist(#[fixture(unicode_home)] home: &Path) {
    let (a, b) = (home.join("a"), home.join("b"));
    std::fs::write(&a, b"").unwrap();
    std::fs::write(&b, b"").unwrap();
    let first = current().file_id(&a).unwrap();
    assert_eq!(first, current().file_id(&a).unwrap());
    assert_ne!(first, current().file_id(&b).unwrap());
}

#[skuld::test]
fn file_id_of_a_missing_file_is_not_found(#[fixture(unicode_home)] home: &Path) {
    let error = current().file_id(&home.join("gone")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
}

#[skuld::test]
fn file_id_of_an_open_file_is_the_id_of_its_name(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("a");
    std::fs::write(&path, b"").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    assert_eq!(
        current().file_id_of_open(&file).unwrap(),
        current().file_id(&path).unwrap()
    );
}

#[skuld::test]
fn file_id_of_an_open_file_stays_when_its_name_leads_to_another_file(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("a");
    std::fs::write(&path, b"").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let before = current().file_id_of_open(&file).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"").unwrap();
    assert_eq!(current().file_id_of_open(&file).unwrap(), before);
    assert_ne!(current().file_id(&path).unwrap(), before);
}

#[skuld::test]
fn a_held_read_opens_the_file_for_reading_and_another_reader_still_opens_it(#[fixture(unicode_home)] home: &Path) {
    use std::io::Read;
    let path = home.join("a");
    std::fs::write(&path, b"windows").unwrap();
    let mut held = current().open_held_read(&path).unwrap();
    let mut bytes = Vec::new();
    held.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"windows");
    // What QEMU does with the ISO: an ordinary read-only open.
    assert_eq!(std::fs::read(&path).unwrap(), b"windows");
}

#[skuld::test]
fn the_final_path_of_a_held_file_leads_to_that_file(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("a");
    std::fs::write(&path, b"windows").unwrap();
    let held = current().open_held_read(&path).unwrap();
    let final_path = current().final_path_of_open(&held, &path).unwrap();
    assert_eq!(
        current().file_id(&final_path).unwrap(),
        current().file_id(&path).unwrap()
    );
}

#[skuld::test]
fn an_unsupported_host_that_cannot_tell_files_apart_gives_the_canonical_path(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("a");
    std::fs::write(&path, b"windows").unwrap();
    let held = OtherHost.open_held_read(&path).unwrap();
    assert_eq!(
        OtherHost.final_path_of_open(&held, &path).unwrap(),
        std::fs::canonicalize(&path).unwrap()
    );
}

#[skuld::test]
fn a_held_read_of_a_missing_file_is_not_found(#[fixture(unicode_home)] home: &Path) {
    let error = current().open_held_read(&home.join("gone")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
}

#[skuld::test]
fn a_sweep_removes_what_it_is_told_is_a_leftover_and_nothing_else(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("a.tmp"), b"half").unwrap();
    std::fs::create_dir(home.join("b.tmp")).unwrap();
    std::fs::write(home.join("b.tmp").join("inside"), b"half").unwrap();
    std::fs::write(home.join("keep.json"), b"{}").unwrap();

    let warnings = super::sweep(home, &|name| name.ends_with(".tmp"), &super::remove_tree).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    let mut left: Vec<_> = std::fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert!(left.iter().any(|name| name == "keep.json"));
    assert!(
        !left.iter().any(|name| name.to_string_lossy().ends_with(".tmp")),
        "{left:?}"
    );
}

#[skuld::test]
fn a_leftover_a_sweep_cannot_remove_is_a_warning_naming_it_and_the_rest_still_go(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("stuck.tmp"), b"x").unwrap();
    std::fs::write(home.join("other.tmp"), b"x").unwrap();
    let refuse = |path: &Path| {
        if path.ends_with("stuck.tmp") {
            return Err(std::io::Error::other("held by a scanner"));
        }
        std::fs::remove_file(path)
    };
    let warnings = super::sweep(home, &|name| name.ends_with(".tmp"), &refuse).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("stuck.tmp") && warnings[0].contains("held by a scanner"),
        "{warnings:?}"
    );
    assert!(home.join("stuck.tmp").exists());
    assert!(!home.join("other.tmp").exists());
}

#[skuld::test]
fn an_entry_a_sweep_cannot_read_is_a_warning_and_the_entries_after_it_are_still_swept(
    #[fixture(unicode_home)] home: &Path,
) {
    std::fs::write(home.join("before.tmp"), b"x").unwrap();
    std::fs::write(home.join("after.tmp"), b"x").unwrap();
    let listing = vec![
        Ok(home.join("before.tmp")),
        Err(std::io::Error::other("the listing broke")),
        Ok(home.join("after.tmp")),
    ];
    let warnings = super::sweep_listed(home, listing, &|name| name.ends_with(".tmp"), &super::remove_tree);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("the listing broke") && warnings[0].contains(&*home.to_string_lossy()),
        "{warnings:?}"
    );
    assert!(!home.join("before.tmp").exists());
    assert!(!home.join("after.tmp").exists());
}

#[skuld::test]
fn a_sweep_of_a_directory_that_cannot_be_listed_is_an_error_naming_it(#[fixture(unicode_home)] home: &Path) {
    let missing = home.join("missing");
    let error = super::sweep(&missing, &|_| true, &super::remove_tree).unwrap_err();
    assert!(error.message().contains("missing"), "{error}");
}

#[skuld::test]
fn the_volume_of_the_test_home_takes_locks(#[fixture(unicode_home)] home: &Path) {
    let file = std::fs::File::create(home.join("a")).unwrap();
    assert!(current().volume_has_posix_unlink_rename(&file).unwrap());
}

#[skuld::test]
fn comparing_a_file_id_with_a_look_at_a_name_says_same_different_or_absent() {
    let id = FileId { volume: 1, file: 2 };
    let other = FileId { volume: 1, file: 3 };
    assert_eq!(id.compare(Ok(id)).unwrap(), Comparison::Same);
    assert_eq!(id.compare(Ok(other)).unwrap(), Comparison::Different);
    for kind in [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::NotADirectory,
        std::io::ErrorKind::InvalidFilename,
    ] {
        assert_eq!(id.compare(Err(kind.into())).unwrap(), Comparison::Absent, "{kind:?}");
    }
    let error = id
        .compare(Err(std::io::ErrorKind::PermissionDenied.into()))
        .expect_err("a look that failed is no answer");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[skuld::test]
fn a_file_id_reads_back_from_its_text() {
    let id = FileId {
        volume: 0xdead_beef_0000_0001,
        file: (1u128 << 100) | 7,
    };
    let json = serde_json::to_string(&id).unwrap();
    assert!(json.starts_with('"'), "JSON has no 128-bit number: {json}");
    assert_eq!(serde_json::from_str::<FileId>(&json).unwrap(), id);
    assert!(serde_json::from_str::<FileId>("\"nonsense\"").is_err());
}

// Holds ---------------------------------------------------------------------------------------------------------------

fn taken(outcome: std::io::Result<HoldOutcome>) -> Box<dyn super::Hold> {
    match outcome.unwrap() {
        HoldOutcome::Taken(hold) => hold,
        other => panic!("expected to take the hold, got {other:?}"),
    }
}

#[skuld::test]
fn a_new_hold_creates_the_file_and_nobody_else_takes_it(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = current().hold_new(&path).unwrap();
    assert!(path.exists());
    assert!(matches!(current().hold_existing(&path).unwrap(), HoldOutcome::Busy));
    let error = current().hold_new(&path).expect_err("the name is taken");
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    drop(hold);
    assert!(path.exists(), "dropping a hold leaves the file");
}

#[skuld::test]
fn a_hold_is_free_once_its_holder_is_gone(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    drop(current().hold_new(&path).unwrap());
    let hold = taken(current().hold_existing(&path));
    assert!(matches!(current().hold_existing(&path).unwrap(), HoldOutcome::Busy));
    drop(hold);
    drop(taken(current().hold_existing(&path)));
}

#[skuld::test]
fn a_missing_file_is_no_hold(#[fixture(unicode_home)] home: &Path) {
    assert!(matches!(
        current().hold_existing(&home.join("gone")).unwrap(),
        HoldOutcome::Absent
    ));
    assert!(
        !home.join("gone").exists(),
        "a hold on an existing file creates nothing"
    );
}

/// A duplicate of the held file is another handle to the same open file, which keeps the hold when the holder closes
/// its own.
#[skuld::test]
fn a_duplicate_of_the_held_file_keeps_the_hold_when_the_holder_is_gone(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = current().hold_new(&path).unwrap();
    let duplicate = hold.file().try_clone().unwrap();
    drop(hold);
    assert!(matches!(current().hold_existing(&path).unwrap(), HoldOutcome::Busy));
    drop(duplicate);
    drop(taken(current().hold_existing(&path)));
}

/// The shared hold of the file `path`, which is made if it is missing.
fn made_shared(host: &dyn Host, path: &Path) -> Box<dyn HeldFile> {
    host.hold_shared(path)
        .unwrap()
        .expect("nobody holds the file exclusively")
}

/// The shared hold `outcome` took; a refusal fails the test.
fn taken_shared(outcome: std::io::Result<HoldOutcome<dyn HeldFile>>) -> Box<dyn HeldFile> {
    match outcome.unwrap() {
        HoldOutcome::Taken(hold) => hold,
        other => panic!("expected to take the shared hold, got {other:?}"),
    }
}

#[skuld::test]
fn shared_holds_go_together_and_refuse_an_exclusive_one_until_the_last_is_gone(#[fixture(unicode_home)] home: &Path) {
    for (name, host) in [("current", current()), ("other", &OtherHost as &dyn Host)] {
        let path = home.join(name);
        let first = made_shared(host, &path);
        let second = taken_shared(host.hold_shared_existing(&path));

        assert!(
            matches!(host.hold_existing(&path).unwrap(), HoldOutcome::Busy),
            "{name}"
        );
        drop(first);
        assert!(
            matches!(host.hold_existing(&path).unwrap(), HoldOutcome::Busy),
            "{name}"
        );
        drop(second);
        let exclusive = taken(host.hold_existing(&path));
        assert!(
            matches!(host.hold_shared_existing(&path).unwrap(), HoldOutcome::Busy),
            "{name}"
        );
        assert!(host.hold_shared(&path).unwrap().is_none(), "{name}");
        drop(exclusive);
        drop(taken_shared(host.hold_shared_existing(&path)));
    }
}

#[skuld::test]
fn a_shared_hold_makes_a_missing_file_only_when_asked_to(#[fixture(unicode_home)] home: &Path) {
    for (name, host) in [("current", current()), ("other", &OtherHost as &dyn Host)] {
        let path = home.join(name);
        assert!(
            matches!(host.hold_shared_existing(&path).unwrap(), HoldOutcome::Absent),
            "{name}"
        );
        assert!(!path.exists(), "{name}");

        drop(made_shared(host, &path));

        assert!(path.exists(), "{name}");
        assert!(host.hold_shared(&home.join("gone").join("x")).is_err(), "{name}");
    }
}

/// What lets a VM keep the hold after its devvm is gone: a lock that ends with the holder's own handle does not do.
#[skuld::test]
fn a_duplicate_of_a_file_held_shared_keeps_the_hold_when_the_holder_is_gone(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.lock");
    let hold = made_shared(current(), &path);
    let duplicate = hold.file().try_clone().unwrap();
    drop(hold);
    assert!(matches!(current().hold_existing(&path).unwrap(), HoldOutcome::Busy));
    drop(duplicate);
    drop(taken(current().hold_existing(&path)));
}

#[skuld::test]
fn deleting_a_hold_removes_the_file_and_frees_the_name(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    current().hold_new(&path).unwrap().delete().unwrap();
    assert!(!path.exists());
    drop(current().hold_new(&path).unwrap());
}

/// A duplicate of the file outlives the delete. The name is free at once all the same.
#[skuld::test]
fn a_deleted_hold_frees_its_name_while_a_duplicate_of_the_file_is_open(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = current().hold_new(&path).unwrap();
    let duplicate = hold.file().try_clone().unwrap();

    hold.delete().unwrap();

    drop(current().hold_new(&path).expect("the name is free"));
    drop(duplicate);
}

/// The identity of a held file is read without the data access a hold refuses to anyone else.
#[skuld::test]
fn the_identity_of_a_held_file_can_be_read(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = current().hold_new(&path).unwrap();
    let id = current().file_id(&path).unwrap();
    drop(hold);
    assert_eq!(current().file_id(&path).unwrap(), id);
}

/// The identity comes from the open file, so it is the same file as the name gives while the name is the file's.
#[skuld::test]
fn a_hold_knows_the_identity_of_its_file(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = current().hold_new(&path).unwrap();
    assert_eq!(hold.id().unwrap(), current().file_id(&path).unwrap());
    drop(hold);
    let again = taken(current().hold_existing(&path));
    assert_eq!(again.id().unwrap(), current().file_id(&path).unwrap());
}

#[skuld::test]
fn a_hold_new_that_finds_the_name_taken_leaves_the_taken_file_and_makes_nothing_else(
    #[fixture(unicode_home)] home: &Path,
) {
    let dir = home.join("d");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("x.hold");
    let hold = current().hold_new(&path).unwrap();

    let error = current().hold_new(&path).expect_err("the name is taken");

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["x.hold"]);
    assert_eq!(current().file_id(&path).unwrap(), hold.id().unwrap());
}

// The hold of the hosts that have no Windows: run through `OtherHost`, which has the same hold, everywhere.

/// The name a launch draws is made by linking a file that is held already, from a private name; a file at the private
/// name is another launch's claim in the making, so the name is drawn again.
#[skuld::test]
fn a_hold_new_makes_its_file_under_a_private_name_first(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.sock.hold");
    std::fs::write(home.join("x.sock.hold.new"), b"").unwrap();

    let error = OtherHost.hold_new(&path).expect_err("the private name is taken");

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    assert!(!path.exists());
}

#[skuld::test]
fn a_hold_new_leaves_no_private_name_behind(#[fixture(unicode_home)] home: &Path) {
    let dir = home.join("d");
    std::fs::create_dir(&dir).unwrap();
    let hold = OtherHost.hold_new(&dir.join("x.sock.hold")).unwrap();
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["x.sock.hold"]);
    assert!(matches!(
        OtherHost.hold_existing(&dir.join("x.sock.hold")).unwrap(),
        HoldOutcome::Busy
    ));
    drop(hold);
}

/// A sweep and a record's cleanup can race for one claim: the loser finds the file gone.
#[skuld::test]
fn deleting_a_hold_whose_file_is_already_unlinked_is_fine(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("x.hold");
    let hold = OtherHost.hold_new(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    hold.delete().unwrap();
}

/// A name that is a link is not opened through, on every host: what it leads to is somebody else's file.
#[skuld::test]
fn holding_an_existing_name_that_is_a_symlink_opens_nothing_through_it_on_every_host(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let victim = home.join("victim");
    std::fs::write(&victim, b"theirs").unwrap();
    let link = home.join("x.sock.hold");
    symlink(&victim, &link);
    on_both_hosts(|host| {
        for error in [
            host.hold_existing(&link).unwrap_err(),
            host.hold_shared_existing(&link).unwrap_err(),
            host.hold_shared(&link).unwrap_err(),
        ] {
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
            assert!(error.to_string().contains("is a link"), "{error}");
        }
    });
    std::fs::File::open(&victim)
        .unwrap()
        .try_lock()
        .expect("nobody holds the victim");
}

#[skuld::test]
fn remove_tree_deletes_a_directory_with_everything_under_it(#[fixture(unicode_home)] home: &Path) {
    let tree = home.join("tree");
    std::fs::create_dir_all(tree.join("a").join("b")).unwrap();
    std::fs::write(tree.join("a").join("b").join("f"), "x").unwrap();

    super::remove_tree(&tree).unwrap();

    assert!(std::fs::symlink_metadata(&tree).is_err());
}

#[skuld::test]
fn remove_tree_of_a_path_that_cannot_be_looked_at_says_the_look_failed(#[fixture(unicode_home)] home: &Path) {
    // No file system can use a name with a NUL in it, and that says nothing about what is there: the look fails.
    let path = home.join("a\0b");
    let error = super::remove_tree(&path).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with(&format!("cannot look at {}", path.display())),
        "{error}"
    );
}

#[skuld::test]
fn remove_tree_deletes_a_file_and_a_path_that_is_not_there(#[fixture(unicode_home)] home: &Path) {
    let file = home.join("file");
    std::fs::write(&file, "x").unwrap();

    super::remove_tree(&file).unwrap();
    assert!(std::fs::symlink_metadata(&file).is_err());

    // Missing, below a file (`NotADirectory` on Unix), and a name Windows cannot hold (`InvalidFilename`).
    std::fs::write(&file, "x").unwrap();
    for path in [home.join("missing"), file.join("below"), home.join("a|b")] {
        super::remove_tree(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
    assert!(file.is_file());
}

/// A link at the root is deleted as a link; what it leads to stays. A directory link on Windows is deleted as a
/// directory, which `remove_file` cannot do.
#[skuld::test]
fn remove_tree_deletes_a_link_at_the_root_and_leaves_what_it_leads_to(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let (dir, file) = (home.join("dir"), home.join("file"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("kept"), "x").unwrap();
    std::fs::write(&file, "x").unwrap();
    for (target, link) in [
        (&dir, home.join("to-dir")),
        (&file, home.join("to-file")),
        (&home.join("nowhere"), home.join("dangling")),
    ] {
        symlink(target, &link);

        super::remove_tree(&link).unwrap_or_else(|e| panic!("{}: {e}", link.display()));

        assert!(std::fs::symlink_metadata(&link).is_err(), "{} stays", link.display());
    }
    assert!(dir.join("kept").is_file() && file.is_file());
}

#[skuld::test]
fn a_link_that_could_not_be_removed_reports_the_first_failure_and_then_the_second() {
    let as_file = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
    let as_dir = std::io::Error::other("not a directory");
    let both = super::link_removal_failure(as_file, as_dir);
    assert_eq!(both.kind(), std::io::ErrorKind::PermissionDenied);
    let text = both.to_string();
    assert!(text.starts_with("denied"), "{text}");
    assert!(text.contains("not a directory"), "{text}");

    // The same failure twice is said once.
    let twice = super::link_removal_failure(std::io::Error::other("busy"), std::io::Error::other("busy"));
    assert_eq!(twice.to_string(), "busy");
}

// Free space ==========================================================================================================

#[skuld::test]
fn the_real_host_reports_free_space_for_a_directory_and_for_one_not_made_yet(#[fixture(unicode_home)] home: &Path) {
    let free = current().free_space(home).expect("the directory exists");
    assert!(free > 0, "the temp volume has no free space");
    current()
        .free_space(&home.join("not").join("made").join("yet"))
        .expect("a directory below an existing one is asked of that one");
}

#[skuld::test]
fn the_real_host_cannot_make_room_below_a_file(#[fixture(unicode_home)] home: &Path) {
    std::fs::write(home.join("file"), b"x").unwrap();

    let error = current().free_space(&home.join("file").join("dir")).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
    assert!(
        error.to_string().contains(&home.join("file").display().to_string()),
        "{error}"
    );
}

#[skuld::test]
fn a_host_that_cannot_tell_free_space_says_so(#[fixture(unicode_home)] home: &Path) {
    let error = OtherHost.free_space(home).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[skuld::test]
fn read_from_returns_the_bytes_of_a_file_from_an_offset_on(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("log");
    std::fs::write(&path, b"first\nsecond\n").unwrap();

    assert_eq!(super::read_from(&path, 6).unwrap(), b"second\n");
    assert_eq!(super::read_from(&path, 0).unwrap(), b"first\nsecond\n");
}

#[skuld::test]
fn read_from_an_offset_at_or_past_the_end_reads_nothing(#[fixture(unicode_home)] home: &Path) {
    let path = home.join("log");
    std::fs::write(&path, b"abc").unwrap();

    assert_eq!(super::read_from(&path, 3).unwrap(), b"");
    assert_eq!(
        super::read_from(&path, 4).unwrap(),
        b"",
        "a file that was cut short has nothing past its end"
    );
}

#[skuld::test]
fn read_from_a_file_that_is_not_there_is_the_absent_error(#[fixture(unicode_home)] home: &Path) {
    let error = super::read_from(&home.join("not-there.log"), 0).unwrap_err();

    assert!(super::is_absent(&error), "{error}");
}

#[skuld::test]
fn a_product_version_is_read_to_its_major_and_minor_numbers() {
    assert_eq!(major_minor("27.2.1"), Some((27, 2)));
    assert_eq!(major_minor("15.6"), Some((15, 6)));
    assert_eq!(major_minor("27"), Some((27, 0)));
    assert_eq!(major_minor(""), None);
    assert_eq!(major_minor("27.x"), None);
}
