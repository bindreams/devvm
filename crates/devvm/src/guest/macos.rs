//! The macOS guest: commands run through the Linux guest's `bash` wrapper, and a boot daemon applies the per-instance
//! seed.

use crate::access::SshSession;
use crate::backend::{DeviceProfile, DiskBus, MediaKind, NetModel, Video};
use crate::guest::linux::LinuxGuest;
use crate::guest::linux::wrap::{self, LineLimit};
use crate::guest::{GuestOs, Readiness, SEED_IMAGE, SeedMedia, SeedSpec, posix_shell_argv, unknown_setting};
use crate::host::{Host, names};
use crate::media::write_cidata_image;
use crate::recipe::{Setting, Shell};
use crate::{Command, GuestKind, Result, RunAs};

mod ready;
pub(crate) mod seed;

#[cfg(test)]
#[path = "macos_tests.rs"]
mod macos_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "macos_host_tests.rs"]
mod macos_host_tests;

/// Measured on macOS 27.2.1: sshd ends the connection on an exec request whose command is longer, the SSH packet
/// limit of 256 KiB less the request's own bytes. The kernel's limit (`ARG_MAX`, 1 MiB) is never reached.
const LINE_LIMIT: LineLimit = LineLimit {
    bytes: 262_121,
    refuser: "the guest's sshd refuses a command line",
};

/// Syncs each volume of `df`'s JSON listing (`argv[0]`) with `sync_volume_np`, which waits for write-back and then
/// sends `F_FULLFSYNC`; `sync` returns before write-back ends (XNU's sync(2) is `MNT_NOWAIT`). Each volume that fails is
/// named on stderr and the script exits 1. The kernel drops a volume's write-back error and returns only the
/// `F_FULLFSYNC` one.
const FLUSH_VOLUMES: &str = r#"ObjC.import('stdlib');
ObjC.bindFunction('sync_volume_np', ['int', ['char *', 'int']]);
ObjC.bindFunction('strerror', ['char *', ['int']]);
const SYNC_VOLUME_FULLSYNC = 1, SYNC_VOLUME_WAIT = 2;
function run(argv) {
  let status = 0;
  for (const volume of JSON.parse(argv[0])['storage-system-information'].filesystem) {
    const error = $.sync_volume_np(volume['mounted-on'], SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT);
    if (error !== 0) {
      console.log('cannot flush ' + volume['mounted-on'] + ': ' + $.strerror(error));
      status = 1;
    }
  }
  $.exit(status);
}
"#;

/// A macOS guest installed from an IPSW, reached as `user` over SSH.
pub(crate) struct MacosGuest;

impl MacosGuest {
    /// The command that shuts the guest down. Virtualization.framework's stop request opens loginwindow's Shut Down
    /// dialog instead, which nothing headless answers.
    pub(crate) fn shutdown_command(&self) -> Command {
        Command {
            run_as: RunAs::Elevated,
            ..Command::new(["shutdown", "-h", "now"])
        }
    }
}

impl GuestOs for MacosGuest {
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

    /// A UUID that `kern.bootsessionuuid` draws anew at every boot.
    fn boot_id_command(&self) -> Command {
        Command::new(["sysctl", "-n", "kern.bootsessionuuid"])
    }

    /// Every local file system, read-only ones too: they sync without error (measured on macOS 27.2.1).
    fn flush_command(&self) -> Command {
        Command {
            run_as: RunAs::Elevated,
            ..Command::new([
                "sh",
                "-c",
                r#"volumes=$(df -a -l --libxo json) && exec osascript -l JavaScript -e "$1" "$volumes""#,
                "sh",
                FLUSH_VOLUMES,
            ])
        }
    }

    fn wrap(&self, cmd: &Command) -> Result<String> {
        wrap::wrap(cmd, LINE_LIMIT)
    }

    fn sftp_path(&self, guest_path: &str, home: &str) -> String {
        LinuxGuest.sftp_path(guest_path, home)
    }

    fn user_path(&self, sftp_path: &str) -> String {
        LinuxGuest.user_path(sftp_path)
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

    /// The seed daemon writes the host key last, so once sshd answers its report is there to read.
    fn wait_ready(&self, ssh: &SshSession) -> Result<Readiness> {
        ready::readiness(&ssh.exec_collect(ready::SEED_STATUS)?)
    }

    fn shell_argv(&self, shell: Option<Shell>, script: &str) -> Result<Vec<String>> {
        posix_shell_argv("macOS", shell, script)
    }

    fn setting_command(&self, setting: &Setting) -> Result<Command> {
        Err(unknown_setting(GuestKind::Macos, setting))
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        names::posix_problem(name)
    }

    fn keeps_permission_bits(&self) -> bool {
        true
    }

    /// The Linux guest's command: macOS has the same `sh`, `mkdir -p` and `tar -xf -C`.
    fn extract_command(&self, destination: &str, archive: &str) -> Result<Command> {
        LinuxGuest.extract_command(destination, archive)
    }

    fn copy_scratch_dir(&self) -> &'static str {
        "/tmp"
    }
}
