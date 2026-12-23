//! Building the root layer of a macOS guest from Apple's restore image, on a macOS 27 host: the helper installs macOS
//! into a bundle, and the guest gets a build-only account with Remote Login on. macOS 27 and later get it from the first
//! start's provisioning; older releases from an edit of the installed disk, plugged into a guest of the `macos-27` base,
//! which fills the account's home too. Over SSH as that account the build installs the seed daemon, passwordless `sudo`
//! and an sshd that takes only the instance's keys. The guest then shuts itself down, and the bundle is the layer. The
//! account keeps its random build password, which macOS 27 needs to log it in at the console: any program in the guest
//! can read it, since the account's `sudo` asks for none, and sshd takes no password.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use secrecy::{ExposeSecret, SecretString};

use super::MacosGuest;
use super::restore_image::{FirstBoot, first_boot, restore_image_version};
use super::seed::{APPLY_SCRIPT, APPLY_SCRIPT_PATH, DAEMON, DAEMON_PATH, SSHD_CONFIG, SSHD_CONFIG_PATH};
use crate::access::keys::InstanceKeys;
use crate::access::{BootWait, Deadline, Keepalive, PasswordTarget, SshSession};
use crate::backend::vz::backend::{VzBackend, check_vz_spec};
use crate::backend::vz::checks::macos_27;
use crate::backend::vz::control::Provision;
use crate::backend::vz::storage::DISK;
use crate::backend::{Backend, Endpoint, KillOutcome, Machine, MachineRecord, MachineSpec, process_remains_text};
use crate::contain::Lifetime;
use crate::engine::build_dir::record_machine;
use crate::engine::keys::{SSH_USER, ssh_address, target_for};
use crate::engine::ready::{await_boot, past_boot};
use crate::engine::watch_vm;
use crate::exit::{ExitStatus, Output};
use crate::guest::{BaseBuilder, BuildCtx, GuestOs, SeedKeys, SeedSpec};
use crate::host::Host;
use crate::instance::record::InstanceId;
use crate::progress::{Progress, Task, Total};
use crate::recipe::hash::{Framer, LayerKey};
use crate::recipe::{Pin, Source};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::layers::{ChainLease, Generation, LayerDir, LayerMeta};
use crate::vm::{DEFAULT_CPUS, DEFAULT_MEMORY, shut_down_by_command};
use crate::{Arch, Command, Error, ErrorKind, GuestKind, Network, Result, RunAs, random};

#[cfg(test)]
#[path = "builder_tests.rs"]
mod builder_tests;

/// The directory of the build's own files below [`BuildCtx::work`]; the bundle the guest is installed into is in it.
const WORK_DIR: &str = "macos-base";

/// The bundle of the guest that edits the installed disk, below [`WORK_DIR`].
const EDIT_DIR: &str = "edit";

/// The embedded recipe whose guest edits the disk of a release older than macOS 27.
const EDITOR_BASE: &str = "macos-27";

/// How a message names the guest of [`EDITOR_BASE`].
const EDITOR: &str = "the macos-27 guest that edits the installed disk";

/// Run as root in the [`EDITOR_BASE`] guest with the installed disk plugged in, given the guest directory that holds
/// the build password and the account to make.
pub(super) const EDIT: &str = include_str!("edit.sh");

/// The shell condition that the account `$1` is logged in at the console: it owns the console and its Finder runs.
const LOGGED_IN: &str = r#"[ "$(stat -f %Su /dev/console)" = "$1" ] && pgrep -x -u "$1" Finder > /dev/null"#;

