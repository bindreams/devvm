//! Building the root layer of a macOS guest from Apple's restore image, on a macOS 27 host: the helper installs macOS
//! into a bundle, its first start gives the guest a build-only account with Remote Login on, and over SSH as that
//! account the build installs the seed daemon, passwordless `sudo` and an sshd that takes only the instance's keys. The
//! guest then shuts itself down, and the bundle is the layer.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use secrecy::{ExposeSecret, SecretString};

use super::MacosGuest;
use super::seed::{APPLY_SCRIPT, APPLY_SCRIPT_PATH, DAEMON, DAEMON_PATH, SSHD_CONFIG, SSHD_CONFIG_PATH};
use crate::access::{Deadline, Keepalive, PasswordTarget, SshSession, VmExit};
use crate::backend::vz::backend::{VzBackend, check_vz_spec};
use crate::backend::vz::checks::macos_27;
use crate::backend::vz::control::Provision;
use crate::backend::vz::storage::DISK;
use crate::backend::{Backend, Endpoint, KillOutcome, Machine, MachineRecord, MachineSpec, process_remains_text};
use crate::contain::{Lifetime, VmProcess};
use crate::engine::build_dir::record_machine;
use crate::engine::keys::SSH_USER;
use crate::exit::ExitStatus;
use crate::guest::{BaseBuilder, BuildCtx, GuestOs};
use crate::host::Host;
use crate::instance::record::InstanceId;
use crate::progress::{Progress, Task, Total};
use crate::recipe::hash::{Framer, LayerKey};
use crate::recipe::{Pin, Source};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::layers::{Generation, LayerDir, LayerMeta};
use crate::vm::{DEFAULT_CPUS, DEFAULT_MEMORY, shut_down_by_command};
use crate::{Arch, Command, Error, ErrorKind, GuestKind, Network, Result, random};

#[cfg(test)]
#[path = "builder_tests.rs"]
mod builder_tests;

/// The directory of the build's own files below [`BuildCtx::work`]; the bundle the guest is installed into is in it.
const WORK_DIR: &str = "macos-base";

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

