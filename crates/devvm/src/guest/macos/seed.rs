//! The per-instance seed of a macOS guest: the files a boot daemon reads from the seed archive's disk and applies, and
//! the daemon itself, which the base build installs.

use secrecy::ExposeSecret;

use crate::Result;
use crate::guest::{SeedSpec, terminated};
use crate::media::SeedFile;

#[cfg(test)]
#[path = "seed_tests.rs"]
mod seed_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "seed_host_tests.rs"]
mod seed_host_tests;

/// The script that applies the seed at every boot, run as root.
pub(crate) const APPLY_SCRIPT: &str = include_str!("seed-apply.sh");
/// Where the base build installs [`APPLY_SCRIPT`].
pub(crate) const APPLY_SCRIPT_PATH: &str = "/usr/local/libexec/devvm/seed-apply.sh";
/// The launchd daemon that runs [`APPLY_SCRIPT`] at every boot.
pub(crate) const DAEMON: &str = include_str!("seed-daemon.plist");
/// Where the base build installs [`DAEMON`].
pub(crate) const DAEMON_PATH: &str = "/Library/LaunchDaemons/devvm.seed.plist";
/// The sshd configuration the base build installs: the instance's host key is sshd's only one, in a directory macOS
/// empties at boot, so sshd answers no connection of a new boot before the daemon has written this instance's key.
/// Logins take only the instance's keys: the build logs in with a password.
pub(crate) const SSHD_CONFIG: &str = "\
HostKey /var/run/devvm/ssh_host_ed25519_key
PasswordAuthentication no
KbdInteractiveAuthentication no
";
/// Where the base build installs [`SSHD_CONFIG`]; sshd reads `sshd_config.d` before its defaults.
pub(crate) const SSHD_CONFIG_PATH: &str = "/etc/ssh/sshd_config.d/000-devvm.conf";
/// Where [`APPLY_SCRIPT`] writes the host key pair.
pub(crate) const HOST_KEY_DIR: &str = "/var/run/devvm";
/// The daemon's report of this boot: `applied`, or one line per part that failed.
pub(crate) const STATUS_FILE: &str = "/var/run/devvm/seed-status";

/// `authorized_keys`, the host key pair and `hostname` for `spec`. A pure function of `spec`: the daemon applies them at
/// every boot, so a stopped instance presents the same host key when it starts again.
pub(super) fn seed_files(spec: &SeedSpec) -> Result<Vec<SeedFile>> {
    spec.keys.require_present()?;
    let file = |name: &str, text: &str| SeedFile {
        name: name.to_owned(),
        bytes: terminated(text).into_bytes(),
    };
    Ok(vec![
        file("authorized_keys", &spec.keys.client_public),
        file("ssh_host_ed25519_key", spec.keys.host_private.expose_secret()),
        file("ssh_host_ed25519_key.pub", &spec.keys.host_public),
        file("hostname", &spec.hostname),
    ])
}
