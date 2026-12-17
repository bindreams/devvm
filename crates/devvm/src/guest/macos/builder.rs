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
use crate::access::{BootBound, Keepalive, PasswordTarget, SshSession, VmExit};
use crate::backend::vz::backend::VzBackend;
use crate::backend::vz::checks::macos_27;
use crate::backend::vz::control::Provision;
use crate::backend::vz::storage::DISK;
use crate::backend::{Backend, Endpoint, Machine, MachineRecord, MachineSpec};
use crate::contain::{Lifetime, VmProcess};
use crate::engine::DEFAULT_BOOT_BOUND;
use crate::engine::build_dir::record_machine;
use crate::engine::keys::SSH_USER;
use crate::exit::ExitStatus;
use crate::guest::{BaseBuilder, BuildCtx, GuestOs, Shutdown};
use crate::host::Host;
use crate::instance::record::InstanceId;
use crate::progress::{Task, Total};
use crate::recipe::hash::{Framer, LayerKey};
use crate::recipe::{Pin, Source};
use crate::store::fetch::{Artifact, Fetcher};
use crate::store::layers::{Generation, LayerDir, LayerMeta};
use crate::vm::{DEFAULT_CPUS, DEFAULT_MEMORY, shut_down_by_command};
use crate::{Command, Error, ErrorKind, GuestKind, Network, Result, random};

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

/// The rule that lets the guest account run anything as root without a password, as an instance's elevated commands
/// do (`sudo -n`).
const SUDOERS: &str = "user ALL=(ALL) NOPASSWD: ALL\n";
/// Where [`PROVISION`] installs [`SUDOERS`].
const SUDOERS_PATH: &str = "/etc/sudoers.d/devvm";

