//! Restarting an instance every way there is, and what the first command and the boot id say after each. Each test boots
//! an instance of its own, because it restarts it.

use std::sync::Arc;

use super::bounds::BOOT_BOUND;
use super::{WindowsBase, elevated_facts, facts, printed, ran, user_facts, windows_base, windows_options};
use crate::backend::qemu::backend::log_length;
use crate::engine::Engine;
use crate::engine::keys::{read_record, running_of};
use crate::engine::ready::reconnect_after_reset;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::vm_suite::fixture::Up;
use crate::vm_suite::waits::{awaiting, step};
use crate::{Command, ErrorKind, ExitStatus, Guest, Instance, RunAs};

/// How an instance is restarted.
#[derive(Clone, Copy, Debug)]
pub(super) enum Restart {
    /// `stop`, then `start`: a new QEMU process.
    StopStart,
    /// The guest restarts itself (`shutdown /r`) inside the same QEMU process.
    InPlace,
    /// QEMU resets the guest (`Guest::reboot`): a power cycle without a shutdown.
    SystemReset,
}

pub(super) const RESTARTS: [Restart; 3] = [Restart::StopStart, Restart::InPlace, Restart::SystemReset];

/// The guest's boot id, which the boot task writes anew at every boot.
pub(super) fn boot_id(guest: &dyn Guest) -> String {
    let output = ran(guest, "the boot id", &WindowsGuest.boot_id_command()).unwrap();
    assert_eq!(output.status, ExitStatus::Code(0), "{}", output.stderr_lossy());
    let id = output.stdout_lossy().trim().to_owned();
    assert!(!id.is_empty(), "the guest has no boot id");
    id
}

/// Restarts `up` the way `kind` says and returns once the guest is ready again.
pub(super) fn restart(engine: &Arc<Engine>, up: &Up, kind: Restart) {
    let _watch = awaiting(format!("the restart by {kind:?}"), BOOT_BOUND);
    match kind {
        Restart::StopStart => {
            up.stop().unwrap();
            up.start().unwrap();
        }
        Restart::InPlace => restart_in_place(engine, up),
        Restart::SystemReset => up.reboot().unwrap(),
    }
}

/// What ssh-broker prints, with status 255, when its agent ends before it answers a command.
const AGENT_ENDED: &str = "the agent ended before it answered";
/// What ssh-broker prints, with status 254, when the connection to the agent breaks before the exit status.
const AGENT_CONNECTION_FAILED: &str = "the connection to the agent failed";
/// What ssh-broker prints, with status 255, when the agent closes the connection without the exit status.
const AGENT_CLOSED: &str = "the agent closed the connection without sending an exit status";

/// The guest restarts itself, and the wait is the one that follows a reset: it ends when the guest says another boot id
/// and is ready in the user's session.
fn restart_in_place(engine: &Arc<Engine>, instance: &Instance) {
    let old = boot_id(instance);
    let restart = Command::new(["shutdown", "/r", "/f", "/t", "0"]);
    match ran(instance, "shutdown /r", &restart) {
        Ok(output) => {
            // The restart can break the shim's agent connection, which ssh-broker names on stderr. An empty stderr is
            // taken too: the guest going down can leave the line unwritten or unsent.
            let said = |text: &str| output.stderr_lossy().contains(text);
            let silent = output.stderr.is_empty();
            let agent_broke = match output.status {
                ExitStatus::Code(254) => silent || said(AGENT_CONNECTION_FAILED),
                ExitStatus::Code(255) => silent || said(AGENT_ENDED) || said(AGENT_CLOSED),
                _ => false,
            };
            if !agent_broke {
                assert_eq!(
                    output.status,
                    ExitStatus::Code(0),
                    "shutdown /r: {}",
                    output.stderr_lossy()
                );
            }
            // The status stands when the guest goes down after it: the loss says so, and any other loss is a failure.
            if let Some(loss) = output.loss {
                assert_eq!(loss.kind(), ErrorKind::ConnectionLost, "shutdown /r: {loss}");
            }
        }
        // The guest goes down under the command: the connection drops, or the channel closes before a status.
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionLost | ErrorKind::NoExitStatus) => {}
        Err(e) => panic!("cannot restart the guest in place: {e}"),
    }
    let dir = instance.dir();
    let op = dir.op_shared().unwrap();
    let record = read_record(engine, dir, &op).unwrap();
    let running = running_of(engine, dir, &record, &op).unwrap();
    // The guest restarts itself, so no reset tells where its new boot begins.
    let log_from = log_length(&running.target.serial_log).unwrap();
    reconnect_after_reset(
        engine,
        &WindowsGuest,
        dir.name(),
        &running.target,
        &running.record,
        &old,
        Some(log_from),
    )
    .unwrap();
}

