//! The instance's identity: the host key the seed gives it, which survives a stop and a hard reset and differs between
//! instances, the plain `ssh` that the generated configuration lets in, and the user's commands that cannot read it.

use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use super::bounds::BOOT_BOUND;
use super::session::ssh_remote;
use super::{
    PACE, SharedWindowsGuest, WindowsBase, facts, printed, printed_as, shared_windows_guest, user_facts, windows_base,
    windows_options,
};
use crate::engine::Engine;
use crate::engine::keys::{read_record, running_of};
use crate::guest::windows::seed;
use crate::guest::windows::wrap::literal;
use crate::host::{self, is_absent, read_from};
use crate::media::archive::MARKER;
use crate::test_support::fixtures::TO_THE_END;
use crate::vm_suite::fixture::Up;
use crate::vm_suite::waits::{ANSWER_BOUND, awaiting, step};
use crate::{GuestKind, RunAs};

/// What a plain `ssh` to the instance's forwarded port learns of its sshd: the host key algorithms its key exchange
/// offers, and the key it presents. `ssh-keyscan` does not do this: the Windows build of it cannot negotiate a key
/// exchange with a current sshd and prints no key.
struct Offer {
    algorithms: Vec<String>,
    /// `<type> <base64>`.
    key: String,
    /// What `ssh -vv` printed, for the message of an offer that parsed to nothing.
    log: String,
}

/// The server's line of `ssh -vv`'s two `host key algorithms:` lines (the client's comes first, then the server's after
/// `peer server KEXINIT proposal`).
fn server_algorithms(log: &str) -> Vec<String> {
    log.lines()
        .skip_while(|line| !line.contains("peer server KEXINIT proposal"))
        .find_map(|line| line.split_once("host key algorithms: "))
        .map(|(_, list)| list.trim().split(',').map(str::to_owned).collect())
        .unwrap_or_default()
}

/// `ssh` to `addr` with no configuration and a `known_hosts` of its own, which records the key the server presents; the
/// login itself is refused, which is all the key exchange needs.
fn offer_of(addr: SocketAddr) -> Offer {
    let _watch = awaiting(format!("ssh to {addr} for its host key"), ANSWER_BOUND);
    let dir = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new("ssh");
    command
        .current_dir(dir.path())
        .args(["-vv", "-F", "none"])
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "PreferredAuthentications=none"])
        .args(["-o", "StrictHostKeyChecking=accept-new"])
        // Relative to the directory above, so no path needs quoting.
        .args(["-o", "UserKnownHostsFile=known_hosts"])
        .args(["-o", "GlobalKnownHostsFile=known_hosts"])
        .args(["-p", &addr.port().to_string(), &addr.ip().to_string()])
        .stdin(Stdio::null());
    host::current().quiet(&mut command);
    let output = command.output().unwrap_or_else(|e| panic!("cannot run ssh: {e}"));
    let log = String::from_utf8_lossy(&output.stderr);
    let known = std::fs::read_to_string(dir.path().join("known_hosts"))
        .unwrap_or_else(|e| panic!("ssh to {addr} recorded no host key ({e}): {} {log}", output.status));
    let key = known
        .lines()
        .find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.len() >= 3).then(|| format!("{} {}", fields[1], fields[2]))
        })
        .unwrap_or_else(|| panic!("ssh to {addr} recorded no host key: {known:?} {log}"));
    Offer {
        algorithms: server_algorithms(&log),
        key,
        log: log.into_owned(),
    }
}

/// Where the running instance `up` is reached, and the host key devvm pins for it as `<type> <base64>`.
fn pinned(engine: &Arc<Engine>, up: &Up) -> (SocketAddr, String) {
    let dir = up.dir();
    let op = dir.op_shared().unwrap();
    let record = read_record(engine, dir, &op).unwrap();
    let running = running_of(engine, dir, &record, &op).unwrap();
    let fields: Vec<&str> = running.target.host_public.split_whitespace().take(2).collect();
    (running.target.addr, fields.join(" "))
}

