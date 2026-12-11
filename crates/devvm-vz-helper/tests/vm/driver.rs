//! Drives the helper binary as devvm does: argv, the control socket, and the VM processes it leaves on the host.

use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clap::Parser;
use devvm_vz_helper::args::{Args, Mode};
use devvm_vz_helper::protocol::{Event, Request};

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

    pub fn aux(&self) -> PathBuf {
        self.dir.join("aux.img")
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
}

/// A running helper and its control connection. Dropping it kills the helper and records its VM's disks for
/// [`wait_for_earlier_vms`].
pub struct Helper {
    child: Child,
    stream: UnixStream,
    /// The connection's events, read from the first [`Helper::next`] on.
    events: Option<EventReader>,
    /// Copies the helper's stderr to the test's as it comes, and keeps it; `None` once taken, or if it went elsewhere.
    stderr: Option<JoinHandle<String>>,
    disks: Disks,
}

impl Helper {
    /// Starts the helper `binary` on `bundle` with 4 CPUs and 8 GiB in `mode` (`install ...` or `run ...`), and
    /// connects to it.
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
        ];
        argv.extend(mode.iter().map(OsString::from));
        let mut disks = Disks::of(bundle, &Args::parse_from(&argv));
        disks.open_new().unwrap();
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
            disks,
        }
    }

    pub fn send(&mut self, request: &Request) {
        self.send_all(&[request]);
    }

    /// Sends `requests` in one write.
    pub fn send_all(&mut self, requests: &[&Request]) {
        self.give_disks(requests);
        self.send_bytes(&lines(requests)).unwrap();
    }

    /// Sends `request` `times` times in one write; fails once the helper has closed the connection.
    pub fn try_send(&mut self, request: &Request, times: usize) -> std::io::Result<()> {
        self.give_disks(&[request]);
        self.send_bytes(&lines(&[request]).repeat(times))
    }

    /// Records the disks `requests` give the VM.
    fn give_disks(&mut self, requests: &[&Request]) {
        for request in requests {
            if let Request::AttachUsb { disk } = request {
                self.disks.given.push(disk.clone());
            }
        }
        self.disks.open_new().unwrap();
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
        let stream = &self.stream;
        let events = self
            .events
            .get_or_insert_with(|| EventReader::new(stream.try_clone().unwrap()));
        let event = events.next(bound, awaiting);
        // An install makes `aux.img` before its first event.
        self.disks.open_new().unwrap();
        event.unwrap_or_else(|| {
            let status = self.exit();
            panic!("the helper ended ({status}) while {awaiting}")
        })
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

    /// Waits, with no bound, until no process holds a disk of this helper's VM locked, as devvm does before it uses one
    /// again.
    pub fn wait_until_released(&self) -> Result<(), String> {
        wait_for_locks(&self.disks.opened)
    }

    /// This helper's VM's disks, opened again, for a wait on a thread of its own.
    pub fn disks(&self) -> Vec<(PathBuf, File)> {
        self.disks
            .opened
            .iter()
            .map(|(path, file)| (path.clone(), file.try_clone().unwrap()))
            .collect()
    }
}

impl Drop for Helper {
    /// Kills the helper. Its VM, in a process of the framework's, may outlive it: the next test waits for that process to
    /// let go of the VM's disks.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
        if let Err(e) = self.disks.open_new() {
            eprintln!("{e}");
        }
        used_disks().append(&mut self.disks.opened);
    }
}

/// The disks a helper's VM was given: the bundle's `disk.img` and `aux.img`, each `--disk` and each USB disk, the set
/// the protocol's lock contract names. Each is opened once it exists, so that one removed later, with its test or by a
/// failed install, is still waited for; one removed before it was seen is not, as devvm cannot wait for it either.
struct Disks {
    /// Given and not yet seen.
    given: Vec<PathBuf>,
    opened: Vec<(PathBuf, File)>,
}

