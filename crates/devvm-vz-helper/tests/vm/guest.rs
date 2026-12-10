//! A macOS guest, reached over SSH through the helper's relay.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::macos::driver::PACE;

/// A guest reached over SSH through the relay on `port`, as `user` with `password`.
pub struct Guest {
    port: u16,
    password: String,
    askpass: tempfile::TempPath,
}

impl Guest {
    pub fn new(port: u16, password: &str) -> Guest {
        let askpass = tempfile::Builder::new().suffix(".sh").tempfile().unwrap();
        std::fs::write(askpass.path(), format!("#!/bin/sh\necho '{password}'\n")).unwrap();
        std::fs::set_permissions(askpass.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        Guest {
            port,
            password: password.to_owned(),
            askpass: askpass.into_temp_path(),
        }
    }

    /// Runs `command` in the guest once.
    pub fn run(&self, command: &str) -> Output {
        Command::new("ssh")
            .args(["-p", &self.port.to_string()])
            .args([
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "LogLevel=ERROR",
            ])
            .args([
                "-o",
                "PreferredAuthentications=password",
                "-o",
                "PubkeyAuthentication=no",
            ])
            .args(["-o", "NumberOfPasswordPrompts=1", "-o", "ConnectTimeout=10"])
            .arg("user@127.0.0.1")
            .arg(command)
            .env("SSH_ASKPASS", &*self.askpass)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .stdin(Stdio::null())
            .output()
            .expect("ssh runs")
    }

    /// The output of `command` run in the guest, once the guest answers. `bound` is the failure bound of the guest's
    /// boot.
    pub fn when_up(&self, command: &str, bound: Duration) -> String {
        let start = Instant::now();
        loop {
            let output = self.run(command);
            if output.status.success() {
                return String::from_utf8(output.stdout).unwrap();
            }
            assert!(
                start.elapsed() < bound,
                "the guest did not answer SSH on port {} within {bound:?}: {}",
                self.port,
                String::from_utf8_lossy(&output.stderr)
            );
            std::thread::sleep(PACE);
        }
    }

    /// The output of `command` run in the guest, which must succeed.
    pub fn check(&self, command: &str) -> String {
        let output = self.run(command);
        assert!(
            output.status.success(),
            "{command}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// `command`, which holds no single quote, as root, through `sudo` with the user's password.
    pub fn as_root(&self, command: &str) -> String {
        format!("echo '{}' | sudo -S -p '' sh -c '{command}'", self.password)
    }

    /// The guest's whole disks that `diskutil list <filter>` shows, each with its size in bytes.
    pub fn disks(&self, filter: &str) -> Vec<(String, u64)> {
        let listing = self.check(&format!(
            "for d in $(diskutil list {filter} | awk '/^\\/dev\\/disk/ {{print $1}}'); do \
             printf '%s %s\\n' \"$d\" \"$(diskutil info -plist \"$d\" | plutil -extract TotalSize raw -)\"; done"
        ));
        listing
            .lines()
            .map(|line| {
                let (disk, size) = line
                    .split_once(' ')
                    .unwrap_or_else(|| panic!("not `<disk> <size>`: {line:?}"));
                (
                    disk.to_owned(),
                    size.parse().unwrap_or_else(|e| panic!("{line:?}: {e}")),
                )
            })
            .collect()
    }
}