/// Run by the account `$1` itself: returns once it is [`LOGGED_IN`] and has its Trash, which Finder makes after it has
/// started. The boot bound of the session ends it.
fn first_login() -> String {
    format!(r#"until {LOGGED_IN} && [ -d "$HOME/.Trash" ]; do sleep 1; done"#)
}

/// [`first_login`] for `account`, who runs it.
pub(crate) fn first_login_command(account: &str) -> Command {
    Command::new(["sh", "-c", &first_login(), "devvm-login", account])
}

/// Exits 0 only while the volume that [`EDIT`] named in `$1/edited` is mounted where it was, and writable.
const EDITED_DISK_IS_MOUNTED: &str = r#"edited=$(cat "$1/edited") || exit 1
line=$(mount | grep -F "$edited (")
if [ -z "$line" ]; then
    echo "not mounted any more: $edited" >&2
    exit 1
fi
case ${line#*"$edited ("} in
*read-only*)
    echo "mounted read-only: $edited" >&2
    exit 1
    ;;
esac
"#;

/// The guest directory the edit's files and the build password are copied to.
const GUEST_EDIT: &str = "~/.devvm-edit";

/// The disk of a base whose recipe sets no `resources.disk`, sparse: the size the helper's install was measured with.
/// macOS keeps its Recovery container after the system's, where nothing in the guest can move it (`diskutil` refuses
/// with System Integrity Protection on), so the system's container can never grow into a larger disk: a base is
/// installed at the size of the instances made of it.
const BASE_DISK: u64 = 64 << 30;

/// The smallest disk a base is installed on: measured 2026-12-17, a 32 GiB base built and its instance booted with
/// 2.8 GiB free.
const MIN_DISK: u64 = 32 << 30;

/// The rule that lets the guest account run anything as root without a password, as an instance's elevated commands
/// do (`sudo -n`).
fn sudoers() -> String {
    format!("{SSH_USER} ALL=(ALL) NOPASSWD: ALL\n")
}
const SUDOERS_PATH: &str = "/etc/sudoers.d/devvm";

/// The guest directory the build copies its files and its password to; [`INSTALL`] removes it.
const GUEST_STAGING: &str = "~/.devvm-provision";

/// Run as the build-only account: `$1` is [`GUEST_STAGING`], passed with the rest to [`PROVISION`]. `sudo` reads the
/// password from its file, and the directory is removed whatever [`PROVISION`] did.
const INSTALL: &str = r#"d=$1
shift
sudo -S -p '' -- sh "$d/provision" "$d" "$@" < "$d/password"
status=$?
rm -rf "$d"
exit "$status"
"#;

/// Run by `sudo` as root, given the staging directory and [`SUDOERS_PATH`]: installs the file `$1/<n>` whole
/// at the `n`-th path after those (a file sshd or `sudo` reads appears at once, by rename), owned by root, with the mode
/// after the path. The sudoers rule is checked by `visudo` before it is placed.
const PROVISION: &str = r#"set -eu
d=$1
sudoers=$2
shift 2
put() {
    mkdir -p "$(dirname "$2")"
    staged=$(mktemp "$2.XXXXXX")
    cat "$1" > "$staged"
    chown root:wheel "$staged"
    chmod "$3" "$staged"
    if [ "$2" = "$sudoers" ] && ! visudo -cqf "$staged"; then
        rm -f "$staged"
        echo "visudo refuses the sudoers rule" >&2
        exit 1
    fi
    mv -f "$staged" "$2"
}
n=0
while [ $# -gt 0 ]; do
    put "$d/$n" "$1" "$2"
    shift 2
    n=$((n + 1))
done
"#;

fn files() -> [(&'static str, &'static str, String); 4] {
    [
        (SUDOERS_PATH, "440", sudoers()),
        (APPLY_SCRIPT_PATH, "755", APPLY_SCRIPT.to_owned()),
        (DAEMON_PATH, "644", DAEMON.to_owned()),
        (SSHD_CONFIG_PATH, "644", SSHD_CONFIG.to_owned()),
    ]
}

/// Builds a macOS root layer from a restore image. It holds what [`BuildCtx`] does not carry: the verified downloader
/// and the backend whose helper installs and runs the guest.
pub(crate) struct MacosBuilder {
    fetcher: Arc<Fetcher>,
    backend: Arc<VzBackend>,
    host: &'static dyn Host,
}

/// The size of a base's disk: `asked` (the recipe's `resources.disk`) rounded up to a sector, or [`BASE_DISK`]. A size
/// below [`MIN_DISK`] or that rounds past `u64::MAX` is a `recipe` error.
fn base_disk_size(asked: Option<u64>) -> Result<u64> {
    match asked {
        Some(size) if size < MIN_DISK => Err(Error::new(
            ErrorKind::Recipe,
            format!(
                "a macOS guest needs a disk of at least {} GiB, not {size} bytes; set resources.disk higher",
                MIN_DISK >> 30
            ),
        )),
        Some(size) => size.checked_next_multiple_of(512).ok_or_else(|| {
            Error::new(
                ErrorKind::Recipe,
                format!("a disk of {size} bytes is more than a file can hold; set resources.disk lower"),
            )
        }),
        None => Ok(BASE_DISK),
    }
}

impl MacosBuilder {
    pub(crate) fn new(fetcher: Arc<Fetcher>, backend: Arc<VzBackend>, host: &'static dyn Host) -> MacosBuilder {
        MacosBuilder { fetcher, backend, host }
    }
}

impl BaseBuilder for MacosBuilder {
    /// Refuses a host older than macOS 27 before anything downloads (`Unavailable`): only macOS 27 provisions a guest.
    fn build_base(&self, src: &Source, ctx: &BuildCtx, staging: &LayerDir) -> Result<LayerMeta> {
        let Source::Ipsw(pin) = src else {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "a macOS base is built from Apple's restore image, which the recipe's `from: ipsw` names",
            ));
        };
        macos_27(&self.host.macos_version()).map_err(|missing| Error::new(ErrorKind::Unavailable, missing))?;
        Build::new(self, ctx)?.run(pin, staging)?;
        // The store owns the key, the generation and the creation time; it reads only the expiry from what a base
        // builder returns.
        Ok(LayerMeta {
            key: LayerKey::from_bytes([0; 16]),
            generation: Generation::from_bytes([0; 16]),
            parent: None,
            created: SystemTime::UNIX_EPOCH,
            expires: None,
        })
    }

    /// Every file the build installs and how it installs them, the default disk and the guest's semantics version.
    fn definition_hash(&self, _arch: Arch) -> [u8; 32] {
        let mut framer = Framer::unkeyed();
        framer
            .str("devvm macos base definition 1")
            .u32(MacosGuest.semantics_version())
            .u64(BASE_DISK);
        framer.str(INSTALL).str(PROVISION).str(EDIT).str(&first_login());
        for (path, mode, text) in files() {
            framer.str(path).str(mode).str(&text);
        }
        framer.finish_digest()
    }
}

