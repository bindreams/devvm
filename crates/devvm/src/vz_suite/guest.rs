//! macOS guests through the engine: the `macos-27` base built from the restore image `DEVVM_MACOS_IPSW` names, once per
//! test process, and instances of it reached over devvm's own SSH path, the helper's relay named in the machine record.
//! The `macos-26` and `macos-15` bases are built from the images `DEVVM_MACOS_26_IPSW` and `DEVVM_MACOS_15_IPSW` name.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Alone, Inputs, Recording, Slot, alone, inputs, vm_pids, vz_slot};
use secrecy::SecretString;

use crate::access::{Keepalive, PasswordTarget, SshSession, VmExit};
use crate::backend::qemu::QemuParts;
use crate::backend::vz::control::TWO_VM_LIMIT;
use crate::backend::{Backends, Endpoint};
use crate::config::{Config, ConfigFile};
use crate::contain::VmProcess;
use crate::engine::{DEFAULT_BOOT_BOUND, Engine, EngineParts, NoHooks, host_parts};
use crate::progress::NullProgress;
use crate::recipe::{Recipe, Source};
use crate::store::fetch::{Artifact, Fetcher, HttpTransport};
use crate::store::layers::SystemClock;
use crate::test_groups::{Group, MACOS_15_IPSW_VAR, MACOS_26_IPSW_VAR, MACOS_IPSW_VAR, vz_group};
use crate::test_support::fixtures::{TO_THE_END, stderr_progress, unicode_home};
use crate::test_support::qemu::{socket_dir, write_config};
use crate::vm_suite::fixture::{Roots, Up, run_ok, run_ok_as};
use crate::{BuildOptions, Command, ErrorKind, Guest, Image, ListFilter, RunAs, StartOptions, host};

/// The engine the macOS guest tests share, over roots of its own; its layer store holds the `macos-27` base once
/// built.
struct MacosEngine {
    engine: Arc<Engine>,
    roots: Roots,
}

/// The restore image the base is installed from.
struct Ipsw(PathBuf);

#[skuld::fixture(scope = process)]
fn ipsw(#[fixture(vz_group)] _group: &Group) -> Result<Ipsw, String> {
    std::env::var_os(MACOS_IPSW_VAR)
        .map(|path| Ipsw(PathBuf::from(path)))
        .ok_or_else(|| format!("the group needs {MACOS_IPSW_VAR} to name the macOS 27.2.1 restore image"))
}

#[skuld::fixture(scope = process)]
fn macos_engine(
    #[fixture(inputs)] inputs: &Inputs,
    #[fixture(ipsw)] ipsw: &Ipsw,
    #[fixture(alone)] _alone: &Alone,
) -> Result<MacosEngine, String> {
    let roots = Roots::new(Some(&socket_dir()))?;
    let dirs = &roots.dirs;
    write_config(
        dirs,
        &Config {
            qemu_path: None,
            vz_helper_path: Some(inputs.helper.clone()),
        },
    );
    let progress = stderr_progress();
    let transport = HttpTransport::new().map_err(|e| format!("an HTTP client: {e}"))?;
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), Arc::new(transport), progress.clone()));
    // The download the recipe pins is the restore image the group names, checked against the pin once: the cache is
    // shared between runs.
    fetcher
        .seed(&artifact_of("macos-27"), &ipsw.0)
        .map_err(|e| e.to_string())?;

    let QemuParts { by_guest, guests } = host_parts(
        dirs,
        Arc::new(ConfigFile::new(dirs)),
        fetcher,
        host::current(),
        progress.clone(),
    );
    let by_guest = by_guest
        .into_iter()
        .map(|(kind, inner)| (kind, Arc::new(Recording { inner }) as _))
        .collect();
    let engine = Engine::with_parts(EngineParts {
        dirs: dirs.clone(),
        host: host::current(),
        backends: Backends::new(by_guest).map_err(|e| e.to_string())?,
        guests: Arc::new(guests),
        clock: Arc::new(SystemClock),
        progress,
        hooks: Arc::new(NoHooks),
        boot_bound: DEFAULT_BOOT_BOUND,
    });
    Ok(MacosEngine { engine, roots })
}