/// Run by `sudo` as root, given the staging directory, the account and [`SUDOERS_PATH`]: installs the file `$1/<n>` whole
/// at the `n`-th path after those (a file sshd or `sudo` reads appears at once, by rename), owned by root, with the mode
/// after the path. The sudoers rule is checked by `visudo` before it is placed. Then it changes the account's password,
/// which every instance of the base would share, to one nobody keeps: root may not remove the password of an account
/// with a secure token (`eDSPermissionError`).
const PROVISION: &str = r#"set -eu
d=$1
user=$2
sudoers=$3
shift 3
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
# Assigned first: `set -e` does not see a substitution inside dscl's arguments, and an empty one would set no password.
new=$(head -c 16 /dev/urandom | xxd -p)
[ "${#new}" -eq 32 ] || { echo "cannot make the account's new password" >&2; exit 1; }
# dscl takes both passwords as arguments; the build guest runs nothing but this build to see them.
dscl . -passwd "/Users/$user" "$(head -n 1 "$d/password")" "$new"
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
        framer.str(INSTALL).str(PROVISION);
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

    /// Installs macOS from `pin`'s image, provisions it and commits the bundle into `staging`. Everything that can
    /// refuse the build without the image refuses before it downloads.
    fn run(self, pin: &Pin, staging: &LayerDir) -> Result<()> {
        let disk = self.work.join(DISK);
        let size = base_disk_size(self.ctx.resources.disk)?;
        let install = self.spec(&disk, "install.log", false)?;
        let first_boot = self.spec(&disk, "serial.log", true)?;
        check_vz_spec(&install)?;
        check_vz_spec(&first_boot)?;
        let ipsw = self.builder.fetcher.fetch(&Artifact {
            url: pin.url.clone(),
            hash: pin.hash,
        })?;
        create_disk(&disk, size)?;
        self.install(&install, &ipsw)?;
        self.provision(&first_boot)?;
        self.builder.backend.storage().commit_layer(&disk, staging)?;
        self.task.finish();
        Ok(())
    }

    /// The spec of a launch of the bundle that holds `disk`, writing `serial_log`, relaying SSH when `ssh`.
    fn spec(&self, disk: &Path, serial_log: &str, ssh: bool) -> Result<MachineSpec> {
        let arch = self.ctx.arch;
        let accel = self
            .builder
            .host
            .accelerator(arch)
            .map_err(|unavailable| Error::new(ErrorKind::Unavailable, unavailable.to_string()))?;
        Ok(MachineSpec {
            id: InstanceId::random(),
            dir: self.work.clone(),
            arch,
            accel,
            cpus: self.ctx.resources.cpus.unwrap_or(DEFAULT_CPUS),
            memory: self.ctx.resources.memory.unwrap_or(DEFAULT_MEMORY),
            network: Network::Nat,
            disk: disk.to_owned(),
            media: Vec::new(),
            profile: MacosGuest.device_profile(arch),
            firmware: None,
            forwards: if ssh { vec![Endpoint::Normal] } else { Vec::new() },
            serial_log: self.work.join(serial_log),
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

    /// Boots the installed disk of `spec` with a build-only account, installs the seed daemon, passwordless `sudo` and
    /// devvm's sshd configuration over SSH as that account, and returns once the guest has shut itself down.
    fn provision(&self, spec: &MachineSpec) -> Result<()> {
        self.task.status("first boot");
        let password = SecretString::from(hex::encode(random::bytes::<16>()));
        let mut machine = self.builder.backend.launch_provisioned(
            spec,
            Provision {
                user: SSH_USER.to_owned(),
                password: password.clone(),
            },
        )?;
        let record = machine.record();
        let provisioned = self
            .record(&record)
            .and_then(|()| machine.resume())
            .and_then(|()| self.connect(&*machine, &record, password.clone()))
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
            Err(error) => Err(self.failed(error, machine.kill(None), &spec.serial_log)),
        }
    }

    /// `error` of a machine that was then killed with `killed` ([`after_kill`]), with a copy of its serial log `log` kept.
    fn failed(&self, error: Error, killed: Result<KillOutcome>, log: &Path) -> Error {
        self.ctx.keep_serial_log(log, after_kill(error, killed, log))
    }

    /// A session as the build-only account to the guest of `machine`, once it answers.
    fn connect(&self, machine: &dyn Machine, record: &MachineRecord, password: SecretString) -> Result<SshSession> {
        let Some((_, addr)) = machine
            .ssh_endpoints()
            .iter()
            .find(|(endpoint, _)| *endpoint == Endpoint::Normal)
        else {
            return Err(Error::new(
                ErrorKind::Internal,
                "the machine of the macOS base reports no SSH endpoint",
            ));
        };
        let Some(process) = VmProcess::attach(&record.process)? else {
            return Err(Error::new(
                ErrorKind::ConnectionLost,
                "the VM process of the macOS base exited before its first boot answered",
            )
            .with_serial_log(&record.serial_log));
        };
        SshSession::connect_with_password(
            &PasswordTarget {
                addr: *addr,
                user: SSH_USER.to_owned(),
                password,
                serial_log: record.serial_log.clone(),
            },
            Keepalive::STANDARD,
            VmExit::watch(process)?,
            Some(Deadline::start(self.ctx.boot_bound)?.into()),
            &*self.ctx.progress,
        )
    }

    fn record(&self, machine: &MachineRecord) -> Result<()> {
        record_machine(self.builder.host, &self.ctx.work, GuestKind::Macos, machine)
    }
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

/// Installs [`files`] as root through `sudo`, which reads `password`. The files and `password` are written to the new
/// host directory `staging` and copied over SFTP to [`GUEST_STAGING`]: the command, which errors quote and the guest's
/// `ps` shows, names only paths and modes. The guest has booted, so `session`'s deadline ends nothing from here on.
fn install_files(
    session: &SshSession,
    host: &dyn Host,
    progress: &dyn Progress,
    staging: &Path,
    password: &SecretString,
) -> Result<()> {
    session.lift_deadline();
    let write = |name: &str, bytes: &[u8], private: bool| {
        let path = staging.join(name);
        let written = if private {
            host.write_private(&path, bytes).map(drop)
        } else {
            std::fs::write(&path, bytes)
        };
        written.map_err(|e| Error::io(ErrorKind::Io, format!("cannot write {}", path.display()), e))
    };
    std::fs::create_dir(staging)
        .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", staging.display()), e))?;
    let staged = (|| -> Result<Vec<String>> {
        write("password", format!("{}\n", password.expose_secret()).as_bytes(), true)?;
        write("provision", PROVISION.as_bytes(), false)?;
        let mut argv = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            INSTALL.to_owned(),
            "devvm-install".to_owned(),
        ];
        let sftp = session.sftp()?;
        let (guest_dir, _) = sftp.expanded(GUEST_STAGING)?;
        argv.extend([guest_dir.clone(), SSH_USER.to_owned(), SUDOERS_PATH.to_owned()]);
        for (n, (path, mode, text)) in files().iter().enumerate() {
            write(&n.to_string(), text.as_bytes(), false)?;
            argv.extend([(*path).to_owned(), (*mode).to_owned()]);
        }
        let guest: Arc<dyn GuestOs> = Arc::new(MacosGuest);
        sftp.copy_in(staging, &guest_dir, host, &guest, progress)?;
        Ok(argv)
    })();
    // The password leaves the host once copied, whether or not the copy succeeded.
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
    let argv = match (staged, removed) {
        (Ok(argv), removed) => removed.map(|()| argv)?,
        (Err(e), Ok(())) => return Err(e),
        (Err(e), Err(left)) => {
            return Err(e.with_step_naming(&left, |left| format!("cleaning up failed as well: {left}")));
        }
    };
    let output = session.exec_collect(MacosGuest.command_line(&Command::new(argv))?)?;
    if output.status == ExitStatus::Code(0) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Unavailable,
        format!(
            "the macOS base cannot install its files as root: the command ended with {}: {}",
            output.status.describe(),
            output.stderr_lossy().trim()
        ),
    ))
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
