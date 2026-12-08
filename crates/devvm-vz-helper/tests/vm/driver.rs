//! Drives the helper binary as devvm does: argv, the control socket, and the VM processes it leaves on the host.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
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

/// A running helper and its control connection. Dropping it kills the helper.
pub struct Helper {
    child: Child,
    /// Its entry in `HELPER_SPANS`.
    span: usize,
    events: EventReader,
    writer: UnixStream,
}

impl Helper {
    /// Starts the helper `binary` on `bundle` with 4 CPUs and 8 GiB, and `extra` arguments, and connects to it.
    pub fn spawn(binary: &Path, bundle: &Bundle, extra: &[&str]) -> Helper {
        let span = {
            let mut spans = HELPER_SPANS.lock().unwrap();
            spans.push(Span {
                after: newest_process_id(),
                before: None,
            });
            spans.len() - 1
        };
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
            span,
            events: EventReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, request: &Request) {
        self.try_send(request, 1).unwrap();
    }

    /// Sends `request` `times` times in one write; fails once the helper has closed the connection.
    pub fn try_send(&mut self, request: &Request, times: usize) -> std::io::Result<()> {
        let mut line = serde_json::to_string(request).unwrap();
        line.push('\n');
        self.send_bytes(line.repeat(times).as_bytes())
    }

    /// Sends `bytes` as they are, in one write; fails once the helper has closed the connection.
    pub fn send_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(bytes)
    }

    /// The next event. `bound` is the failure bound of the external event awaited, named by `awaiting`.
    pub fn next(&mut self, bound: Duration, awaiting: &str) -> Event {
        self.events.next(bound, awaiting).unwrap_or_else(|| {
            let status = self.child.wait().unwrap();
            panic!("the helper ended ({status}) while {awaiting}")
        })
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
    /// Kills the helper and closes its span. Its VM, in a process of the framework's, may outlive it: the next test
    /// waits for that process to end.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        HELPER_SPANS.lock().unwrap()[self.span].before = Some(newest_process_id());
    }
}

/// The processes made while one of this suite's helpers ran, as a span of the kernel's process ids (`p_uniqueid`, given
/// to each new process in increasing order): the VM processes the helper made are in it.
struct Span {
    /// The id of a process made just before the helper.
    after: u64,
    /// The id of a process made just after the helper ended; `None` while it runs.
    before: Option<u64>,
}

static HELPER_SPANS: Mutex<Vec<Span>> = Mutex::new(Vec::new());

/// The kernel's id of a process made now.
fn newest_process_id() -> u64 {
    let mut marker = Command::new("cat").stdin(Stdio::piped()).spawn().expect("cat starts");
    let id = process_id(marker.id()).expect("the id of a process of ours that runs");
    drop(marker.stdin.take());
    marker.wait().unwrap();
    id
}

/// The kernel's id (`p_uniqueid`) of process `pid`, unique for the host's uptime; `None` once it has exited.
fn process_id(pid: u32) -> Option<u64> {
    /// `struct proc_uniqidentifierinfo` of `<sys/proc_info.h>`.
    #[repr(C)]
    struct UniqueIdInfo {
        uuid: [u8; 16],
        unique_id: u64,
        parent_unique_id: u64,
        id_version: i32,
        reserved: [u32; 1],
        reserved_more: [u64; 2],
    }
    /// `PROC_PIDUNIQIDENTIFIERINFO` of `<sys/proc_info.h>`.
    const UNIQUE_ID_INFO: libc::c_int = 17;
    let mut info = std::mem::MaybeUninit::<UniqueIdInfo>::zeroed();
    let size = std::mem::size_of::<UniqueIdInfo>() as libc::c_int;
    // SAFETY: a buffer of `size` bytes for the flavour's struct, which outlives the call.
    let written = unsafe { libc::proc_pidinfo(pid as libc::c_int, UNIQUE_ID_INFO, 0, info.as_mut_ptr().cast(), size) };
    // SAFETY: the kernel filled the whole struct.
    (written == size).then(|| unsafe { info.assume_init() }.unique_id)
}

/// Whether one of this suite's helpers made process `pid`: it was made while the helper ran. Another program's VM made
/// in such a span is taken for the suite's, and waited for.
fn made_by_a_helper(pid: u32) -> bool {
    let Some(id) = process_id(pid) else {
        return false;
    };
    HELPER_SPANS
        .lock()
        .unwrap()
        .iter()
        .any(|span| span.after < id && span.before.is_none_or(|before| id < before))
}

/// The events of a control connection, read on a thread of their own. A timed read would need a read timeout, and
/// macOS refuses to set one (`EINVAL`) on a socket whose peer has closed, though lines are still buffered in it.
pub struct EventReader(Receiver<std::io::Result<String>>);

impl EventReader {
    pub fn new(stream: UnixStream) -> EventReader {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        EventReader(receiver)
    }

    /// The next event; `None` once the helper has closed the connection. `bound` is the failure bound of the external
    /// event awaited, named by `awaiting`.
    pub fn next(&self, bound: Duration, awaiting: &str) -> Option<Event> {
        match self.0.recv_timeout(bound) {
            Ok(Ok(line)) => Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not an event: {line:?}: {e}"))),
            Ok(Err(e)) => panic!("cannot read an event while {awaiting}: {e}"),
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => panic!("no event within {bound:?} while {awaiting}"),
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
/// (Apple Virtual Platform, the macOS guests' machine). A process whose files cannot be listed is counted if it still
/// runs (another user's), and not if it has exited.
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
            if files.is_empty() {
                return runs(pid);
            }
            files
                .lines()
                .any(|line| line.starts_with('n') && line.contains("/AVPLocks/"))
        })
        .map(str::to_owned)
        .collect()
}

/// Whether process `pid` exists, whoever's it is.
pub fn runs(pid: &str) -> bool {
    Command::new("ps")
        .args(["-p", pid])
        .stdout(Stdio::null())
        .status()
        .expect("ps runs")
        .success()
}

/// Waits, re-checking with no bound, until no macOS VM that this suite's helpers made runs on the host, and says once
/// what it waits for. Another program's macOS VM is refused at once, by name.
pub fn wait_for_our_macos_vms() -> Result<(), String> {
    let mut said = false;
    loop {
        let (ours, theirs): (Vec<String>, Vec<String>) = macos_vm_processes().into_iter().partition(|line| {
            let pid = line.split_once(' ').map_or(line.as_str(), |(pid, _)| pid);
            made_by_a_helper(pid.parse().unwrap())
        });
        if !theirs.is_empty() {
            return Err(format!(
                "macOS VMs that are not this suite's are running on the host; stop them first: {}",
                theirs.join("; ")
            ));
        }
        if ours.is_empty() {
            return Ok(());
        }
        if !said {
            eprintln!(
                "waiting for these macOS VMs of earlier tests to end: {}",
                ours.join("; ")
            );
            said = true;
        }
        std::thread::sleep(PACE);
    }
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