/// One build of a base: where its bundle is, and the build as the person sees it.
struct Build<'a> {
    builder: &'a MacosBuilder,
    ctx: &'a BuildCtx,
    work: PathBuf,
    task: Task<'a>,
}

impl<'a> Build<'a> {
    fn new(builder: &'a MacosBuilder, ctx: &'a BuildCtx) -> Result<Build<'a>> {
        let work = ctx.work.join(WORK_DIR);
        std::fs::create_dir_all(&work)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", work.display()), e))?;
        Ok(Build {
            builder,
            ctx,
            work,
            task: ctx.progress.task("macOS base", Total::Unknown),
        })
    }

    /// Installs macOS from `pin`'s image, gives it the build-only account, sets it up and commits the bundle into
    /// `staging`. Everything that can refuse the build without the image refuses before it downloads. A release older
    /// than macOS 27 has the [`EDITOR_BASE`] base built, or found, before it is installed.
    fn run(self, pin: &Pin, staging: &LayerDir) -> Result<()> {
        let disk = self.work.join(DISK);
        let size = base_disk_size(self.ctx.resources.disk)?;
        let install = self.spec(&self.work, "install.log", false)?;
        let set_up = self.spec(&self.work, "serial.log", true)?;
        check_vz_spec(&install)?;
        check_vz_spec(&set_up)?;
        let ipsw = self.builder.fetcher.fetch(&Artifact {
            url: pin.url.clone(),
            hash: pin.hash,
        })?;
        let first_boot = first_boot(restore_image_version(&ipsw)?);
        let editor = match first_boot {
            FirstBoot::Provisioned => None,
            FirstBoot::EditedOffline => Some(self.ctx.base(EDITOR_BASE).map_err(|error| {
                let kind = error.kind();
                error.with_context(
                    kind,
                    format!("the {EDITOR_BASE} base, whose guest edits the installed disk"),
                )
            })?),
        };
        create_disk(&disk, size)?;
        self.install(&install, &ipsw)?;
        let password = SecretString::from(hex::encode(random::bytes::<16>()));
        let machine = match editor {
            None => {
                self.task.status("first boot");
                self.builder.backend.launch_provisioned(
                    &set_up,
                    Provision {
                        user: SSH_USER.to_owned(),
                        password: password.clone(),
                    },
                )?
            }
            Some(editor) => {
                self.edit(&editor, &disk, &password)?;
                drop(editor);
                self.task.status("first boot");
                self.builder.backend.launch(&set_up)?
            }
        };
        self.set_up(machine, password, first_boot)?;
        self.builder.backend.storage().commit_layer(&disk, staging)?;
        self.task.finish();
        Ok(())
    }

    /// The spec of a launch of the bundle `dir`, writing `serial_log` there, relaying SSH when `ssh`.
    fn spec(&self, dir: &Path, serial_log: &str, ssh: bool) -> Result<MachineSpec> {
        let arch = self.ctx.arch;
        let accel = self
            .builder
            .host
            .accelerator(arch)
            .map_err(|unavailable| Error::new(ErrorKind::Unavailable, unavailable.to_string()))?;
        Ok(MachineSpec {
            id: InstanceId::random(),
            dir: dir.to_owned(),
            arch,
            accel,
            cpus: self.ctx.resources.cpus.unwrap_or(DEFAULT_CPUS),
            memory: self.ctx.resources.memory.unwrap_or(DEFAULT_MEMORY),
            network: Network::Nat,
            disk: dir.join(DISK),
            media: Vec::new(),
            profile: MacosGuest.device_profile(arch),
            firmware: None,
            forwards: if ssh { vec![Endpoint::Normal] } else { Vec::new() },
            serial_log: dir.join(serial_log),
            lifetime: Lifetime::DiesWithOwner,
        })
    }

    /// Installs macOS from `ipsw` onto the disk of `spec`, saying how far it is.
    fn install(&self, spec: &MachineSpec, ipsw: &Path) -> Result<()> {
        self.task.status("installing macOS");
        let mut install = self.builder.backend.launch_install(spec, ipsw)?;
        // Recorded before it runs, so a sweep after this process died finds it.
        let ran = self.record(&install.record()).and_then(|()| {
            install.run(&mut |fraction| self.task.status(format!("installing macOS: {:.0}%", fraction * 100.0)))
        });
        match ran {
            Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error, install.kill(None), &spec.serial_log)),
        }
    }

    /// Makes the build-only account on the installed `disk`, with `password`, from a guest of `editor` (the
    /// [`EDITOR_BASE`] base) it is plugged into, and returns once that guest has shut down and its VM's process has
    /// ended, so the disk is free. A failure says that it is [`EDITOR`]'s.
    fn edit(&self, editor: &ChainLease, disk: &Path, password: &SecretString) -> Result<()> {
        self.edit_from(editor, disk, password).map_err(|error| {
            let kind = error.kind();
            error.with_context(kind, EDITOR)
        })
    }

    /// [`Build::edit`], whose failures do not say whose they are.
    fn edit_from(&self, editor: &ChainLease, disk: &Path, password: &SecretString) -> Result<()> {
        self.task
            .status(format!("starting a {EDITOR_BASE} guest to edit the installed disk"));
        let dir = self.work.join(EDIT_DIR);
        create_dir(&dir)?;
        let mut spec = self.spec(&dir, "serial.log", true)?;
        self.builder
            .backend
            .storage()
            .create_instance_disk(editor.tip().dir(), &spec.disk, None)?;
        let keys = InstanceKeys::generate()?;
        let seed_dir = dir.join("seed");
        create_dir(&seed_dir)?;
        let seed = MacosGuest.instance_seed(
            self.builder.host,
            &SeedSpec {
                hostname: spec.id.hostname(),
                dir: seed_dir,
                instance_id: spec.id,
                keys: SeedKeys {
                    client_public: keys.client_public.clone(),
                    host_private: keys.host_private.clone(),
                    host_public: keys.host_public.clone(),
                },
            },
        )?;
        spec.media.push(seed.media);
        let mut machine = self.builder.backend.launch_vz(&spec)?;
        let edited = self
            .record(&machine.record())
            .and_then(|()| machine.resume())
            .and_then(|()| self.editor_session(&machine.record(), &keys))
            .and_then(|session| {
                self.task.status("editing the installed disk");
                machine.attach_usb(disk)?;
                run_edit(
                    &session,
                    self.builder.host,
                    &*self.ctx.progress,
                    &dir.join("staging"),
                    password,
                )?;
                self.task.status(format!("shutting the {EDITOR_BASE} guest down"));
                shut_down_by_command(&MacosGuest, &session, &MacosGuest::shutdown_command(), &mut machine)
            });
        match edited {
            Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error, machine.kill(None), &spec.serial_log)),
        }
    }

    /// A session as the guest account to the [`EDITOR_BASE`] guest of `machine`, which takes `keys`, once it has booted.
    fn editor_session(&self, machine: &MachineRecord, keys: &InstanceKeys) -> Result<SshSession> {
        await_boot(
            &*self.ctx.progress,
            &MacosGuest,
            EDITOR,
            &target_for(EDITOR, machine, keys)?,
            &watch_vm(machine)?,
            &Deadline::start(self.ctx.boot_bound)?.into(),
        )
    }

    /// Boots `machine`, the installed disk, whose build-only account has `password`; installs the seed daemon,
    /// passwordless `sudo` and devvm's sshd configuration over SSH as that account, and returns once the guest has shut
    /// itself down.
    fn set_up(&self, mut machine: Box<dyn Machine>, password: SecretString, first_boot: FirstBoot) -> Result<()> {
        let record = machine.record();
        let provisioned = self
            .record(&record)
            .and_then(|()| machine.resume())
            .and_then(|()| self.account_session(&machine.record(), &password, first_boot))
            .and_then(|session| {
                self.task.status("installing the seed daemon");
                install_files(
                    &session,
                    self.builder.host,
                    &*self.ctx.progress,
                    &self.work.join("provision"),
                    &password,
                )?;
                self.task.status("shutting down");
                shut_down_by_command(&MacosGuest, &session, &MacosGuest::shutdown_command(), &mut *machine)
            });
        match provisioned {
            Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error, machine.kill(None), &record.serial_log)),
        }
    }

    /// `error` of a machine that was then killed with `killed` ([`after_kill`]), with a copy of its serial log `log` kept.
    fn failed(&self, error: Error, killed: Result<KillOutcome>, log: &Path) -> Error {
        self.ctx.keep_serial_log(log, after_kill(error, killed, log))
    }

    /// A session as the build-only account, which has `password`, to the guest of `machine`, once it answers. A
    /// [`FirstBoot::Provisioned`] account is waited for until it is [`LOGGED_IN`] and has its Trash.
    fn account_session(
        &self,
        machine: &MachineRecord,
        password: &SecretString,
        first_boot: FirstBoot,
    ) -> Result<SshSession> {
        let target = PasswordTarget {
            addr: ssh_address("the macOS base", machine)?,
            user: SSH_USER.to_owned(),
            password: password.clone(),
            serial_log: machine.serial_log.clone(),
        };
        let vm = watch_vm(machine)?;
        let wait = BootWait::from(Deadline::start(self.ctx.boot_bound)?);
        let connect = || {
            SshSession::connect_with_password(
                &target,
                Keepalive::STANDARD,
                vm.clone(),
                Some(wait.clone()),
                &*self.ctx.progress,
            )
        };
        past_boot(connect()?, &vm, &wait, connect, |session| match first_boot {
            FirstBoot::Provisioned => {
                self.task.status("waiting for the first login");
                await_first_login(session)
            }
            FirstBoot::EditedOffline => Ok(()),
        })
    }

    fn record(&self, machine: &MachineRecord) -> Result<()> {
        record_machine(self.builder.host, &self.ctx.work, GuestKind::Macos, machine)
    }
}

