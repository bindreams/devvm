//! Drives the helper binary as devvm does: argv, the control socket, and the VM processes it leaves on the host.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

    /// Waits, with no bound, until no process holds `disk.img` or `aux.img` locked, as devvm does before it uses a
    /// bundle again. The VM's process holds an exclusive lock on each while it uses them, and may outlive its helper.
    pub fn wait_until_released(&self) -> Result<(), String> {
        for path in [self.disk(), self.aux()] {
            let file = File::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            loop {
                match file.lock() {
                    Ok(()) => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(format!("cannot lock {}: {e}", path.display())),
                }
            }
        }
        Ok(())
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
    stream: UnixStream,
    /// The connection's events, read from the first [`Helper::next`] on.
    events: Option<EventReader>,
    /// Dropped after the helper is killed.
    span: SpanGuard,
}

impl Helper {
    /// Starts the helper `binary` on `bundle` with 4 CPUs and 8 GiB in `mode` (`install ...` or `run ...`), and
    /// connects to it.
    pub fn spawn(binary: &Path, bundle: &Bundle, mode: &[&str]) -> Helper {
        let span = SpanGuard::open();
        let mut child = Command::new(binary)
            .arg("--control")
            .arg(bundle.control())
            .arg("--bundle")
            .arg(&bundle.dir)
            .args(["--cpus", "4", "--memory", "8192"])
            .arg("--serial-log")
            .arg(bundle.serial_log())
            .args(mode)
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
            stream,
            events: None,
            span,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, request: &Request) {
        self.send_bytes(&lines(&[request])).unwrap();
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

    /// The next event. `bound` is the failure bound of the external event awaited, named by `awaiting`.
    pub fn next(&mut self, bound: Duration, awaiting: &str) -> Event {
        let stream = &self.stream;
        let events = self
            .events
            .get_or_insert_with(|| EventReader::new(stream.try_clone().unwrap()));
        events.next(bound, awaiting).unwrap_or_else(|| {
            let status = self.child.wait().unwrap();
            panic!("the helper ended ({status}) while {awaiting}")
        })
    }

    /// Waits for the helper's exit, which follows its last event.
    pub fn exit(&mut self) -> ExitStatus {
        self.child.wait().unwrap()
    }

    /// The framework's VM processes, of any guest, made while this helper ran. A VM's process holds no `AVPLocks` file
    /// until the VM is well into its start (measured), so none is left out for that.
    pub fn vm_processes(&self) -> Vec<Process> {
        let running: Vec<u32> = vm_processes().iter().map(|line| pid_of(line)).collect();
        let spans = spans();
        let span = &spans[self.span.0];
        running
            .into_iter()
            .filter_map(|pid| {
                let id = process_id(pid)?;
                span.holds(id).then_some(Process { pid, id })
            })
            .collect()
    }

    /// Kills the helper process (SIGKILL) and waits for its exit. Its VM is not asked to stop.
    pub fn kill_process(&mut self) -> ExitStatus {
        self.child.kill().unwrap();
        self.child.wait().unwrap()
    }
}

impl Drop for Helper {
    /// Kills the helper. Its VM, in a process of the framework's, may outlive it: the next test waits for that process to
    /// end.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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

/// The processes made while one of this suite's helpers ran, as a span of the kernel's process ids (`p_uniqueid`, given
/// to each new process in increasing order): the VM processes the helper made are in it.
struct Span {
    /// The id of a process made just before the helper.
    after: u64,
    /// The id of a process made just after the helper ended; `None` while it runs.
    before: Option<u64>,
}

impl Span {
    fn holds(&self, id: u64) -> bool {
        self.after < id && self.before.is_none_or(|before| id < before)
    }
}

static HELPER_SPANS: Mutex<Vec<Span>> = Mutex::new(Vec::new());

fn spans() -> MutexGuard<'static, Vec<Span>> {
    HELPER_SPANS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A helper's span, opened before the helper starts and closed when dropped, on every way a test ends.
struct SpanGuard(usize);

impl SpanGuard {
    fn open() -> SpanGuard {
        let after = newest_process_id().unwrap();
        let mut spans = spans();
        spans.push(Span { after, before: None });
        SpanGuard(spans.len() - 1)
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        match newest_process_id() {
            Ok(before) => spans()[self.0].before = Some(before),
            Err(e) => eprintln!("a helper's span stays open: {e}"),
        }
    }
}

/// The kernel's id of a process made now.
fn newest_process_id() -> Result<u64, String> {
    let mut marker = Command::new("cat")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start cat: {e}"))?;
    let id = process_id(marker.id());
    drop(marker.stdin.take());
    marker.wait().map_err(|e| format!("cannot wait for cat: {e}"))?;
    id.ok_or_else(|| "cannot read the id of a running cat".to_owned())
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

/// A process, told apart from a later one given the same pid.
pub struct Process {
    pid: u32,
    /// Its `p_uniqueid`.
    id: u64,
}

impl Process {
    pub fn ended(&self) -> bool {
        process_id(self.pid) != Some(self.id)
    }
}

/// Who made a process.
#[derive(PartialEq, Eq)]
enum Maker {
    /// One of this suite's helpers: it was made while the helper ran. Another program's process made in such a span is
    /// taken for the suite's.
    Suite,
    Other,
    /// The process has exited.
    Gone,
}

fn maker(pid: u32) -> Maker {
    match process_id(pid) {
        Some(id) => {
            let ours = spans().iter().any(|span| span.holds(id));
            if ours { Maker::Suite } else { Maker::Other }
        }
        // Another user's process, whose id this user cannot read.
        None if runs(pid) => Maker::Other,
        None => Maker::Gone,
    }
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

/// The processes Virtualization.framework runs the host's macOS VMs in, as `<pid> <command>` lines. Every VM, of any
/// guest, runs in a process of the same command; one of a macOS guest holds a lock file in an `AVPLocks` directory
/// (Apple Virtual Platform, the macOS guests' machine). A process whose files cannot be listed is counted if it still
/// runs (another user's), and not if it has exited.
pub fn macos_vm_processes() -> Vec<String> {
    vm_processes()
        .into_iter()
        .filter(|line| {
            let pid = pid_of(line);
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
        })
        .collect()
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
pub fn runs(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string()])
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
        let (mut ours, mut theirs) = (Vec::new(), Vec::new());
        for line in macos_vm_processes() {
            match maker(pid_of(&line)) {
                Maker::Suite => ours.push(line),
                Maker::Other => theirs.push(line),
                Maker::Gone => {}
            }
        }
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

/// The macOS VM processes this suite's helpers made that hold `file` open.
pub fn our_macos_vms_holding(file: &Path) -> Vec<u32> {
    let holding = holders(file);
    macos_vm_processes()
        .iter()
        .map(|line| pid_of(line))
        .filter(|pid| holding.contains(pid) && maker(*pid) == Maker::Suite)
        .collect()
}

/// Kills process `pid` (SIGKILL); one that has already exited is not an error.
pub fn kill(pid: u32) {
    // SAFETY: a plain signal to a pid.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } != 0 {
        let error = std::io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH), "kill {pid}: {error}");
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
