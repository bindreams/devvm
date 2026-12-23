//! The macOS guest's commands run on a macOS host, which has the same `sysctl`, `df` and `osascript`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use crate::backend::MediaKind;
use crate::guest::GuestOs;
use crate::guest::macos::MacosGuest;
use crate::guest::macos::builder::{EDIT, edited_disk_is_mounted_command, first_login_command};
use crate::media::write_cidata_image;
use crate::test_groups::{Group, disk_image};
use crate::test_harness::DISK_IMAGE;
use crate::test_support::disk_image::{AttachedDisk, attach_raw};
use crate::test_support::file_mode::mode;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::RecordingHost;
use crate::{Command, RunAs};

/// The command's stdout, run here as the user; panics unless it exits 0.
fn stdout_of(command: &Command) -> String {
    assert_eq!(command.run_as, RunAs::User, "an elevated command cannot run here");
    let output = std::process::Command::new(&command.argv[0])
        .args(&command.argv[1..])
        .output()
        .unwrap_or_else(|e| panic!("cannot run {:?}: {e}", command.argv));
    assert!(output.status.success(), "{:?}: {output:?}", command.argv);
    String::from_utf8(output.stdout).unwrap()
}

#[skuld::test]
fn the_boot_id_is_a_uuid_that_stays_the_same_within_a_boot() {
    let first = stdout_of(&MacosGuest.boot_id_command());
    let id = first.trim();
    assert_eq!(id.len(), 36, "{first:?}");
    assert_eq!(id.matches('-').count(), 4, "{first:?}");
    assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()), "{first:?}");
    assert_eq!(stdout_of(&MacosGuest.boot_id_command()), first);
}

/// `argv` to run here as the user, with `stub_dir` (if any) first on `PATH`.
fn host_command(argv: &[String], stub_dir: Option<&Path>) -> std::process::Command {
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(dir) = stub_dir {
        let path = std::env::var("PATH").unwrap();
        command.env("PATH", format!("{}:{path}", dir.display()));
    }
    command
}

/// The flush run here as the user, with `stub_dir` (if any) first on `PATH`.
fn flush(stub_dir: Option<&Path>) -> Output {
    host_command(&MacosGuest.flush_command().argv, stub_dir)
        .output()
        .unwrap()
}