/// The pin of the embedded recipe `name`, as the fetcher keys it.
fn artifact_of(name: &str) -> Artifact {
    let Source::Ipsw(pin) = Recipe::embedded(name).unwrap().flatten().unwrap().root else {
        panic!("{name} starts from a restore image");
    };
    Artifact {
        url: pin.url,
        hash: pin.hash,
    }
}

/// The `macos-26` and `macos-15` restore images in the cache of [`macos_engine`].
struct OlderIpsws;

#[skuld::fixture(scope = process)]
fn older_ipsws(#[fixture(macos_engine)] vm: &MacosEngine) -> Result<OlderIpsws, String> {
    let transport = HttpTransport::new().map_err(|e| format!("an HTTP client: {e}"))?;
    let fetcher = Fetcher::new(vm.roots.dirs.downloads(), Arc::new(transport), stderr_progress());
    for (var, recipe) in [(MACOS_26_IPSW_VAR, "macos-26"), (MACOS_15_IPSW_VAR, "macos-15")] {
        let path =
            std::env::var_os(var).ok_or_else(|| format!("the test needs {var} to name the {recipe} restore image"))?;
        fetcher
            .seed(&artifact_of(recipe), Path::new(&path))
            .map_err(|e| e.to_string())?;
    }
    Ok(OlderIpsws)
}

impl MacosEngine {
    /// The `macos-27` base, built the first time in a test process and found in the store afterwards.
    fn base(&self) -> Image {
        self.image("macos-27")
    }

    /// The image of the embedded recipe `name`, built the first time in a test process.
    fn image(&self, name: &str) -> Image {
        let recipe = Recipe::parse(
            &format!("from: {name}\nsteps: []\n"),
            &self.roots.dirs.state.join("macos.devvm.yaml"),
        )
        .unwrap();
        self.engine
            .build(&recipe, &BuildOptions::default())
            .unwrap_or_else(|e| panic!("cannot build the {name} base: {e}"))
    }
}

/// The account's home and what macOS's user template puts in it, with what [`PROTECTION`] prints for each, as macOS 27's
/// provisioning sets it: the folders, and a file in the home and one deep in it. A login makes only some of the folders.
const HOME: [(&str, &str); 17] = [
    ("", "drwxr-x--- user:staff\n 0: group:everyone deny delete\n"),
    (".CFUserTextEncoding", "-r-------- user:staff\n"),
    ("Desktop", "drwx------ user:staff\n 0: group:everyone deny delete\n"),
    ("Documents", "drwx------ user:staff\n 0: group:everyone deny delete\n"),
    ("Downloads", "drwx------ user:staff\n 0: group:everyone deny delete\n"),
    (
        "Library",
        "drwx------ user:staff\nhidden\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/Compositions",
        "drwx------ user:staff\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/Favorites",
        "drwx------ user:staff\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/FontCollections",
        "drwx------ user:staff\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/Input Methods",
        "drwx------ user:staff\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/Preferences",
        "drwx------ user:staff\n 0: group:everyone deny delete\n",
    ),
    (
        "Library/Preferences/.GlobalPreferences.plist",
        "-rw------- user:staff\n",
    ),
    ("Movies", "drwx------ user:staff\n"),
    ("Music", "drwx------ user:staff\n 0: group:everyone deny delete\n"),
    ("Pictures", "drwx------ user:staff\n 0: group:everyone deny delete\n"),
    ("Public", "drwxr-xr-x user:staff\n 0: group:everyone deny delete\n"),
    (
        "Public/Drop Box",
        "drwx-wx-wx user:staff\n 0: group:everyone deny delete\n 1: user:user allow list,add_file,search,delete,\
         add_subdirectory,delete_child,readattr,writeattr,readextattr,writeextattr,readsecurity,writesecurity,chown,\
         file_inherit,directory_inherit\n",
    ),
];

/// Prints the mode and the owner of `$1`, `hidden` if it has that flag, and its access control list.
const PROTECTION: &str = r#"
stat -f '%Sp %Su:%Sg' "$1"
case ,$(stat -f %Sf "$1"), in
*,hidden,*) echo hidden ;;
esac
ls -lde "$1" | tail -n +2
"#;