/// The one key `up`'s sshd offers, which is the one devvm pins.
fn the_one_key(engine: &Arc<Engine>, up: &Up) -> String {
    let (addr, pinned) = pinned(engine, up);
    let offer = offer_of(addr);
    let pinned_type = pinned.split_whitespace().next().unwrap().to_owned();
    let log = if offer.algorithms.is_empty() {
        format!(
            "; no algorithms were read from:
{}",
            offer.log
        )
    } else {
        String::new()
    };
    assert_eq!(
        offer.algorithms,
        [pinned_type],
        "the host key algorithms {addr} offers{log}"
    );
    assert_eq!(offer.key, pinned, "the key {addr} presents");
    pinned
}

#[skuld::test]
fn windows_two_instances_have_different_host_keys(#[fixture(windows_base)] base: &WindowsBase) {
    step("booting the first instance");
    let first = Up::new(&base.image, "w-keys-one", &windows_options()).unwrap();
    let one = the_one_key(&base.engine, &first);
    // One guest at a time: two of Windows' size would load a hosted runner.
    step("stopping it and booting the second");
    first.stop(&TO_THE_END).unwrap();
    let second = Up::new(&base.image, "w-keys-two", &windows_options()).unwrap();
    let two = the_one_key(&base.engine, &second);

    assert_ne!(one, two);
}

#[skuld::test]
fn windows_a_stopped_instance_keeps_its_host_key(#[fixture(windows_base)] base: &WindowsBase) {
    step("booting an instance");
    let up = Up::new(&base.image, "w-keeps-key", &windows_options()).unwrap();
    let key = the_one_key(&base.engine, &up);

    step("stopping and starting it");
    up.stop(&TO_THE_END).unwrap();
    up.start().unwrap();

    assert_eq!(the_one_key(&base.engine, &up), key);
}

/// The whole lines of the serial log so far.
fn serial_lines(log: &Path) -> Vec<String> {
    match read_from(log, 0) {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .split(['\n', '\r'])
            .map(|line| line.trim_end().to_owned())
            .collect(),
        Err(e) if is_absent(&e) => Vec::new(),
        Err(e) => panic!("cannot read {}: {e}", log.display()),
    }
}

/// QEMU resets the guest in its first boot as soon as the boot task has written the host key, a real condition read from
/// the serial log: the first write of the seed is at its most at risk then (a reset seconds after it once left the key
/// files zero-filled). The start is held after the machine resumes and released after the reset, so it awaits a guest
/// that has already been reset. The boot task writes the seed again at the next boot, and sshd offers only the seeded
/// ed25519 key.
#[skuld::test]
fn windows_a_hard_reset_right_after_the_seed_write_keeps_the_seeded_host_key(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    let up = Up::created(&base.image, "w-hard-reset", &windows_options()).unwrap();
    let held = base.launches.hold_resumed();
    let backend = base.engine.backends().for_guest(GuestKind::Windows).unwrap();

    step("booting an instance and resetting it at the seed write");
    let (reset, started) = std::thread::scope(|scope| {
        let start = scope.spawn(|| up.start());
        let watch = awaiting(
            "the machine resuming and the boot task writing the host key",
            BOOT_BOUND,
        );
        // The machine's record, once it runs. A start that ended before it was looked at is read after it ended, so a
        // record sent before the end is found; a start that ends without one has failed, and the join reports it.
        let record = loop {
            let ended = start.is_finished();
            match held.records.try_recv() {
                Ok(record) => break Some(record),
                Err(TryRecvError::Empty) if !ended => std::thread::sleep(PACE),
                Err(_) => break None,
            }
        };
        // The start waits on `held` here, so nothing but the guest moves until the reset.
        let reset = record.map(|record| {
            loop {
                let lines = serial_lines(&record.serial_log);
                if lines
                    .iter()
                    .any(|line| line == "DEVVM-SEED-WRITTEN=ssh_host_ed25519_key")
                {
                    break backend
                        .attach(&record)
                        .and_then(|mut machine| machine.reset())
                        .map_err(|e| e.to_string());
                }
                if let Some(failed) = lines.iter().find(|line| line.starts_with("DEVVM-BOOT-FAILED=")) {
                    break Err(format!("the boot task failed before it wrote the host key: {failed}"));
                }
                std::thread::sleep(PACE);
            }
        });
        drop(watch);
        drop(held);
        (reset, start.join().unwrap())
    });
    match reset {
        None => panic!("the start resumed no machine: {started:?}"),
        Some(Err(e)) => panic!("no reset at the seed write: {e}; the start: {started:?}"),
        Some(Ok(())) => {}
    }
    started.unwrap_or_else(|e| panic!("the start after the reset failed: {e}"));

    step("checking the host key after the reset");
    // sshd offers the pinned key alone.
    the_one_key(&base.engine, &up);
}

