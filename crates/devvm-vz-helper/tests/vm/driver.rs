//! Drives the helper binary as devvm does: argv, the control socket, and the VM processes it leaves on the host.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use devvm_vz_helper::protocol::{Event, Request};

/// The pause between two checks of a condition that has no event to wait on. It paces a wait; it never ends one.
pub const PACE: Duration = Duration::from_millis(200);

/// A VM's directory, as devvm makes one: the files the helper reads, the control socket and the serial log.
pub struct Bundle {
    pub dir: PathBuf,
}

impl Bundle {
    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.img")
    }

    pub fn control(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    pub fn serial_log(&self) -> PathBuf {
        self.dir.join("serial.log")
    }
}

/// A running helper and its control connection. Dropping it kills the helper and waits for its VM to end.
pub struct Helper {
    child: Child,
    disk: PathBuf,
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Helper {
    /// Starts the helper `binary` on `bundle` with 4 CPUs and 8 GiB, and `extra` arguments, and connects to it.
    pub fn spawn(binary: &Path, bundle: &Bundle, extra: &[&str]) -> Helper {
        let mut child = Command::new(binary)
            .arg("--control")
            .arg(bundle.control())
            .arg("--bundle")
            .arg(&bundle.dir)
            .args(["--cpus", "4", "--memory", "8192"])
            .arg("--serial-log")
            .arg(bundle.serial_log())
            .args(extra)
            .stdin(Stdio::null())
            .spawn()
            .expect("the helper starts");
        // The helper listens before it reads the bundle; until then the socket does not exist. Its exit ends the wait.
        let stream = loop {
            match UnixStream::connect(bundle.control()) {
                Ok(stream) => break stream,
                Err(_) => {
                    if let Some(status) = child.try_wait().unwrap() {
                        panic!(
                            "the helper exited ({status}) before it listened on {}",
                            bundle.control().display()
                        );
                    }
                    std::thread::sleep(PACE);
                }
            }
        };
        Helper {
            child,
            disk: bundle.disk(),
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, request: &Request) {
        self.try_send(request).unwrap();
    }

    /// Sends `request`; fails once the helper has closed the connection.
    pub fn try_send(&mut self, request: &Request) -> std::io::Result<()> {
        let mut line = serde_json::to_string(request).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes())
    }

    /// The next event. `bound` is the failure bound of the external event awaited, named by `awaiting`.
    pub fn next(&mut self, bound: Duration, awaiting: &str) -> Event {
        self.reader.get_ref().set_read_timeout(Some(bound)).unwrap();
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => {
                let status = self.child.wait().unwrap();
                panic!("the helper ended ({status}) while {awaiting}")
            }
            Ok(_) => serde_json::from_str(&line).unwrap_or_else(|e| panic!("not an event: {line:?}: {e}")),
            Err(e) => panic!("no event within {bound:?} while {awaiting}: {e}"),
        }
    }

    /// Waits for the helper's exit, which follows its last event.
    pub fn exit(&mut self) -> ExitStatus {
        self.child.wait().unwrap()
    }

    /// Kills the helper process (SIGKILL) and waits for its exit. Its VM is not asked to stop.
    pub fn kill_process(&mut self) -> ExitStatus {
        self.child.kill().unwrap();
        self.child.wait().unwrap()
    }
}

impl Drop for Helper {
    /// The VM runs in a process of the framework's, which holds the disk until the VM has ended.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let start = Instant::now();
        while !holders(&self.disk).is_empty() {
            if start.elapsed() > VM_END_BOUND {
                // A panic here would abort an unwinding test; the next test refuses, naming the process.
                eprintln!("the VM of {} did not end within {VM_END_BOUND:?}", self.disk.display());
                return;
            }
            std::thread::sleep(PACE);
        }
    }
}

/// The failure bound of a VM's end once its helper has gone.
pub const VM_END_BOUND: Duration = Duration::from_secs(5 * 60);

/// A copy of the helper as built for the tests, signed as a release is (`release/sign.sh`): Virtualization.framework
/// runs VMs only for a process with its entitlement.
pub struct Signed {
    _dir: tempfile::TempDir,
    pub binary: PathBuf,
}

pub fn sign() -> Result<Signed, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let binary = dir.path().join("devvm-vz-helper");
    std::fs::copy(env!("CARGO_BIN_EXE_devvm-vz-helper"), &binary).map_err(|e| e.to_string())?;
    let status = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("release/sign.sh"))
        .arg(&binary)
        .status()
        .map_err(|e| format!("cannot run sign.sh: {e}"))?;
    if !status.success() {
        return Err(format!("sign.sh {}: {status}", binary.display()));
    }
    Ok(Signed { _dir: dir, binary })
}

/// The processes Virtualization.framework runs the host's macOS VMs in, as `<pid> <command>` lines. Every VM, of any
/// guest, runs in a process of the same command; one of a macOS guest holds a lock file in an `AVPLocks` directory
/// (Apple Virtual Platform, the macOS guests' machine). A process whose files cannot be listed (another user's) is
/// counted.
pub fn macos_vm_processes() -> Vec<String> {
    let output = Command::new("pgrep")
        .args(["-lf", "com.apple.Virtualization.VirtualMachine"])
        .output()
        .expect("pgrep runs");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|line| {
            let pid = line.split_once(' ').map_or(*line, |(pid, _)| pid);
            let files = Command::new("lsof")
                .args(["-a", "-p", pid, "-Fn"])
                .output()
                .expect("lsof runs");
            let files = String::from_utf8_lossy(&files.stdout);
            files.is_empty()
                || files
                    .lines()
                    .any(|line| line.starts_with('n') && line.contains("/AVPLocks/"))
        })
        .map(str::to_owned)
        .collect()
}

/// The processes that hold `file` open.
pub fn holders(file: &Path) -> Vec<u32> {
    let output = Command::new("lsof").arg("-t").arg(file).output().expect("lsof runs");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

/// Waits until `done` holds; `bound` is the failure bound of the external event awaited, named by `awaiting`.
pub fn wait_for(bound: Duration, awaiting: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < bound, "not done within {bound:?}: {awaiting}");
        std::thread::sleep(PACE);
    }
}

/// The output of `command` run in the guest over SSH through the relay on `port`, as `user` with `password`, once the
/// guest answers. `bound` is the failure bound of the guest's boot.
pub fn ssh_when_up(port: u16, password: &str, command: &str, bound: Duration) -> String {
    let askpass = tempfile::Builder::new().suffix(".sh").tempfile().unwrap();
    std::fs::write(askpass.path(), format!("#!/bin/sh\necho '{password}'\n")).unwrap();
    std::fs::set_permissions(askpass.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let askpass = askpass.into_temp_path();
    let start = Instant::now();
    loop {
        let output = Command::new("ssh")
            .args(["-p", &port.to_string()])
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
            .env("SSH_ASKPASS", &*askpass)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .stdin(Stdio::null())
            .output()
            .expect("ssh runs");
        if output.status.success() {
            return String::from_utf8(output.stdout).unwrap();
        }
        assert!(
            start.elapsed() < bound,
            "the guest did not answer SSH on port {port} within {bound:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::thread::sleep(PACE);
    }
}