fn create_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir(dir).map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", dir.display()), e))
}

/// The empty, sparse `disk` the install writes, of `size` bytes.
fn create_disk(disk: &Path, size: u64) -> Result<()> {
    std::fs::File::create_new(disk)
        .and_then(|file| file.set_len(size))
        .map_err(|e| {
            Error::io(
                ErrorKind::Io,
                format!("cannot make the {size}-byte disk {}", disk.display()),
                e,
            )
        })
}

/// Installs [`files`] as root through `sudo`, which reads `password`. The files and `password` are copied to
/// [`GUEST_STAGING`] ([`copy_to_guest`]): the command, which errors quote and the guest's `ps` shows, names only paths and
/// modes.
fn install_files(
    session: &SshSession,
    host: &dyn Host,
    progress: &dyn Progress,
    staging: &Path,
    password: &SecretString,
) -> Result<()> {
    let password = format!("{}\n", password.expose_secret());
    let files = files();
    let mut copied: Vec<(String, &[u8], bool)> = vec![
        ("password".to_owned(), password.as_bytes(), true),
        ("provision".to_owned(), PROVISION.as_bytes(), false),
    ];
    for (n, (_, _, text)) in files.iter().enumerate() {
        copied.push((n.to_string(), text.as_bytes(), false));
    }
    let guest_dir = copy_to_guest(session, host, progress, staging, GUEST_STAGING, &copied)?;
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        INSTALL.to_owned(),
        "devvm-install".to_owned(),
        guest_dir,
        SUDOERS_PATH.to_owned(),
    ];
    for (path, mode, _) in &files {
        argv.extend([(*path).to_owned(), (*mode).to_owned()]);
    }
    run_checked(
        session,
        &Command::new(argv),
        "the macOS base cannot install its files as root",
    )
}

