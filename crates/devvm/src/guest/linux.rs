//! The Linux guest: how commands are wrapped for the guest shell, the first-boot seed, and the root layer build.

use std::sync::Arc;

use crate::access::SshSession;
use crate::access::paths::expand_guest_path;
use crate::backend::{DeviceProfile, DiskBus, MediaKind, NetModel, Video};
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::builder::WindowsBuilder;
use crate::guest::{BaseBuilder, GuestOs, Guests, Readiness, SEED_IMAGE, SeedMedia, SeedSpec, missing};
use crate::host::{Host, names};
use crate::media::write_cidata_image;
use crate::recipe::{Setting, Shell};
use crate::{Command, Error, ErrorKind, GuestKind, Result, RunAs};

pub(crate) mod builder;
mod ready;
mod seed;
mod wrap;

pub(crate) use builder::LinuxBuilder;

#[cfg(test)]
#[path = "linux_tests.rs"]
mod linux_tests;

#[cfg(all(test, unix))]
#[path = "linux_flush_tests.rs"]
mod flush_tests;

/// The guests a build with the QEMU backend knows: Linux and Windows. macOS guests are not built yet.
pub(crate) struct QemuGuests {
    linux: Arc<LinuxBuilder>,
    windows: Arc<WindowsBuilder>,
}

impl QemuGuests {
    pub(crate) fn new(linux: Arc<LinuxBuilder>, windows: Arc<WindowsBuilder>) -> QemuGuests {
        QemuGuests { linux, windows }
    }
}

impl Guests for QemuGuests {
    fn os(&self, kind: GuestKind) -> Result<Arc<dyn GuestOs>> {
        match kind {
            GuestKind::Linux => Ok(Arc::new(LinuxGuest)),
            GuestKind::Windows => Ok(Arc::new(WindowsGuest)),
            GuestKind::Macos => Err(missing(kind)),
        }
    }

    fn builder(&self, kind: GuestKind) -> Result<Arc<dyn BaseBuilder>> {
        match kind {
            GuestKind::Linux => Ok(self.linux.clone()),
            GuestKind::Windows => Ok(self.windows.clone()),
            GuestKind::Macos => Err(missing(kind)),
        }
    }
}

/// The cloud image's guests: Ubuntu 24.04 with cloud-init, reached as `user` over SSH.
pub(crate) struct LinuxGuest;