/// Returns once `user` owns the console and has a Finder, or fails 300 s after it began: the login is an event in the
/// guest, and SSH answers before it. The condition is written out here, not taken from the build that waits for it too.
const AWAIT_CONSOLE_SESSION: &str = r#"
deadline=$(($(date +%s) + 300))
until ls -l /dev/console | grep -q ' user ' && ps -U user -o comm= | grep -q '/Finder$'; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "no console session of user within 300 s: $(ls -l /dev/console)" >&2
        exit 1
    fi
    sleep 1
done
"#;

/// Guest programs get a logged-in session: the account owns the console and has a GUI domain.
fn assert_logged_in_at_the_console(up: &Up) {
    run_ok_as(&**up, RunAs::Elevated, &["sh", "-c", AWAIT_CONSOLE_SESSION]);
    let domain = run_ok_as(&**up, RunAs::Elevated, &["launchctl", "print", "gui/501"]);
    assert!(domain.starts_with("gui/501"), "{domain}");
}

/// The home of `user` is and holds [`HOME`].
fn assert_home_is_whole(up: &Up, what: &str) {
    for (path, expected) in HOME {
        let path = format!("/Users/user/{path}");
        assert_eq!(
            run_ok_as(&**up, RunAs::Elevated, &["sh", "-c", PROTECTION, "sh", &path]),
            expected,
            "{what}: {path}"
        );
    }
}

/// The folders of the home that macOS keeps from programs without Full Disk Access.
const PROTECTED_FOLDERS: [&str; 4] = ["Desktop", "Documents", "Downloads", "Library/Autosave Information"];

