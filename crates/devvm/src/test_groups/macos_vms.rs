//! The macOS VMs on the host, for the suites that boot them: devvm's VZ suite and the helper's own (which includes this
//! file by `#[path]`). macOS allows two running macOS VMs, so a suite refuses other programs' and waits for its own
//! earlier VMs to let go of their disks before it starts more.

use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::PathBuf;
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

/// Adds the opened `disks` of a VM that has ended or is ending to those [`wait_for_earlier_vms`] waits for.
pub fn record_used(disks: &mut Vec<(PathBuf, File)>) {
    used_disks().append(disks);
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