/// `sync`, then `sync -f` on the mount point of every `/dev/` line of the mounts file (`$1`, else `/proc/mounts`);
/// exits 1 if any failed or the mounts file cannot be opened.
/// `/proc/mounts` writes a space, tab, newline or backslash in a mount point as `\NNN` octal: `sed` turns each into
/// the `\0NNN` that `printf %b` reads, and the `.` keeps `$(...)` from dropping a trailing newline.
const FLUSH_SCRIPT: &str = r#"status=0
sync || status=1
while read -r source target _; do
  case $source in /dev/*) ;; *) continue ;; esac
  target=$(printf '%s' "$target" | sed 's/\\\([0-7][0-7][0-7]\)/\\0\1/g')
  target=$(printf '%b.' "$target")
  sync -f -- "${target%.}" || status=1
done < "${1:-/proc/mounts}" || status=1
exit $status
"#;

/// The shell script of a `copy` step's one guest command. `$1` is the destination directory, `$2` the uploaded archive.
/// The archive is removed whatever the extraction did, and the command ends with the extraction's status.
const EXTRACT: &str = r#"mkdir -p -- "$1" && tar -xf "$2" -C "$1"; status=$?; rm -f -- "$2"; exit $status"#;

impl GuestOs for LinuxGuest {
    fn instance_seed(&self, host: &dyn Host, spec: &SeedSpec) -> Result<SeedMedia> {
        let media = write_cidata_image(
            host,
            &seed::seed_files(spec)?,
            MediaKind::Disk,
            true,
            0,
            &spec.dir.join(SEED_IMAGE),
        )?;
        Ok(SeedMedia { media })
    }

    fn boot_id_command(&self) -> Command {
        Command::new(["cat", "/proc/sys/kernel/random/boot_id"])
    }

    /// `sync`, which flushes every filesystem and raw device, then `syncfs` on every mounted filesystem whose source is
    /// a `/dev/` device. Unlike `sync(2)`, `syncfs` reports a write-back error, so a failed write exits non-zero; that
    /// is detected on the `/dev/`-sourced mounts only. It runs elevated, so it needs the guest's passwordless `sudo`: as
    /// the user, `sync -f` cannot open a root-only mount point (`/boot/efi` on an Ubuntu cloud image) and fails every
    /// flush.
    fn flush_command(&self) -> Command {
        Command {
            run_as: RunAs::Elevated,
            ..Command::new(["sh", "-c", FLUSH_SCRIPT])
        }
    }

    /// The string sshd hands to the account's shell for `cmd`; `usage` for an empty argv or working directory, a NUL
    /// byte or a string over the single-argument size limit.
    fn wrap(&self, cmd: &Command) -> Result<String> {
        wrap::wrap(cmd)
    }

    /// Total. A `~user/...` path was refused where it entered (`check_guest_path`); here it passes unchanged.
    fn sftp_path(&self, guest_path: &str, home: &str) -> String {
        expand_guest_path(guest_path, home)
    }

    /// The server's paths are the guest's own, so there is nothing to undo; a `~` the user wrote is already expanded.
    fn user_path(&self, sftp_path: &str) -> String {
        sftp_path.to_owned()
    }

    /// Bumped whenever `wrap`, `user:`, `cwd:` or elevation behavior changes.
    fn semantics_version(&self) -> u32 {
        1
    }

    fn device_profile(&self) -> DeviceProfile {
        DeviceProfile {
            disk: DiskBus::Virtio,
            net: NetModel::Virtio,
            video: Video::None,
            no_reboot: false,
        }
    }

    fn wait_ready(&self, ssh: &SshSession) -> Result<Readiness> {
        ready::readiness(&ssh.exec_collect(ready::CLOUD_INIT_STATUS)?)
    }

    fn shell_argv(&self, shell: Option<Shell>, script: &str) -> Result<Vec<String>> {
        let program: &[&str] = match shell {
            None | Some(Shell::Bash) => &["bash", "-c"],
            Some(Shell::Sh) => &["sh", "-c"],
            Some(Shell::Pwsh) => &["pwsh", "-NoProfile", "-Command"],
            Some(Shell::Cmd) => {
                return Err(Error::new(
                    ErrorKind::Recipe,
                    "the shell `cmd` does not exist in a Linux guest",
                ));
            }
        };
        Ok(program
            .iter()
            .map(|part| (*part).to_owned())
            .chain([script.to_owned()])
            .collect())
    }

    fn setting_command(&self, setting: &Setting) -> Result<Command> {
        Err(Error::new(
            ErrorKind::Recipe,
            format!(
                "a {} guest does not have the setting `{}`",
                GuestKind::Linux.as_str(),
                setting.name()
            ),
        ))
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        names::posix_problem(name)
    }

    /// The paths are arguments of the script, never text in it, so no quoting of theirs is written here: the guest's
    /// own wrapping quotes them. The archive is outside `destination` and gone before the disk is committed, so no
    /// later layer or instance carries it.
    fn extract_command(&self, destination: &str, archive: &str) -> Result<Command> {
        let mut argv = self.shell_argv(Some(Shell::Sh), EXTRACT)?;
        argv.extend(["devvm-copy".to_owned(), destination.to_owned(), archive.to_owned()]);
        Ok(Command {
            argv,
            run_as: RunAs::User,
            cwd: None,
        })
    }

    fn keeps_permission_bits(&self) -> bool {
        true
    }

    fn ignores_case(&self) -> bool {
        false
    }

    fn copy_scratch_dir(&self) -> &'static str {
        "/tmp"
    }
}