impl Disks {
    /// The disks a helper on `bundle` with the command line `args` gives its VM.
    fn of(bundle: &Bundle, args: &Args) -> Disks {
        let mut given = vec![bundle.disk(), bundle.aux()];
        match &args.mode {
            Mode::Install(_) => {}
            Mode::Run(run) => given.extend(run.disks.iter().map(|disk| disk.path.clone())),
        }
        Disks {
            given,
            opened: Vec::new(),
        }
    }

    /// Opens each given disk that exists now; one that cannot be opened stays given.
    fn open_new(&mut self) -> Result<(), String> {
        let (opened, mut failed) = (&mut self.opened, Ok(()));
        self.given.retain(|path| match File::open(path) {
            Ok(file) => {
                opened.push((path.clone(), file));
                false
            }
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    failed = Err(format!("cannot open {}: {e}", path.display()));
                }
                true
            }
        });
        failed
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

/// Whether the framework's VM process `pid` runs a macOS guest. Every VM, of any guest, runs in a process of the same
/// command; one of a macOS guest holds a lock file in an `AVPLocks` directory (Apple Virtual Platform, the macOS
/// guests' machine) once it is well into its start. A process whose files cannot be listed is counted if it still runs
/// (another user's), and not if it has exited.
fn runs_macos(pid: u32) -> bool {
    let files = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-Fn"])
        .output()
        .expect("lsof runs");
    let files = String::from_utf8_lossy(&files.stdout);
    if files.is_empty() {
        return runs(pid);
    }
    files
        .lines()
        .any(|line| line.starts_with('n') && line.contains("/AVPLocks/"))
}

/// The processes Virtualization.framework runs the host's VMs in, of any guest, as `<pid> <command>` lines.
fn vm_processes() -> Vec<String> {
    let output = Command::new("pgrep")
        .args(["-lf", "com.apple.Virtualization.VirtualMachine"])
        .output()
        .expect("pgrep runs");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The pid of a `<pid> <command>` line.
fn pid_of(line: &str) -> u32 {
    line.split_once(' ').map_or(line, |(pid, _)| pid).parse().unwrap()
}

/// Whether process `pid` exists, whoever's it is.
fn runs(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(Stdio::null())
        .status()
        .expect("ps runs")
        .success()
}

/// The disks of the VMs of this suite's helpers, opened, that no wait has found released yet.
static USED_DISKS: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

fn used_disks() -> MutexGuard<'static, Vec<(PathBuf, File)>> {
    USED_DISKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits, with no bound, until the VMs of earlier tests have let go of their disks, as devvm does before it uses one
/// again.
pub fn wait_for_earlier_vms() -> Result<(), String> {
    wait_for_locks(&std::mem::take(&mut *used_disks()))
}

/// Takes and releases an exclusive lock on each of `disks`, waiting with no bound while another process holds one, and
/// says once per disk what it waits for.
pub fn wait_for_locks(disks: &[(PathBuf, File)]) -> Result<(), String> {
    for (path, file) in disks {
        let cannot = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                eprintln!("waiting for a VM to let go of {}", path.display());
                loop {
                    match file.lock() {
                        Ok(()) => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(e) => return Err(cannot(e)),
                    }
                }
            }
            Err(TryLockError::Error(e)) => return Err(cannot(e)),
        }
        // Every open of the file this one was cloned from, or into, shares the lock: release it explicitly.
        file.unlock().map_err(cannot)?;
    }
    Ok(())
}

/// Refuses another program's macOS VM, which counts toward the host's limit of two, by name; a VM of another guest is
/// left alone. Only before this suite's first VM: after it, a VM process of this suite's that has let go of its disks
/// and not yet ended looks the same.
pub fn refuse_other_macos_vms() -> Result<(), String> {
    let theirs: Vec<String> = vm_processes()
        .into_iter()
        .filter(|line| runs_macos(pid_of(line)))
        .collect();
    if theirs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "macOS VMs of other programs are running on the host; stop them first: {}",
            theirs.join("; ")
        ))
    }
}

/// Waits until `done` holds; `bound` is the failure bound of the external event awaited, named by `awaiting`.
pub fn wait_for(bound: Duration, awaiting: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < bound, "not done within {bound:?}: {awaiting}");
        std::thread::sleep(PACE);
    }
}