/// Makes a file over SSH and one with a copy in each of [`PROTECTED_FOLDERS`].
fn fill_protected_folders(up: &Up, dir: &Path) {
    let copied = dir.join("copied");
    std::fs::write(&copied, "copied\n").unwrap();
    for folder in PROTECTED_FOLDERS {
        up.copy_in(&copied, &format!("~/{folder}/copied")).unwrap();
        let made = format!("/Users/user/{folder}/made");
        run_ok(&**up, &["sh", "-c", r#"echo made > "$1""#, "sh", &made]);
    }
}

/// The user and root list [`PROTECTED_FOLDERS`], `find` walks the home, a copy takes each out whole, and the files that
/// [`fill_protected_folders`] made there can be read, appended to, renamed and deleted. `dir` takes the copies.
fn assert_protected_folders_are_usable(up: &Up, dir: &Path, what: &str) {
    for (n, folder) in PROTECTED_FOLDERS.into_iter().enumerate() {
        eprintln!("{what}: ~/{folder}");
        let path = format!("/Users/user/{folder}");
        for run_as in [RunAs::User, RunAs::Elevated] {
            let listed = run_ok_as(&**up, run_as, &["ls", &path]);
            // Root's `ls` lists hidden files too, and the template puts one in most of the folders.
            let listed: Vec<&str> = listed.lines().filter(|name| *name != ".localized").collect();
            assert_eq!(listed, ["copied", "made"], "{what}: {run_as:?}: ls {path}");
        }
        let out = dir.join(format!("{what} {n}"));
        up.copy_out(&format!("~/{folder}"), &out)
            .unwrap_or_else(|e| panic!("{what}: cannot copy {path} out: {e}"));
        for name in ["copied", "made"] {
            let text = format!("{name}\n");
            assert_eq!(std::fs::read_to_string(out.join(name)).unwrap(), text, "{what}: {path}");
            let file = format!("{path}/{name}");
            assert_eq!(run_ok_as(&**up, RunAs::Elevated, &["cat", &file]), text, "{what}");
            let changed = run_ok(
                &**up,
                &[
                    "sh",
                    "-ec",
                    r#"echo more >> "$1"; mv "$1" "$1.new"; cat "$1.new"; rm "$1.new""#,
                    "sh",
                    &file,
                ],
            );
            assert_eq!(changed, format!("{text}more\n"), "{what}: {file}");
        }
        assert_eq!(run_ok(&**up, &["ls", &path]), "", "{what}: {path}");
        eprintln!("{what}: ~/{folder}: listed, copied out, read, appended to, renamed, deleted");
    }
    run_ok(&**up, &["find", "/Users/user"]);
}

fn options() -> StartOptions {
    StartOptions {
        cpus: Some(2),
        memory: Some(4 << 30),
        ..StartOptions::default()
    }
}

/// Every command reaches the guest over the relay the helper serves, which the machine record names: a new handle,
/// found by name, connects the same way.
#[skuld::test]
fn vm_macos_27_base_builds_and_an_instance_answers_ssh_as_user_and_root(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-ssh", &options()).unwrap();

    assert_eq!(run_ok(&*up, &["whoami"]), "user\n");
    assert_eq!(run_ok_as(&*up, RunAs::Elevated, &["whoami"]), "root\n");
    let found = vm.engine.instance("mac-ssh").unwrap();
    assert_eq!(run_ok(&found, &["whoami"]), "user\n");
    let machine = up.dir().record().unwrap().machine.expect("a running machine").machine;
    assert!(
        machine.ssh.iter().all(|endpoint| endpoint.addr.ip().is_loopback()),
        "{:?}",
        machine.ssh
    );
}

/// An instance's first boot logs the account in at the console, and not for the account's first time: the base was shut
/// down only after that login had made the account's Trash.
#[skuld::test]
fn vm_the_first_boot_of_a_macos_27_instance_logs_in_an_account_that_logged_in_before(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-first-boot", &options()).unwrap();

    assert_logged_in_at_the_console(&up);
    let seconds = |argv: &[&str]| -> u64 {
        let output = run_ok_as(&*up, RunAs::Elevated, argv);
        output
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("{argv:?}: {output:?}: {e}"))
    };
    let trash_made = seconds(&["stat", "-f", "%B", "/Users/user/.Trash"]);
    let booted = seconds(&[
        "sh",
        "-c",
        "sysctl -n kern.boottime | sed 's/^{ sec = \\([0-9]*\\),.*/\\1/'",
    ]);
    assert!(
        trash_made < booted,
        "the first login was the instance's: the Trash was made at {trash_made}, the instance booted at {booted}"
    );
}

/// The build logs in with a password: an instance's sshd offers no password login, whatever the password, and takes
/// the instance's key.
#[skuld::test]
fn vm_a_macos_instance_refuses_password_login_and_takes_its_key(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-password", &options()).unwrap();
    let machine = up.dir().record().unwrap().machine.expect("a running machine").machine;
    let ssh = machine
        .ssh
        .iter()
        .find(|ssh| ssh.endpoint == Endpoint::Normal)
        .expect("an SSH endpoint");

    let error = SshSession::connect_with_password(
        &PasswordTarget {
            addr: ssh.addr,
            user: "user".to_owned(),
            password: SecretString::from("any-password"),
            serial_log: machine.serial_log.clone(),
        },
        Keepalive::STANDARD,
        VmExit::never(),
        None,
        &NullProgress,
    )
    .err()
    .expect("a password logs in");

    let message = error.message();
    assert!(message.contains("refused the password"), "{error}");
    assert!(
        !message.contains("Password") && !message.contains("KeyboardInteractive"),
        "{error}"
    );
    assert_eq!(run_ok(&*up, &["whoami"]), "user\n");
}

/// The seed holds the instance's private host key: Disk Arbitration mounts nothing from it, and its device is root's.
#[skuld::test]
fn vm_the_seed_is_never_mounted_and_only_root_reads_its_disk(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-seed", &options()).unwrap();

    let device = run_ok_as(
        &*up,
        RunAs::Elevated,
        &[
            "sh",
            "-c",
            r#"for d in /dev/rdisk*; do case $d in *s[0-9]*) continue ;; esac; if [ "$(head -c 100 "$d" | tr -d '\000')" = devvm-seed ]; then echo "$d"; fi; done"#,
        ],
    );
    let device = device.trim();
    assert!(device.starts_with("/dev/rdisk"), "no seed disk: {device:?}");
    let disk = device.replace("/dev/r", "");
    let mounts = run_ok(&*up, &["mount"]);
    assert!(
        !mounts.lines().any(|line| line.starts_with(&format!("/dev/{disk}"))),
        "{mounts}"
    );
    let read = up.run(&Command::new(["head", "-c", "1", device])).unwrap();
    assert!(
        read.stderr_lossy().contains("Permission denied") && read.stdout.is_empty(),
        "{read:?}"
    );
    assert_eq!(
        run_ok(&*up, &["dscl", ".", "-read", "/Groups/operator", "GroupMembership"]),
        "GroupMembership: root\n"
    );
}

/// `stop` shuts the guest down from inside and returns once the helper and the VM's process have exited; `start` boots
/// it again: the seed applies again and the account is logged in at the console again.
#[skuld::test]
fn vm_stop_of_a_macos_instance_ends_its_helper_and_vm_and_start_boots_it_again(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-stop", &options()).unwrap();
    let machine = up.dir().record().unwrap().machine.expect("a running machine").machine;
    assert_eq!(vm_pids().len(), 1);

    up.stop(&TO_THE_END).unwrap();

    assert!(
        VmProcess::attach(&machine.process).unwrap().is_none(),
        "the helper still runs"
    );
    assert_eq!(vm_pids(), Vec::<u32>::new(), "the VM's process still runs");
    up.start().unwrap();
    assert_eq!(run_ok(&*up, &["whoami"]), "user\n");
    assert_logged_in_at_the_console(&up);
    assert_home_is_whole(&up, "macos-27");
}

#[skuld::test]
fn vm_a_third_macos_instance_is_refused_with_the_two_vm_message_and_leaves_no_instance(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let _first = Up::new(&image, "mac-one", &options()).unwrap();
    let _second = Up::new(&image, "mac-two", &options()).unwrap();

    let error = Up::new(&image, "mac-three", &options())
        .err()
        .expect("a third macOS instance started");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains(TWO_VM_LIMIT), "{error}");
    let error = vm.engine.instance("mac-three").err().expect("mac-three was kept");
    assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
    let mut names: Vec<String> = vm
        .engine
        .list(ListFilter::All)
        .unwrap()
        .into_iter()
        .map(|info| info.name)
        .collect();
    names.sort();
    assert_eq!(names, ["mac-one", "mac-two"]);
}

