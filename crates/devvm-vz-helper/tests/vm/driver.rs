//! Drives the helper binary as devvm does: argv, the control socket, and the VM processes it leaves on the host.

use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use devvm_vz_helper::protocol::{Event, Request};

pub use crate::macos_vms::{
    has_open, open_serial_log, record_used, refuse_other_macos_vms, wait_for_earlier_vms, wait_for_locks,
};

/// The pause between two checks of a condition that has no event to wait on. It paces a wait; it never ends one.
pub const PACE: Duration = Duration::from_millis(200);

/// Names the helper binary the tests run, such as a release's; unset, they run the one this test run built.
const HELPER_VAR: &str = "DEVVM_VZ_HELPER";

/// The helper binary the tests run.
pub fn binary() -> PathBuf {
    std::env::var_os(HELPER_VAR)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_devvm-vz-helper")))
}

/// A VM's directory, as devvm makes one: the files the helper reads, the control socket and the serial log.
pub struct Bundle {
    pub dir: PathBuf,
}

impl Bundle {
    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.img")
    }

    /// Whether a process holds `disk.img` locked: the bundle's VM does while it uses the disk.
    pub fn disk_locked(&self) -> bool {
        let file = File::open(self.disk()).unwrap();
        match file.try_lock() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(e)) => panic!("cannot lock {}: {e}", self.disk().display()),
        }
    }

    pub fn control(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    pub fn serial_log(&self) -> PathBuf {
        self.dir.join("serial.log")
    }

    pub fn ending(&self) -> PathBuf {
        self.dir.join("ending.json")
    }

    /// The event in the `--ending` file of the bundle's last helper, if it left one.
    pub fn ended_with(&self) -> Option<Event> {
        match std::fs::read_to_string(self.ending()) {
            Ok(line) => Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not an event: {line:?}: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("cannot read {}: {e}", self.ending().display()),
        }
    }
}

/// A running helper and its control connection. Dropping it kills the helper and records its VM's serial log for
/// [`wait_for_earlier_vms`].
pub struct Helper {
    child: Child,
    stream: UnixStream,
    /// The connection's events, read from the first [`Helper::next`] on.
    events: Option<EventReader>,
    /// Copies the helper's stderr to the test's as it comes, and keeps it; `None` once taken, or if it went elsewhere.
    stderr: Option<JoinHandle<String>>,
    /// The serial log, opened before the helper starts, for the wait on its lock (see `devvm_vz_helper::protocol`).
    serial_log: (PathBuf, File),
}

impl Helper {
    /// Starts the helper `binary` on `bundle` with 4 CPUs and 8 GiB in `mode` (`install ...` or `run ...`), and
    /// connects to it. The `--ending` file of the bundle's last helper is removed first.
    pub fn spawn(binary: &Path, bundle: &Bundle, mode: &[&str]) -> Helper {
        Helper::spawn_with_stderr(binary, bundle, mode, None)
    }