/// A new instance called `name`, `check` on the first boot that answers and again after each restart, with the way it
/// began named.
fn across_restarts(base: &WindowsBase, name: &str, mut check: impl FnMut(&Up, &str)) {
    step(&format!("booting {name}"));
    let up = Up::new(&base.image, name, &windows_options()).unwrap();
    check(&up, "the first boot that answers");
    for kind in RESTARTS {
        restart(&base.engine, &up, kind);
        step(&format!("checking after {kind:?}"));
        check(&up, &format!("{kind:?}"));
    }
}

#[skuld::test]
fn windows_the_first_command_after_start_stop_start_and_reboot_is_in_session_1(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    across_restarts(base, "w-first", |up, after| {
        assert_eq!(facts(&**up, RunAs::User), user_facts(), "after {after}");
    });
}

/// The computer's name as the guest says it to a program (`hostname`), to a new session of the user
/// (`$env:COMPUTERNAME`) and to .NET: all three read it from the running system.
const NAMES: &str = "\"$(hostname) $env:COMPUTERNAME $([Environment]::MachineName)\"";

/// The domain autologon logs on to; the base build writes `.`. The assert reads whether Winlogon rewrote it after the
/// rename. A rewrite at the renaming boot's autologon shows as a boot timeout, not as this assert (measured 2026-11-18
/// on CI: no rewrite).
const WINLOGON_DOMAIN: &str =
    r"(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon').DefaultDomainName";

#[skuld::test]
fn windows_the_computer_is_named_after_the_instance_id_from_the_first_boot_that_answers_and_through_every_restart(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    across_restarts(base, "w-hostname", |up, after| {
        let want = up.dir().id().hostname();
        let said = printed(&**up, NAMES);
        let names: Vec<&str> = said.split(' ').collect();
        assert_eq!(names.len(), 3, "after {after}: {said}");
        for name in names {
            assert!(name.eq_ignore_ascii_case(&want), "after {after}: {said} is not {want}");
        }
        // The rename leaves what was recorded at the build working: autologon (a command in the user's session 1, which
        // exists only if the logon at this boot succeeded) and the elevated runner's task.
        assert_eq!(facts(&**up, RunAs::User), user_facts(), "after {after}");
        assert_eq!(facts(&**up, RunAs::Elevated), elevated_facts(), "after {after}");
        assert_eq!(
            printed(&**up, WINLOGON_DOMAIN),
            ".",
            "Winlogon rewrote DefaultDomainName at an autologon, after {after}"
        );
    });
}

#[skuld::test]
fn windows_the_first_elevated_command_after_each_restart_kind_runs_at_high(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    across_restarts(base, "w-elevated", |up, after| {
        assert_eq!(facts(&**up, RunAs::Elevated), elevated_facts(), "after {after}");
    });
}

#[skuld::test]
fn windows_the_boot_id_is_the_same_within_a_boot_and_differs_after_each_restart_kind(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    step("booting an instance");
    let up = Up::new(&base.image, "w-boot-id", &windows_options()).unwrap();
    let mut previous = boot_id(&*up);
    assert_eq!(boot_id(&*up), previous, "two reads in one boot");
    for kind in RESTARTS {
        restart(&base.engine, &up, kind);
        step(&format!("reading the boot id after {kind:?}"));
        let now = boot_id(&*up);
        assert_ne!(now, previous, "the boot id after {kind:?}");
        assert_eq!(boot_id(&*up), now, "two reads in the boot after {kind:?}");
        previous = now;
    }
}
