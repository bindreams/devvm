//! The macOS VMs on the host, for the suites that boot them: devvm's VZ suite and the helper's own (which includes this
//! file by `#[path]`). macOS allows two running macOS VMs, so a suite refuses other programs' and waits for its own
//! earlier VMs to end before it starts more: a VM's helper and its VM process hold the VM's serial log locked until
//! each exits (the helper's protocol).

use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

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
pub fn vm_processes() -> Vec<String> {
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
pub fn pid_of(line: &str) -> u32 {
    line.split_once(' ').map_or(line, |(pid, _)| pid).parse().unwrap()
}

/// Whether process `pid` has `file` open. Told by the file's inode: `lsof` escapes the bytes of a name it does not print.
#[allow(dead_code, reason = "only the helper's VM tests read it")]
pub fn has_open(pid: u32, file: &Path) -> bool {
    let inode = format!("i{}", std::fs::metadata(file).unwrap().ino());
    let files = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-Fi"])
        .output()
        .expect("lsof runs");
    String::from_utf8_lossy(&files.stdout).lines().any(|line| line == inode)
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

/// The serial logs of the VMs of this suite's helpers, opened, that no wait has found released yet.
static USED_LOGS: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

fn used_logs() -> MutexGuard<'static, Vec<(PathBuf, File)>> {
    USED_LOGS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Adds the opened serial `logs` of VMs that have ended or are ending to those [`wait_for_earlier_vms`] waits for.
pub fn record_used(logs: &mut Vec<(PathBuf, File)>) {
    used_logs().append(logs);
}

/// Opens the serial log at `path` for a wait on its VM, creating it if the helper has not yet.
pub fn open_serial_log(path: &Path) -> (PathBuf, File) {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap_or_else(|e| panic!("cannot open {}: {e}", path.display()));
    (path.to_path_buf(), file)
}

/// Waits, with no bound, until the VMs of earlier tests have ended, as devvm does before it counts a VM as ended.
pub fn wait_for_earlier_vms() -> Result<(), String> {
    wait_for_locks(&std::mem::take(&mut *used_logs()))
}

/// Takes and releases an exclusive lock on each of the serial `logs`, waiting with no bound while another process holds
/// one, and says once per log what it waits for.
pub fn wait_for_locks(logs: &[(PathBuf, File)]) -> Result<(), String> {
    for (path, file) in logs {
        let cannot = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                eprintln!("waiting for the VM that writes {} to end", path.display());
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
        // The file may stay open with the caller, and a helper waits while another process holds its serial log locked.
        file.unlock().map_err(cannot)?;
    }
    Ok(())
}

/// Refuses another program's macOS VM, which counts toward the host's limit of two, by name; a VM of another guest is
/// left alone. Only before this suite's first VM: after it, a VM process of this suite's that is ending looks the same.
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