/// Runs [`EDIT`] as root in the [`EDITOR_BASE`] guest of `session`, with `password` for the account it makes; the
/// script and the password are copied to [`GUEST_EDIT`] ([`copy_to_guest`]). Returns once the edit is on the disk
/// ([`flush_edited_disk`]). An edit that succeeds leaves neither the password nor its hash in the guest; the guest's disk
/// after a failed one is discarded with the build's directory.
fn run_edit(
    session: &SshSession,
    host: &dyn Host,
    progress: &dyn Progress,
    staging: &Path,
    password: &SecretString,
) -> Result<()> {
    let password = format!("{}\n", password.expose_secret());
    let guest_dir = copy_to_guest(
        session,
        host,
        progress,
        staging,
        GUEST_EDIT,
        &[
            ("password".to_owned(), password.as_bytes(), true),
            ("edit".to_owned(), EDIT.as_bytes(), false),
        ],
    )?;
    let command = Command {
        run_as: RunAs::Elevated,
        ..Command::new([
            "sh".to_owned(),
            format!("{guest_dir}/edit"),
            guest_dir.clone(),
            SSH_USER.to_owned(),
        ])
    };
    run_checked(session, &command, "the installed disk cannot be edited")?;
    flush_edited_disk(session, &guest_dir)
}