/// An instance of `macos-26` or `macos-15` runs that release, answers SSH as the user and as root, and does again once
/// stopped and started, with the home macOS gives a new account and its protected folders open to SSH, files made right
/// before the stop included. Whether the account is logged in at the console is not promised.
#[skuld::test]
fn vm_macos_26_and_15_bases_build_and_answer_ssh_after_a_reboot(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
    #[fixture(older_ipsws)] _ipsws: &OlderIpsws,
    #[fixture(unicode_home)] dir: &Path,
) {
    for (recipe, release) in [("macos-26", "26.6.2\n"), ("macos-15", "15.6.1\n")] {
        let image = vm.image(recipe);
        let up = Up::new(&image, &format!("mac-{recipe}"), &options()).unwrap();

        assert_eq!(run_ok(&*up, &["sw_vers", "-productVersion"]), release, "{recipe}");
        assert_eq!(run_ok(&*up, &["whoami"]), "user\n", "{recipe}");
        assert_eq!(run_ok_as(&*up, RunAs::Elevated, &["whoami"]), "root\n", "{recipe}");
        fill_protected_folders(&up, dir);
        assert_protected_folders_are_usable(&up, dir, &format!("{recipe} first boot"));
        fill_protected_folders(&up, dir);
        up.stop(&TO_THE_END).unwrap();
        up.start().unwrap();
        assert_eq!(run_ok(&*up, &["whoami"]), "user\n", "{recipe}");
        assert_eq!(run_ok_as(&*up, RunAs::Elevated, &["whoami"]), "root\n", "{recipe}");
        assert_home_is_whole(&up, recipe);
        assert_protected_folders_are_usable(&up, dir, &format!("{recipe} after a restart"));
    }
}
