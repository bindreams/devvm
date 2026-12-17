//! macOS guests through the engine: the `macos-27` base built from the restore image `DEVVM_MACOS_IPSW` names, once per
//! test process, and instances of it reached over devvm's own SSH path, the helper's relay named in the machine record.

use std::path::PathBuf;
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
use crate::test_groups::{Group, MACOS_IPSW_VAR, vz_group};
use crate::test_support::fixtures::stderr_progress;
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
    // The download the recipe pins is the restore image the group names, cloned into place once: the cache is shared
    // between runs, and an entry there is a verified artifact.
    let entry = fetcher.entry_path(&macos_27_artifact());
    if !entry.exists() {
        std::fs::create_dir_all(entry.parent().unwrap()).map_err(|e| format!("{}: {e}", entry.display()))?;
        host::current()
            .clone_file(&ipsw.0, &entry)
            .map_err(|e| format!("cannot clone {} to {}: {e}", ipsw.0.display(), entry.display()))?;
    }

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

/// The pin of the embedded `macos-27` recipe, as the fetcher keys it.
fn macos_27_artifact() -> Artifact {
    let Source::Ipsw(pin) = Recipe::embedded("macos-27").unwrap().flatten().unwrap().root else {
        panic!("macos-27 starts from a restore image");
    };
    Artifact {
        url: pin.url,
        hash: pin.hash,
    }
}

impl MacosEngine {
    /// The `macos-27` base, built the first time in a test process and found in the store afterwards.
    fn base(&self) -> Image {
        let recipe = Recipe::parse(
            "from: macos-27\nsteps: []\n",
            &self.roots.dirs.state.join("macos.devvm.yaml"),
        )
        .unwrap();
        self.engine
            .build(&recipe, &BuildOptions::default())
            .unwrap_or_else(|e| panic!("cannot build the macos-27 base: {e}"))
    }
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

/// The build logs in with a password it shares with no instance: an instance's sshd takes only keys, and its account
/// keeps no password hash for anything else to take.
#[skuld::test]
fn vm_a_macos_instance_refuses_password_login_and_its_account_has_no_password(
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
    let hash = up
        .run(&Command {
            run_as: RunAs::Elevated,
            ..Command::new(["dscl", ".", "-read", "/Users/user", "ShadowHashData"])
        })
        .unwrap();
    assert!(hash.stderr_lossy().contains("No such key: ShadowHashData"), "{hash:?}");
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
    assert_eq!(run_ok(&*up, &["ls", "/Volumes"]), "Macintosh HD\n");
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
/// it again and the seed applies again.
#[skuld::test]
fn vm_stop_of_a_macos_instance_ends_its_helper_and_vm_and_start_boots_it_again(
    #[fixture(vz_slot)] _slot: &Slot,
    #[fixture(macos_engine)] vm: &MacosEngine,
) {
    let image = vm.base();
    let up = Up::new(&image, "mac-stop", &options()).unwrap();
    let machine = up.dir().record().unwrap().machine.expect("a running machine").machine;
    assert_eq!(vm_pids().len(), 1);

    up.stop().unwrap();

    assert!(
        VmProcess::attach(&machine.process).unwrap().is_none(),
        "the helper still runs"
    );
    assert_eq!(vm_pids(), Vec::<u32>::new(), "the VM's process still runs");
    up.start().unwrap();
    assert_eq!(run_ok(&*up, &["whoami"]), "user\n");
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