/// Returns once the account that provisioning made is [`LOGGED_IN`] and has its Trash ([`first_login`]), both of which
/// happen after sshd first answers. `session` is still booting: its boot bound ends the wait. A guest that goes down
/// may end the command, or its channel, before the connection: that is `connection-lost` too.
fn await_first_login(session: &SshSession) -> Result<()> {
    let command = MacosGuest.command_line(&first_login_command(SSH_USER))?;
    let (waited, went_down) = match session.exec_collect(command) {
        Ok(output) => (
            checked(&output, "the wait for it failed"),
            output.status.is_going_down(),
        ),
        Err(e) => {
            let no_status = e.kind() == ErrorKind::NoExitStatus;
            (Err(e), no_status)
        }
    };
    waited.map_err(|e| {
        let kind = if went_down { ErrorKind::ConnectionLost } else { e.kind() };
        e.with_context(kind, "the account's first login did not finish")
    })
}

/// Puts what [`EDIT`] wrote on the edited disk, from the guest of `session` whose directory `guest_dir` it ran in. The
/// flush skips a volume that is not mounted or is read-only, as the kernel makes one after a write error, so the disk is
/// checked to be mounted and writable still.
fn flush_edited_disk(session: &SshSession, guest_dir: &str) -> Result<()> {
    run_checked(
        session,
        &MacosGuest.flush_command(),
        "the edited disk cannot be flushed",
    )?;
    run_checked(
        session,
        &edited_disk_is_mounted_command(guest_dir),
        "the edited disk may not be flushed",
    )
}