/// Run by `sudo` as the build-only account: installs each file it is given whole (a file sshd or `sudo` reads appears
/// at once, by rename), owned by root. `$1` is the sudoers rule, checked by `visudo` before it is placed; then a path,
/// a mode and the text for each other file.
const PROVISION: &str = r#"set -eu
put() {
    mkdir -p "$(dirname "$1")"
    staged=$(mktemp "$1.XXXXXX")
    printf '%s' "$3" > "$staged"
    chown root:wheel "$staged"
    chmod "$2" "$staged"
    if [ "$1" = /etc/sudoers.d/devvm ] && ! visudo -cqf "$staged"; then
        rm -f "$staged"
        echo "visudo refuses the sudoers rule" >&2
        exit 1
    fi
    mv -f "$staged" "$1"
}
put /etc/sudoers.d/devvm 440 "$1"
shift
while [ $# -gt 0 ]; do
    put "$1" "$2" "$3"
    shift 3
done
"#;

/// Builds a macOS root layer from a restore image. It holds what [`BuildCtx`] does not carry: the verified downloader
/// and the backend whose helper installs and runs the guest.
pub(crate) struct MacosBuilder {
    fetcher: Arc<Fetcher>,
    backend: Arc<VzBackend>,
    host: &'static dyn Host,
}

/// The size of a base's disk: `asked` (the recipe's `resources.disk`) rounded up to a sector, or [`BASE_DISK`]. A size
/// that rounds past `u64::MAX` is a `recipe` error.
fn base_disk_size(asked: Option<u64>) -> Result<u64> {
    match asked {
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
    fn definition_hash(&self) -> [u8; 32] {
        let mut framer = Framer::unkeyed();
        framer
            .str("devvm macos base definition 1")
            .u32(MacosGuest.semantics_version())
            .u64(BASE_DISK);
        for text in [
            PROVISION,
            SUDOERS,
            SUDOERS_PATH,
            APPLY_SCRIPT,
            APPLY_SCRIPT_PATH,
            DAEMON,
            DAEMON_PATH,
        ] {
            framer.str(text);
        }
        framer.str(SSHD_CONFIG).str(SSHD_CONFIG_PATH);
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

    /// Installs macOS from `pin`'s image, provisions it and commits the bundle into `staging`.
    fn run(self, pin: &Pin, staging: &LayerDir) -> Result<()> {
        let ipsw = self.builder.fetcher.fetch(&Artifact {
            url: pin.url.clone(),
            hash: pin.hash,
        })?;
        let disk = self.work.join(DISK);
        self.create_disk(&disk)?;
        self.install(&disk, &ipsw)?;
        self.provision(&disk)?;
        self.builder.backend.storage().commit_layer(&disk, staging)?;
        self.task.finish();
        Ok(())
    }

    /// The empty, sparse disk the install writes, of [`base_disk_size`].
    fn create_disk(&self, disk: &Path) -> Result<()> {
        let size = base_disk_size(self.ctx.resources.disk)?;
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
            profile: MacosGuest.device_profile(),
            firmware: None,
            forwards: if ssh { vec![Endpoint::Normal] } else { Vec::new() },
            serial_log: self.work.join(serial_log),
            lifetime: Lifetime::DiesWithOwner,
        })
    }

    /// Installs macOS from `ipsw` onto `disk`, saying how far it is.
    fn install(&self, disk: &Path, ipsw: &Path) -> Result<()> {
        self.task.status("installing macOS");
        let mut install = self
            .builder
            .backend
            .launch_install(&self.spec(disk, "install.log", false)?, ipsw)?;
        // Recorded before it runs, so a sweep after this process died finds it.
        let ran = self.record(&install.record()).and_then(|()| {
            install.run(&mut |fraction| self.task.status(format!("installing macOS: {:.0}%", fraction * 100.0)))
        });
        match ran {
            Ok(()) => Ok(()),
            Err(error) => Err(after_kill(error, install.kill())),
        }
    }

    /// Boots the installed `disk` with a build-only account, installs the seed daemon, passwordless `sudo` and devvm's
    /// sshd configuration over SSH as that account, and returns once the guest has shut itself down.
    fn provision(&self, disk: &Path) -> Result<()> {
        self.task.status("first boot");
        let password = SecretString::from(hex::encode(random::bytes::<16>()));
        let spec = self.spec(disk, "serial.log", true)?;
        let mut machine = self.builder.backend.launch_provisioned(
            &spec,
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
                install_files(&session, &password)?;
                self.task.status("shutting down");
                let Shutdown::Command(command) = MacosGuest.shutdown() else {
                    unreachable!("a macOS guest shuts itself down")
                };
                shut_down_by_command(&MacosGuest, &session, &command, &mut *machine)
            });
        match provisioned {
            Ok(()) => Ok(()),
            Err(error) => Err(after_kill(error, machine.kill())),
        }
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
            Some(BootBound::start(DEFAULT_BOOT_BOUND)?),
            &*self.ctx.progress,
        )
    }

    fn record(&self, machine: &MachineRecord) -> Result<()> {
        record_machine(self.builder.host, &self.ctx.work, GuestKind::Macos, machine)
    }
}

/// Installs the build's files as root through `sudo`, which takes `password` on its standard input: `password` and
/// each file are arguments of the command, which no error quotes.
fn install_files(session: &SshSession, password: &SecretString) -> Result<()> {
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        r#"printf '%s\n' "$1" | sudo -S -p '' -- sh -c "$2" devvm-provision "$3" "$4" 755 "$5" "$6" 644 "$7" "$8" 644 "$9""#
            .to_owned(),
        "devvm-provision".to_owned(),
        password.expose_secret().to_owned(),
        PROVISION.to_owned(),
        SUDOERS.to_owned(),
    ];
    for (path, text) in [
        (APPLY_SCRIPT_PATH, APPLY_SCRIPT),
        (DAEMON_PATH, DAEMON),
        (SSHD_CONFIG_PATH, SSHD_CONFIG),
    ] {
        argv.extend([path.to_owned(), text.to_owned()]);
    }
    let output = session.exec_collect(&MacosGuest.wrap(&Command::new(argv))?)?;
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

/// `error`, naming a kill that failed after it: the VM may still run.
fn after_kill(error: Error, killed: Result<()>) -> Error {
    match killed {
        Ok(()) => error,
        Err(kill) => error.with_step_naming(&kill, |kill| {
            format!("cleaning up failed as well, so a VM process that may still run remains ({kill})")
        }),
    }
}
