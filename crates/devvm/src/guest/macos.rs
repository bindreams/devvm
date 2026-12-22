//! The macOS guest: a POSIX guest whose boot daemon applies the per-instance seed.

use crate::access::SshSession;
use crate::backend::{DeviceProfile, DiskBus, NetModel, SerialPort, Video};
use crate::guest::posix::{self, LineLimit};
use crate::guest::{GuestOs, Readiness, SEED_IMAGE, SeedMedia, SeedSpec, Shutdown, unknown_setting};
use crate::host::{Host, names};
use crate::media::archive::write_seed_archive;
use crate::recipe::{Setting, Shell};
use crate::{Arch, Command, GuestKind, Result, RunAs};

pub(crate) mod builder;
mod ready;
mod restore_image;
pub(crate) mod seed;

#[cfg(test)]
#[path = "macos_tests.rs"]
mod macos_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "macos_host_tests.rs"]
mod macos_host_tests;

/// The SSH packet limit (256 KiB) less the request's own bytes; sshd ends the connection on a longer command (measured on
/// macOS 27.2.1). The kernel's `ARG_MAX` (1 MiB) is never reached.
const LINE_LIMIT: LineLimit = LineLimit {
    bytes: 262_121,
    refuser: "the guest's sshd refuses a command line",
};

/// Syncs each volume of `df`'s JSON listing (`argv[0]`) with `sync_volume_np`, which waits for write-back and then
/// sends `F_FULLFSYNC`; `sync` returns before write-back ends (XNU's sync(2) is `MNT_NOWAIT`). Each volume that fails is
/// named on stderr and the script exits 1. The kernel drops a volume's write-back error and returns only the
/// `F_FULLFSYNC` one.
///
/// Skipped: a volume Foundation calls read-only (a read-only FAT volume refuses the wait with `EACCES`, measured as the
/// user on macOS 27.2.1; Foundation calls the sealed system volume writable, and it syncs), and one whose sync failed and
/// whose mount point is gone or no longer a volume's root, unmounted since `df` listed it. A volume the kernel made
/// read-only after a write error is skipped too, so its lost writes go unreported, as the dropped write-back error is.
const FLUSH_VOLUMES: &str = r#"ObjC.import('Foundation');
ObjC.import('stdlib');
ObjC.bindFunction('sync_volume_np', ['int', ['char *', 'int']]);
ObjC.bindFunction('strerror', ['char *', ['int']]);
const SYNC_VOLUME_FULLSYNC = 1, SYNC_VOLUME_WAIT = 2;
// The resource `key` of the file at `path` as { value } or { error }.
function resource(path, key) {
  const value = Ref(), error = $();
  return $.NSURL.fileURLWithPath(path).getResourceValueForKeyError(value, key, error)
    ? { value: ObjC.unwrap(value[0]) }
    : { error: error };
}
function readOnly(point) {
  return resource(point, $.NSURLVolumeIsReadOnlyKey).value === true;
}
// False only when `point` is known to hold no volume: it is gone, or an ordinary directory.
function mounted(point) {
  const root = resource(point, $.NSURLIsVolumeKey);
  return 'value' in root ? root.value === true : root.error.code !== $.NSFileReadNoSuchFileError;
}
function run(argv) {
  let status = 0;
  for (const volume of JSON.parse(argv[0])['storage-system-information'].filesystem) {
    const point = volume['mounted-on'];
    if (readOnly(point)) {
      continue;
    }
    const error = $.sync_volume_np(point, SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT);
    if (error !== 0 && mounted(point)) {
      console.log('cannot flush ' + point + ': ' + $.strerror(error));
      status = 1;
    }
  }
  $.exit(status);
}
"#;

/// A macOS guest installed from an IPSW, reached as `user` over SSH.
pub(crate) struct MacosGuest;

impl MacosGuest {
    /// The guest's [`Shutdown::Command`].
    pub(crate) fn shutdown_command() -> Command {
        Command {
            run_as: RunAs::Elevated,
            ..Command::new(["shutdown", "-h", "now"])
        }
    }
}

impl GuestOs for MacosGuest {
    /// From inside: the power button (Virtualization.framework's stop request) only opens loginwindow's Shut Down
    /// dialog, which nothing headless answers.
    fn shutdown(&self) -> Shutdown {
        Shutdown::Command(MacosGuest::shutdown_command())
    }

    fn instance_seed(&self, host: &dyn Host, spec: &SeedSpec) -> Result<SeedMedia> {
        let media = write_seed_archive(host, &seed::seed_files(spec)?, &spec.dir.join(SEED_IMAGE))?;
        Ok(SeedMedia { media })
    }

    /// A UUID that `kern.bootsessionuuid` draws anew at every boot.
    fn boot_id_command(&self) -> Command {
        Command::new(["sysctl", "-n", "kern.bootsessionuuid"])
    }

    /// Every local file system that can take writes.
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
        posix::wrap(cmd, LINE_LIMIT)
    }

    fn sftp_path(&self, guest_path: &str, home: &str) -> String {
        posix::sftp_path(guest_path, home)
    }

    fn user_path(&self, sftp_path: &str) -> String {
        posix::user_path(sftp_path)
    }

    fn semantics_version(&self) -> u32 {
        posix::SEMANTICS_VERSION
    }

    fn device_profile(&self, _arch: Arch) -> DeviceProfile {
        DeviceProfile {
            disk: DiskBus::Virtio,
            net: NetModel::Virtio,
            video: Video::None,
            serial: SerialPort::Uart,
            no_reboot: false,
        }
    }

    /// The seed daemon writes the host key last, so once sshd answers its report is there to read.
    fn wait_ready(&self, ssh: &SshSession) -> Result<Readiness> {
        ready::readiness(&ssh.exec_collect(ready::SEED_STATUS)?)
    }

    fn shell_argv(&self, shell: Option<Shell>, script: &str) -> Result<Vec<String>> {
        posix::shell_argv("macOS", shell, script)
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

    fn extract_command(&self, destination: &str, archive: &str) -> Result<Command> {
        Ok(posix::extract_command(destination, archive))
    }

    fn copy_scratch_dir(&self) -> &'static str {
        "/tmp"
    }
}