/// [`EDITED_DISK_IS_MOUNTED`] for the edit that ran in `guest_dir`.
pub(crate) fn edited_disk_is_mounted_command(guest_dir: &str) -> Command {
    Command::new(["sh", "-c", EDITED_DISK_IS_MOUNTED, "devvm-edited", guest_dir])
}

/// Copies `files` (name, contents, whether private) to the guest directory `guest_dir`, as the guest's SFTP server
/// expands it, which it returns. They are written first to the new host directory `staging` (a private one as
/// [`Host::write_private`] writes it), which is removed whether or not the copy succeeded.
fn copy_to_guest(
    session: &SshSession,
    host: &dyn Host,
    progress: &dyn Progress,
    staging: &Path,
    guest_dir: &str,
    files: &[(String, &[u8], bool)],
) -> Result<String> {
    create_dir(staging)?;
    let copied = (|| -> Result<String> {
        for (name, bytes, private) in files {
            let path = staging.join(name);
            let written = if *private {
                host.write_private(&path, bytes).map(drop)
            } else {
                std::fs::write(&path, bytes)
            };
            written.map_err(|e| Error::io(ErrorKind::Io, format!("cannot write {}", path.display()), e))?;
        }
        let sftp = session.sftp()?;
        let (guest_dir, _) = sftp.expanded(guest_dir)?;
        let guest: Arc<dyn GuestOs> = Arc::new(MacosGuest);
        sftp.copy_in(staging, &guest_dir, host, &guest, progress)?;
        Ok(guest_dir)
    })();
    // The files staged on the host are not needed past the copy, whether or not it succeeded.
    let removed = std::fs::remove_dir_all(staging).map_err(|e| {
        Error::io(
            ErrorKind::Io,
            format!(
                "cannot remove {}, so the build password is still on this host",
                staging.display()
            ),
            e,
        )
    });
    match (copied, removed) {
        (Ok(guest_dir), removed) => removed.map(|()| guest_dir),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(left)) => Err(e.with_step_naming(&left, |left| format!("cleaning up failed as well: {left}"))),
    }
}

/// Runs `command` over `session`; it fails as [`checked`] says.
fn run_checked(session: &SshSession, command: &Command, what: &str) -> Result<()> {
    checked(&session.exec_collect(MacosGuest.command_line(command)?)?, what)
}

/// Another status than 0 is `unavailable`: `what`, the status, the command's stderr, and any loss of output as a step.
fn checked(output: &Output, what: &str) -> Result<()> {
    if output.status == ExitStatus::Code(0) {
        return Ok(());
    }
    let error = Error::new(
        ErrorKind::Unavailable,
        format!(
            "{what}: the command ended with {}: {}",
            output.status.describe(),
            output.stderr_lossy().trim()
        ),
    );
    Err(match &output.loss {
        Some(loss) => error.with_step_naming(loss, |loss| format!("the output was lost ({loss})")),
        None => error,
    })
}

/// `error`, naming a kill that failed after it, as the VM may still run, or macOS's process that a kill left holding
/// `serial_log`.
fn after_kill(error: Error, killed: Result<KillOutcome>, serial_log: &Path) -> Error {
    match killed {
        Ok(KillOutcome::Ended) => error,
        Ok(KillOutcome::ProcessRemains) => {
            let remains = process_remains_text(serial_log, error.serial_log());
            error.with_step(remains)
        }
        Err(kill) => error.with_step_naming(&kill, |kill| {
            format!("cleaning up failed as well, so a VM process that may still run remains ({kill})")
        }),
    }
}