    /// [`Helper::spawn`], with the helper's stderr going to `stderr`, if given, instead of the test's.
    pub fn spawn_with_stderr(binary: &Path, bundle: &Bundle, mode: &[&str], stderr: Option<Stdio>) -> Helper {
        let mut argv: Vec<OsString> = vec![
            "devvm-vz-helper".into(),
            "--control".into(),
            bundle.control().into(),
            "--bundle".into(),
            bundle.dir.clone().into(),
            "--cpus".into(),
            "4".into(),
            "--memory".into(),
            "8192".into(),
            "--serial-log".into(),
            bundle.serial_log().into(),
            "--ending".into(),
            bundle.ending().into(),
        ];
        argv.extend(mode.iter().map(OsString::from));
        let serial_log = open_serial_log(&bundle.serial_log());
        if bundle.ending().exists() {
            std::fs::remove_file(bundle.ending()).unwrap();
        }
        let mut child = Command::new(binary)
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stderr(stderr.unwrap_or_else(Stdio::piped))
            .spawn()
            .expect("the helper starts");
        let stderr = child.stderr.take().map(tee);
        // The helper listens before it reads the bundle; until then the socket does not exist. Its exit ends the wait.
        let stream = loop {
            match UnixStream::connect(bundle.control()) {
                Ok(stream) => break stream,
                Err(_) => {
                    if let Some(status) = child.try_wait().unwrap() {
                        // Its stderr, copied whole before the test fails.
                        if let Some(stderr) = stderr {
                            let _ = stderr.join();
                        }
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
            stream,
            events: None,
            stderr,
            serial_log,
        }
    }

    pub fn send(&mut self, request: &Request) {
        self.send_all(&[request]);
    }

    /// Sends `requests` in one write.
    pub fn send_all(&mut self, requests: &[&Request]) {
        self.send_bytes(&lines(requests)).unwrap();
    }

    /// Sends `request` `times` times in one write; fails once the helper has closed the connection.
    pub fn try_send(&mut self, request: &Request, times: usize) -> std::io::Result<()> {
        self.send_bytes(&lines(&[request]).repeat(times))
    }

    /// Sends `bytes` as they are, in one write; fails once the helper has closed the connection.
    pub fn send_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(bytes)
    }

    /// Ends the sending side of the control connection.
    pub fn end_sending(&self) {
        self.stream.shutdown(Shutdown::Write).unwrap();
    }

    /// The next event. `bound` is the failure bound of the external event awaited, named by `awaiting`.
    pub fn next(&mut self, bound: Duration, awaiting: &str) -> Event {
        let event = self.events().next(bound, awaiting);
        event.unwrap_or_else(|| {
            let status = self.exit();
            panic!("the helper ended ({status}) while {awaiting}")
        })
    }

    /// The next event if one has arrived, without waiting.
    pub fn arrived(&mut self) -> Option<Event> {
        self.events().arrived()
    }

    fn events(&mut self) -> &EventReader {
        let stream = &self.stream;
        self.events
            .get_or_insert_with(|| EventReader::new(stream.try_clone().unwrap()))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn has_exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Waits for the helper's exit, which follows its last event.
    pub fn exit(&mut self) -> ExitStatus {
        self.child.wait().unwrap()
    }

    /// What the helper wrote to stderr, once it has exited and its stderr has ended.
    pub fn stderr(&mut self) -> String {
        self.stderr
            .take()
            .expect("stderr is taken once, from a helper whose stderr the test reads")
            .join()
            .unwrap()
    }

    /// Kills the helper process (SIGKILL) and waits for its exit. Its VM is not asked to stop.
    pub fn kill_process(&mut self) -> ExitStatus {
        self.child.kill().unwrap();
        self.child.wait().unwrap()
    }

    /// Waits, with no bound, for the end of this helper's VM, as devvm does (see `devvm_vz_helper::protocol`).
    pub fn wait_for_vm_end(&self) -> Result<(), String> {
        wait_for_locks(std::slice::from_ref(&self.serial_log))
    }

    /// The serial log, opened again, for a wait on a thread of its own.
    pub fn serial_log(&self) -> Vec<(PathBuf, File)> {
        let (path, file) = &self.serial_log;
        vec![(path.clone(), file.try_clone().unwrap())]
    }
}

impl Drop for Helper {
    /// Kills the helper. Its VM, in a process of the framework's, may outlive it: the next test waits for that process to
    /// exit.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
        record_used(&mut self.serial_log());
    }
}

/// Copies `from` to the test's stderr line by line, on a thread of its own that ends with `from`; what it copied.
fn tee(from: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut from = BufReader::new(from);
        let (mut copied, mut line) = (String::new(), Vec::new());
        while from.read_until(b'\n', &mut line).unwrap() > 0 {
            let text = String::from_utf8_lossy(&line);
            eprint!("{text}");
            copied.push_str(&text);
            line.clear();
        }
        copied
    })
}

/// `requests` as protocol lines.
fn lines(requests: &[&Request]) -> Vec<u8> {
    let mut lines = Vec::new();
    for request in requests {
        serde_json::to_writer(&mut lines, request).unwrap();
        lines.push(b'\n');
    }
    lines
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

    /// The next event if one has arrived, without waiting; `None` too once the helper has closed the connection.
    pub fn arrived(&self) -> Option<Event> {
        match self.0.try_recv() {
            Ok(Ok(line)) => Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not an event: {line:?}: {e}"))),
            Ok(Err(e)) => panic!("cannot read an event: {e}"),
            Err(_) => None,
        }
    }
}

/// The failure bound of a VM's end once its helper has gone.
pub const VM_END_BOUND: Duration = Duration::from_secs(5 * 60);

/// The helper the VM tests run, signed: Virtualization.framework runs VMs only for a process with its entitlement. One
/// named by `DEVVM_VZ_HELPER` runs as it is; the one this test run built is copied and signed as a release is
/// (`release/sign.sh`).
pub struct Signed {
    _dir: Option<tempfile::TempDir>,
    pub binary: PathBuf,
}

pub fn sign() -> Result<Signed, String> {
    if let Some(binary) = std::env::var_os(HELPER_VAR) {
        return Ok(Signed {
            _dir: None,
            binary: binary.into(),
        });
    }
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
    Ok(Signed {
        _dir: Some(dir),
        binary,
    })
}

/// Waits until `done` holds; `bound` is the failure bound of the external event awaited, named by `awaiting`.
pub fn wait_for(bound: Duration, awaiting: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < bound, "not done within {bound:?}: {awaiting}");
        std::thread::sleep(PACE);
    }
}