#[skuld::test]
fn windows_plain_ssh_with_the_generated_config_connects_without_a_prompt(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    let config = guest.vm.instance().ssh_config().unwrap();

    let output = ssh_remote(&config, guest.vm.name(), "Write-Output ok");

    assert!(
        output.status.success(),
        "ssh -F {} {}: {} {}",
        config.display(),
        guest.vm.name(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
}

/// Prints `<number> <path> <partitions>` of each disk whose first member is the seed's marker: read raw, as the boot
/// task reads it, so it runs elevated.
const SEED_DISKS: &str = r#"foreach ($disk in Get-Disk) {
    $stream = [IO.FileStream]::new($disk.Path, 'Open', 'Read', 'ReadWrite', 0)
    try { $sector = [byte[]]::new($disk.LogicalSectorSize); $stream.ReadExactly($sector, 0, $sector.Length) } finally { $stream.Dispose() }
    if ([Text.Encoding]::ASCII.GetString($sector, 0, 100).TrimEnd([char]0) -ceq '@@MARKER@@') {
        "$($disk.Number) $($disk.Path) $(@(Get-Partition -ErrorAction Stop | Where-Object DiskNumber -eq $disk.Number).Count)"
    }
}"#;

/// The private host key as the boot task writes it for sshd.
const SSHD_KEY: &str = r"C:\ProgramData\ssh\ssh_host_ed25519_key";

/// Prints, one line each, every path below a ready volume's root with a name in `@@NAMES@@`, then what opening each
/// of `@@FILES@@` for reading ends in: `opened`, or the type of the exception.
const USER_READS: &str = r#"foreach ($drive in [IO.DriveInfo]::GetDrives()) {
    if (-not $drive.IsReady) { continue }
    foreach ($name in @(@@NAMES@@)) {
        $path = Join-Path $drive.RootDirectory.FullName $name
        if (Test-Path -LiteralPath $path) { "on a volume: $path" }
    }
}
foreach ($file in @(@@FILES@@)) {
    try { [IO.File]::Open($file, 'Open', 'Read', 'ReadWrite').Dispose(); "$file opened" }
    catch { "$file $($_.Exception.GetBaseException().GetType().FullName)" }
}"#;

/// The user's commands run at Medium integrity, as `devvm exec` runs them; none of them can read the private host key
/// the seed carries: no volume holds the seed's files, and the seed disk, which an elevated command reads, refuses to
/// open for them by either of its names, as does the copy of the key that sshd reads.
#[skuld::test]
fn windows_the_users_commands_cannot_read_the_seed(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    assert_eq!(facts(&guest.vm, RunAs::User), user_facts());
    let found = printed_as(&guest.vm, RunAs::Elevated, &SEED_DISKS.replace("@@MARKER@@", MARKER));
    let fields: Vec<&str> = found.split_whitespace().collect();
    let [number, path, partitions] = fields[..] else {
        panic!("not one seed disk: {found:?}");
    };
    assert_eq!(partitions, "0", "the seed disk has partitions: {found}");

    let raw = format!(r"\\.\PhysicalDrive{number}");
    let listed = |texts: &[&str]| texts.iter().map(|text| literal(text)).collect::<Vec<_>>().join(", ");
    // `Windows` is on C:, so a search that finds nothing at all fails.
    let names: Vec<&str> = seed::names().chain(["Windows"]).collect();
    let read = printed(
        &guest.vm,
        &USER_READS
            .replace("@@NAMES@@", &listed(&names))
            .replace("@@FILES@@", &listed(&[&raw, path, SSHD_KEY])),
    );

    assert_eq!(
        read.lines().map(str::trim).collect::<Vec<_>>(),
        [
            r"on a volume: C:\Windows".to_owned(),
            format!("{raw} System.UnauthorizedAccessException"),
            format!("{path} System.UnauthorizedAccessException"),
            format!("{SSHD_KEY} System.UnauthorizedAccessException"),
        ]
    );
}