/// An executable `name` in `dir` that runs `script`.
fn stub(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `df` in `dir` that prints `output` and exits with `status`.
fn stub_df(dir: &Path, output: &str, status: i32) {
    std::fs::write(dir.join("df.out"), output).unwrap();
    stub(dir, "df", &format!("cat \"$0.out\"\nexit {status}"));
}

/// `df`'s JSON listing of local file systems mounted on `mount_points`.
fn df_json(mount_points: &[&str]) -> String {
    let filesystems: Vec<_> = mount_points
        .iter()
        .map(|point| serde_json::json!({ "name": "/dev/disk9s9", "mounted-on": point }))
        .collect();
    serde_json::json!({ "storage-system-information": { "filesystem": filesystems } }).to_string()
}

/// Every volume this Mac has mounted, the test disk images among them.
#[skuld::test(serial = DISK_IMAGE)]
fn the_flush_syncs_every_local_volume_and_exits_zero() {
    let output = flush(None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// A volume `df` listed and that was unmounted before its sync holds nothing left to write back.
#[skuld::test]
fn a_volume_unmounted_after_df_listed_it_is_skipped(#[fixture(unicode_home)] dir: &Path) {
    stub_df(dir, &df_json(&[dir.join("unmounted").to_str().unwrap(), "/"]), 0);

    let output = flush(Some(dir));

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// A FAT volume mounted read-only at `point`.
fn mount_read_only(dir: &Path, point: &Path) -> AttachedDisk {
    let image = dir.join("fat.img");
    write_cidata_image(&RecordingHost::new(), &[], MediaKind::Disk, true, 0, &image).unwrap();
    let disk = attach_raw(&image).unwrap();
    std::fs::create_dir(point).unwrap();
    disk.mount(point, true).unwrap();
    disk
}

/// A read-only volume has nothing to write back.
#[skuld::test(serial = DISK_IMAGE)]
fn a_read_only_volume_is_skipped(#[fixture(disk_image)] _group: &Group, #[fixture(unicode_home)] dir: &Path) {
    let point = dir.join("seed");
    let _disk = mount_read_only(dir, &point);
    stub_df(dir, &df_json(&[point.to_str().unwrap(), "/"]), 0);

    let output = flush(Some(dir));

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// Only a volume known to be gone is skipped: one whose mount point the flush cannot reach may still be mounted.
#[skuld::test]
fn a_volume_the_flush_cannot_reach_fails_it_naming_the_volume(#[fixture(unicode_home)] dir: &Path) {
    let locked = dir.join("locked");
    let point = locked.join("volume");
    std::fs::create_dir_all(&point).unwrap();
    stub_df(dir, &df_json(&[point.to_str().unwrap(), "/"]), 0);
    let permissions = |mode| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
    permissions(0o000);

    let output = flush(Some(dir));

    permissions(0o755);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("cannot flush {}: Permission denied\n", point.display())
    );
}

#[skuld::test]
fn a_flush_whose_df_fails_fails(#[fixture(unicode_home)] dir: &Path) {
    stub_df(dir, &df_json(&["/"]), 1);

    let output = flush(Some(dir));

    assert!(!output.status.success(), "{output:?}");
}

/// [`edited_disk_is_mounted_command`] run here, after an edit in `dir` that named `volume`.
fn edited_disk_is_mounted(dir: &Path, volume: &str) -> Output {
    std::fs::write(dir.join("edited"), format!("{volume}\n")).unwrap();
    let argv = edited_disk_is_mounted_command(dir.to_str().unwrap()).argv;
    host_command(&argv, None).output().unwrap()
}

/// The flush skips a volume that is gone or read-only, so it did not flush an edited disk that is either.
#[skuld::test]
fn an_edited_disk_passes_only_while_mount_lists_its_volume_there_writable(#[fixture(unicode_home)] dir: &Path) {
    let mounts = std::process::Command::new("mount").output().unwrap();
    let mounts = String::from_utf8(mounts.stdout).unwrap();
    let volume_on = |point: &str| {
        let on = format!(" on {point} (");
        let line = mounts.lines().find(|line| line.contains(&on)).unwrap();
        line.split_once(" (").unwrap().0.to_owned()
    };
    // `/` is the sealed system volume, mounted read-only.
    let writable = volume_on("/System/Volumes/Data");
    let read_only = volume_on("/");
    let elsewhere = writable.replace(" on /", " on /Volumes/Data");

    let output = edited_disk_is_mounted(dir, &writable);
    assert!(output.status.success(), "{writable}: {output:?}");

    for (volume, says) in [(read_only, "mounted read-only"), (elsewhere, "not mounted any more")] {
        let output = edited_disk_is_mounted(dir, &volume);
        assert_eq!(output.status.code(), Some(1), "{volume}: {output:?}");
        assert_eq!(String::from_utf8(output.stderr).unwrap(), format!("{says}: {volume}\n"));
    }
}

/// The wait goes on while any one of its conditions does not hold: another user at the console, no Finder of the account
/// (another account's runs), no Trash, which Finder makes after it has started. `stat` and `pgrep` answer from
/// files. The first `sleep` of the wait makes every condition hold, and a second one, after a wait that missed that,
/// kills the waiting shell.
#[skuld::test]
fn the_wait_for_the_first_login_lasts_until_the_account_has_the_console_a_finder_and_its_trash(
    #[fixture(unicode_home)] home: &Path,
) {
    for (case, console, finder, trash) in [
        ("another user at the console", "root", "user", true),
        ("another account's Finder", "user", "other", true),
        ("no Trash", "user", "user", false),
    ] {
        let home = home.join(case);
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("console"), console).unwrap();
        std::fs::write(home.join("finder"), finder).unwrap();
        if trash {
            std::fs::create_dir(home.join(".Trash")).unwrap();
        }
        stub(&home, "stat", r#"cat "$HOME/console""#);
        stub(&home, "pgrep", r#"[ "$*" = "-x -u $(cat "$HOME/finder") Finder" ]"#);
        stub(
            &home,
            "sleep",
            r#"mkdir "$HOME/slept" || kill "$PPID"
mkdir -p "$HOME/.Trash"
printf user > "$HOME/console"
printf user > "$HOME/finder""#,
        );

        let output = host_command(&first_login_command("user").argv, Some(&home))
            .env("HOME", &home)
            .output()
            .unwrap();

        assert!(output.status.success(), "{case}: {output:?}");
        assert!(home.join("slept").is_dir(), "{case}: the wait ended at once");
    }
}

// The edit of an installed disk =======================================================================================

/// The statements that a `tccd` makes its privacy database with, shortened to the tables and columns the edit needs.
const STATEMENTS: &str = "CREATE TABLE IF NOT EXISTS admin (key TEXT PRIMARY KEY NOT NULL, value INTEGER NOT NULL);\
    INSERT OR IGNORE INTO admin VALUES ('version', 32);\
    CREATE TABLE IF NOT EXISTS active_policy (client TEXT NOT NULL, policy_id INTEGER NOT NULL);\
    CREATE TABLE IF NOT EXISTS access (service TEXT NOT NULL, client TEXT NOT NULL, client_type INTEGER NOT NULL, \
    auth_value INTEGER NOT NULL, auth_reason INTEGER NOT NULL, auth_version INTEGER NOT NULL, csreq BLOB, \
    indirect_object_identifier_type INTEGER, flags INTEGER);";

/// Statements that a `tccd` upgrades an older database with.
const OLDER_STATEMENTS: &str = "CREATE TABLE IF NOT EXISTS admin (key TEXT PRIMARY KEY NOT NULL, value INTEGER NOT \
    NULL);INSERT OR IGNORE INTO admin VALUES ('version', 7);";

/// An installed system's Data volume as the directory `volume` below `dir`, with the user template of a release, its
/// System volume as the directory `system`, with a `tccd`, and the commands the edit runs on them. `diskutil`, `mount`,
/// `dscl` and `chown` are stubs, and so is the read of this Mac's account database: they need a disk or root. `dscl` and the `chmod` that names the account it makes write their
/// arguments to `calls`, in order; this Mac has no such account, so that entry is written for the user who runs the
/// test. The rest is this Mac's own.
struct InstalledDisk {
    dir: PathBuf,
    volume: PathBuf,
}

impl InstalledDisk {
    fn new(dir: &Path) -> InstalledDisk {
        let volume = dir.join("volume");
        std::fs::create_dir(&volume).unwrap();
        let node = volume.join("private/var/db/dslocal/nodes/Default");
        for made in ["users", "groups"] {
            std::fs::create_dir_all(node.join(made)).unwrap();
        }
        for group in ["admin", "com.apple.access_ssh"] {
            let made = std::process::Command::new("plutil")
                .args(["-create", "xml1"])
                .arg(node.join("groups").join(format!("{group}.plist")))
                .status()
                .unwrap();
            assert!(made.success(), "{group}: {made}");
        }
        let disk = InstalledDisk {
            dir: dir.to_owned(),
            volume,
        };
        for (file, text) in [
            ("Non_localized/Desktop/.localized", ""),
            ("Non_localized/Documents/.localized", ""),
            ("Non_localized/Downloads/.localized", ""),
            ("Non_localized/Library/Compositions/.localized", ""),
            ("Non_localized/Library/Favorites/.localized", ""),
            ("Non_localized/Library/FontCollections/Web.collection", ""),
            ("Non_localized/Library/Input Methods/.localized", ""),
            ("Non_localized/Library/Preferences/settings.plist", "settings"),
            ("Non_localized/Movies/.localized", ""),
            ("Non_localized/Music/.localized", ""),
            ("Non_localized/Pictures/.localized", ""),
            ("Non_localized/Public/.localized", ""),
            ("Non_localized/Public/Drop Box/.localized", ""),
            ("English.lproj/.CFUserTextEncoding", "0:0"),
            ("English.lproj/Library/words", "English"),
            ("French.lproj/Library/words", "French"),
        ] {
            let path = disk.template(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::fs::create_dir_all(disk.privacy_database().parent().unwrap()).unwrap();
        // A universal binary holds its strings once per architecture.
        disk.tccd_holds(&[OLDER_STATEMENTS, STATEMENTS, OLDER_STATEMENTS, STATEMENTS]);
        disk.volumes(&["disk9s1 (System)", "disk9s2 (Preboot)", "disk9s5 (Data)"]);
        disk.mounted("apfs, local, nodev, nosuid, journaled, nobrowse");
        std::fs::write(dir.join("password"), "the-build-password\n").unwrap();
        std::fs::write(
            dir.join("shadow"),
            "<plist version=\"1.0\">\n<array>\n\t<data>\n\tAAAA\n\t</data>\n</array>\n</plist>\n",
        )
        .unwrap();
        stub(
            dir,
            "diskutil",
            r#"case $* in
"list external") echo "   5:                APFS Volume Data                    20.0 GB    disk9s5" ;;
"apfs list disk9") cat "$(dirname "$0")/volumes" ;;
"info disk9s1") echo "   Mount Point:              $(dirname "$0")/system" ;;
"info disk9s5") echo "   Mount Point:              $(dirname "$0")/volume" ;;
esac"#,
        );
        stub(dir, "mount", r#"[ $# -gt 0 ] || cat "$(dirname "$0")/mounts""#);
        stub(
            dir,
            "dscl",
            r#"printf 'dscl %s\n' "$*" >> "$(dirname "$0")/calls"
[ "$2" != -list ] || printf '%s\n' '_www    70' 'user    501' 'other    503' 'nobody    -2' 'root    0'"#,
        );
        stub(
            dir,
            "chmod",
            r#"case "$1 $2" in
"+a devvm-edit-"*)
    printf 'chmod %s\n' "$*" >> "$(dirname "$0")/calls"
    exec /bin/chmod +a "$(id -un) ${2#* }" "$3"
    ;;
esac
exec /bin/chmod "$@""#,
        );
        stub(dir, "chown", r#"printf '%s\n' "$*" >> "$(dirname "$0")/chowned""#);
        stub(
            dir,
            "plutil",
            r#"[ "$1" != -extract ] || exec cp "$(dirname "$0")/shadow" "$5"
exec /usr/bin/plutil "$@""#,
        );
        disk
    }

    fn template(&self, file: &str) -> PathBuf {
        self.volume.join("Library/User Template").join(file)
    }

    fn privacy_database(&self) -> PathBuf {
        self.volume.join("Library/Application Support/com.apple.TCC/TCC.db")
    }

    /// The installed system's `tccd` holds `strings`, among bytes that are not text.
    fn tccd_holds(&self, strings: &[&str]) {
        let mut binary = b"\xcf\xfa\xed\xfe\0".to_vec();
        for string in strings {
            binary.extend_from_slice(string.as_bytes());
            binary.extend_from_slice(b"\0\xff\n");
        }
        let support = self
            .dir
            .join("system/System/Library/PrivateFrameworks/TCC.framework/Support");
        std::fs::create_dir_all(&support).unwrap();
        std::fs::write(support.join("tccd"), binary).unwrap();
    }

    /// `diskutil` lists the disk's container with `volumes`.
    fn volumes(&self, volumes: &[&str]) {
        let listed: String = volumes
            .iter()
            .map(|volume| format!("    |   APFS Volume Disk (Role):   {volume}\n"))
            .collect();
        std::fs::write(self.dir.join("volumes"), listed).unwrap();
    }

    /// `mount` lists the volume with `options`.
    fn mounted(&self, options: &str) {
        self.mounts(&format!("/dev/disk9s5 on {} ({options})\n", self.volume.display()));
    }

    fn mounts(&self, listing: &str) {
        std::fs::write(self.dir.join("mounts"), listing).unwrap();
    }

    /// The edit for the account `user`, with its files in the same directory.
    fn edit(&self) -> Output {
        let argv = ["/bin/sh", "-c", EDIT, "edit", self.dir.to_str().unwrap(), "user"].map(str::to_owned);
        host_command(&argv, Some(&self.dir)).output().unwrap()
    }
}

impl Drop for InstalledDisk {
    /// An entry that denies its own deletion cannot be removed with the test's directory.
    fn drop(&mut self) {
        let cleared = std::process::Command::new("/bin/chmod")
            .args(["-R", "-N"])
            .arg(&self.volume)
            .status();
        if !std::thread::panicking() {
            assert!(cleared.unwrap().success());
        }
    }
}

/// What the entry for the account on its Drop Box allows, as `ls` prints it.
const DROP_BOX_RIGHTS: &str = "list,add_file,search,delete,add_subdirectory,delete_child,readattr,writeattr,\
    readextattr,writeextattr,readsecurity,writesecurity,chown,file_inherit,directory_inherit";

/// The access control list of `path` as `ls` prints it, one entry a line, and whether it is hidden from the Finder.
fn protection(path: &Path) -> (String, bool) {
    let run = |program: &str, args: &[&str]| {
        let output = std::process::Command::new(program)
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{program} {}: {output:?}", path.display());
        String::from_utf8(output.stdout).unwrap()
    };
    let listed = run("/bin/ls", &["-lde"]);
    let acl = listed
        .lines()
        .skip(1)
        .map(|line| format!("{}\n", line.trim()))
        .collect();
    let flags = run("/usr/bin/stat", &["-f", "%Sf"]);
    (acl, flags.trim().split(',').any(|flag| flag == "hidden"))
}

/// The template's folders and files, of the shared part and of English, with the owner, the modes, the access control
/// lists and the flag of macOS 27's provisioning.
#[skuld::test]
fn the_edit_fills_the_home_from_the_installed_systems_own_template(#[fixture(unicode_home)] dir: &Path) {
    let disk = InstalledDisk::new(dir);

    let output = disk.edit();

    assert!(output.status.success(), "{output:?}");
    let home = disk.volume.join("Users/user");
    let kept = "0: group:everyone deny delete\n";
    let me = std::process::Command::new("id").arg("-un").output().unwrap();
    let shared = format!(
        "{kept}1: user:{} allow {DROP_BOX_RIGHTS}\n",
        String::from_utf8(me.stdout).unwrap().trim()
    );
    for (path, expected, acl, hidden) in [
        ("", 0o750, kept, false),
        (".CFUserTextEncoding", 0o400, "", false),
        ("Desktop", 0o700, kept, false),
        ("Desktop/.localized", 0o644, "", false),
        ("Documents", 0o700, kept, false),
        ("Downloads", 0o700, kept, false),
        ("Library", 0o700, kept, true),
        ("Library/Compositions", 0o700, kept, false),
        ("Library/Favorites", 0o700, kept, false),
        ("Library/FontCollections", 0o700, kept, false),
        ("Library/Input Methods", 0o700, kept, false),
        ("Library/Preferences", 0o700, kept, false),
        ("Library/Preferences/settings.plist", 0o600, "", false),
        ("Library/words", 0o600, "", false),
        ("Movies", 0o700, "", false),
        ("Music", 0o700, kept, false),
        ("Pictures", 0o700, kept, false),
        ("Public", 0o755, kept, false),
        ("Public/Drop Box", 0o733, shared.as_str(), false),
    ] {
        let path = home.join(path);
        assert_eq!(mode(&path), Some(expected), "{}", path.display());
        assert_eq!(protection(&path), (acl.to_owned(), hidden), "{}", path.display());
    }
    let private = disk.volume.join("private/var/db");
    assert_eq!(
        std::fs::read_to_string(dir.join("chowned")).unwrap(),
        format!(
            "root:wheel {}\n-R 501:20 {}\nroot:wheel {}\nroot:wheel {}\n",
            private.join("dslocal/nodes/Default/users/user.plist").display(),
            home.display(),
            disk.privacy_database().display(),
            private.join("com.apple.xpc.launchd/disabled.plist").display(),
        )
    );
    assert_eq!(std::fs::read_to_string(home.join("Library/words")).unwrap(), "English");
}

/// The rows of `query` on `database`, one a line.
fn rows(database: &Path, query: &str) -> String {
    let output = std::process::Command::new("sqlite3")
        .args(["-readonly", "-bail"])
        .arg(database)
        .arg(query)
        .output()
        .unwrap();
    assert!(output.status.success(), "{query}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// sshd's Full Disk Access as macOS 27 has it, in a database of the installed release's own layout.
#[skuld::test]
fn the_edit_gives_sshd_full_disk_access_in_the_installed_releases_own_privacy_database(
    #[fixture(unicode_home)] dir: &Path,
) {
    let disk = InstalledDisk::new(dir);

    let output = disk.edit();

    assert!(output.status.success(), "{output:?}");
    let database = disk.privacy_database();
    assert_eq!(
        rows(
            &database,
            "SELECT service, client, client_type, auth_value, auth_reason, auth_version, hex(csreq), \
             indirect_object_identifier_type, flags FROM access"
        ),
        "kTCCServiceSystemPolicyAllFiles|/usr/libexec/sshd-keygen-wrapper|1|2|4|1|\
         FADE0C000000003C0000000100000006000000020000001D636F6D2E6170706C652E737368642D6B657967656E2D777261707065720000\
         0000000003|0|0\n"
    );
    assert_eq!(rows(&database, "SELECT * FROM admin"), "version|32\n");
    assert_eq!(mode(&database), Some(0o644));
    let owned = format!("root:wheel {}", database.display());
    let chowned = std::fs::read_to_string(dir.join("chowned")).unwrap();
    assert!(chowned.lines().any(|line| line == owned), "{chowned}");
    // No journal of an unfinished write beside it.
    let files: Vec<_> = std::fs::read_dir(database.parent().unwrap())
        .unwrap()
        .map(|file| file.unwrap().file_name())
        .collect();
    assert_eq!(files, ["TCC.db"]);
}

/// Any restore image can be installed. A release whose privacy database cannot be made fails the build: its guests would
/// refuse SSH the protected folders.
#[skuld::test]
fn an_edit_of_a_system_without_one_way_to_make_its_privacy_database_fails_and_makes_none(
    #[fixture(unicode_home)] dir: &Path,
) {
    let other = STATEMENTS.replace("32", "33");
    let not_one_set = "does not hold exactly one set of statements that make its privacy database";
    for (case, volumes, statements, says) in [
        (
            "no System volume",
            &["disk9s2 (Preboot)", "disk9s5 (Data)"][..],
            &[STATEMENTS][..],
            "container disk9 has no System volume",
        ),
        ("no statements", &["disk9s1 (System)"], &[OLDER_STATEMENTS], not_one_set),
        (
            "two different sets",
            &["disk9s1 (System)"],
            &[STATEMENTS, other.as_str()],
            not_one_set,
        ),
    ] {
        let dir = dir.join(case);
        std::fs::create_dir(&dir).unwrap();
        let disk = InstalledDisk::new(&dir);
        disk.volumes(volumes);
        disk.tccd_holds(statements);

        let output = disk.edit();

        assert_eq!(output.status.code(), Some(1), "{case}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(says), "{case}: {stderr}");
        assert!(!disk.privacy_database().exists(), "{case}: a database was made");
    }
}

/// An access control entry holds a UUID, and `chmod` takes only the name of an account of the guest it runs in, one with
/// a user ID and a group: the account the entry names there has the installed account's UUID until the entry is written.
#[skuld::test]
fn the_edit_writes_the_drop_boxs_user_entry_for_the_installed_accounts_uuid(#[fixture(unicode_home)] dir: &Path) {
    let disk = InstalledDisk::new(dir);

    let output = disk.edit();

    assert!(output.status.success(), "{output:?}");
    let uuid = std::process::Command::new("plutil")
        .args(["-extract", "generateduid.0", "raw"])
        .arg(
            disk.volume
                .join("private/var/db/dslocal/nodes/Default/users/user.plist"),
        )
        .output()
        .unwrap();
    let uuid = String::from_utf8(uuid.stdout).unwrap();
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    let position = |what: &dyn Fn(&str) -> bool| {
        let found = calls.iter().position(|call| what(call));
        found.unwrap_or_else(|| panic!("{uuid}: {calls:#?}"))
    };
    let given = position(&|call| call.ends_with(&format!(" GeneratedUID {}", uuid.trim())));
    let account = calls[given].split(' ').nth(3).unwrap();
    let name = account.strip_prefix("/Users/").unwrap();
    let drop_box = disk.volume.join("Users/user/Public/Drop Box");
    let entry = format!("chmod +a {name} allow {DROP_BOX_RIGHTS} {}", drop_box.display());
    let written = position(&|call| call == entry);
    let id = position(&|call| call == format!("dscl . -create {account} UniqueID 504"));
    let group = position(&|call| call == format!("dscl . -create {account} PrimaryGroupID 20"));
    let removed = position(&|call| call == format!("dscl . -delete {account}"));
    assert!(given.max(id).max(group) < written && written < removed, "{calls:#?}");
}

/// A failed edit is discarded with its build directory, the guest's disk included.
#[skuld::test]
fn an_edit_that_succeeds_leaves_neither_the_password_nor_its_hash_in_the_editor_guest(
    #[fixture(unicode_home)] dir: &Path,
) {
    let disk = InstalledDisk::new(dir);

    let output = disk.edit();

    assert!(output.status.success(), "{output:?}");
    for secret in ["password", "shadow.plist"] {
        assert!(!dir.join(secret).exists(), "{secret} is left");
    }
}

#[skuld::test]
fn an_edit_of_a_system_without_its_user_template_fails_naming_the_template(#[fixture(unicode_home)] dir: &Path) {
    for template in ["Non_localized", "English.lproj"] {
        let dir = dir.join(template);
        std::fs::create_dir(&dir).unwrap();
        let disk = InstalledDisk::new(&dir);
        let missing = disk.template(template);
        std::fs::remove_dir_all(&missing).unwrap();

        let output = disk.edit();

        assert_eq!(output.status.code(), Some(1), "{template}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("the installed system has no user template at {}\n", missing.display())
        );
    }
}

/// Any restore image can be installed, and what its template holds differs by release.
#[skuld::test]
fn an_edit_of_a_system_whose_template_lacks_a_path_leaves_it_out_and_protects_the_rest(
    #[fixture(unicode_home)] dir: &Path,
) {
    for (n, lacks) in [
        &["Library/Compositions", "Public/Drop Box"][..],
        &["Public"],
        &["Library"],
        &[".CFUserTextEncoding"],
    ]
    .into_iter()
    .enumerate()
    {
        let dir = dir.join(n.to_string());
        std::fs::create_dir(&dir).unwrap();
        let disk = InstalledDisk::new(&dir);
        for path in lacks {
            for template in ["Non_localized", "English.lproj"] {
                let path = disk.template(template).join(path);
                if path.is_dir() {
                    std::fs::remove_dir_all(path).unwrap();
                } else if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }

        let output = disk.edit();

        assert!(output.status.success(), "{lacks:?}: {output:?}");
        let home = disk.volume.join("Users/user");
        for path in lacks {
            assert!(!home.join(path).exists(), "{path}");
        }
        for path in ["", "Desktop", "Pictures"] {
            let (acl, _) = protection(&home.join(path));
            assert_eq!(acl, "0: group:everyone deny delete\n", "{lacks:?}: {path}");
        }
    }
}

/// The account's files must keep their owner: a volume `mount` does not list is not known to keep it.
#[skuld::test]
fn an_edit_of_a_volume_not_known_to_keep_ownership_fails_before_it_writes_the_account(
    #[fixture(unicode_home)] dir: &Path,
) {
    let disk = InstalledDisk::new(dir);
    let unlisted = "/dev/disk3s1 on / (apfs, sealed, local, read-only, journaled)\n";
    let ignoring = format!("/dev/disk9s5 on {} (apfs, local, noowners)\n", disk.volume.display());
    for (listing, says) in [
        (unlisted, "mount does not list the installed disk's Data volume"),
        (ignoring.as_str(), "still ignores ownership"),
    ] {
        disk.mounts(listing);

        let output = disk.edit();

        assert_eq!(output.status.code(), Some(1), "{listing}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(says), "{listing}: {stderr}");
        let account = disk
            .volume
            .join("private/var/db/dslocal/nodes/Default/users/user.plist");
        assert!(!account.exists(), "{listing}: the account was written");
    }
}
