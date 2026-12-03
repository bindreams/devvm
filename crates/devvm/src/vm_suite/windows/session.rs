//! Which session and integrity level a command runs in: a wrapped command (`devvm run`, `devvm ssh <name> -- <command>`)
//! in the user's session 1 at Medium, never in session 0, High only when asked for (`--elevated`, `ssh-broker
//! elevate`). Once the agent is gone, one without the wrapper (plain ssh, interactive `devvm ssh <name>`, `devvm cp`)
//! runs in session 0 at Medium.

use std::path::Path;
use std::process::Stdio;

use super::bounds::BOOT_BOUND;
use super::{
    FACTS, HIGH, MEDIUM, PACE, SharedWindowsGuest, WindowsBase, facts, printed_as, pwsh, ran, user_facts,
    windows_options,
};
use super::{shared_windows_guest, windows_base, windows_iso, windows_recipe};
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::host;
use crate::recipe::{Setting, UacMode};
use crate::vm_suite::fixture::Up;
use crate::vm_suite::waits::{ANSWER_BOUND, awaiting, step};
use crate::{BuildOptions, Command, ExitStatus, RunAs};

#[skuld::test]
fn windows_run_is_medium_integrity_in_session_1(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    assert_eq!(facts(&guest.vm, RunAs::User), user_facts());
}

#[skuld::test]
fn windows_elevated_run_is_high_integrity_in_session_1(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    assert_eq!(facts(&guest.vm, RunAs::Elevated), super::elevated_facts());
}

// The agent ===========================================================================================================

/// Disables ssh-broker's agent task (`ssh-broker-agent`, which `install` registers), leaving the running agent alone.
const DISABLE_AGENT_TASK: &str = "Disable-ScheduledTask -TaskName ssh-broker-agent | Out-Null";

/// Ends the agent of ssh-broker in the user's session: the process `ssh-broker.exe agent`, and not the `ssh-broker.exe
/// -c ...` that sshd runs for each command.
const STOP_AGENT: &str = r#"Get-CimInstance Win32_Process -Filter "Name = 'ssh-broker.exe'" | Where-Object { $_.CommandLine -match 'ssh-broker\.exe"?\s+agent(\s|$)' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }"#;

#[skuld::test]
fn windows_a_command_after_the_agent_is_stopped_fails_in_the_preamble_instead_of_running_in_session_0(
    #[fixture(windows_base)] base: &WindowsBase,
) {
    step("booting an instance");
    let up = Up::new(&base.image, "w-agent-stopped", &windows_options()).unwrap();
    assert_eq!(facts(&*up, RunAs::User), user_facts());

    step("disabling the agent's logon task");
    // A precaution: the task is registered with RestartOnFailure (ssh-broker's schtasks.rs), and whether that brings a
    // killed agent back is unmeasured. The instance is discarded, so the task stays disabled.
    printed_as(&*up, RunAs::Elevated, DISABLE_AGENT_TASK);

    step("stopping the agent");
    // The agent runs at High, so only an elevated command can end it. The agent that serves this command ends with it:
    // the connection is lost, or the command ends with a status that is not its own. Either is the end of the agent.
    let _ = ran(
        &*up,
        "the command that stops the agent",
        &pwsh(RunAs::Elevated, STOP_AGENT),
    );

    step("running a command after the agent stopped");
    // The first command after the agent stopped is asserted as it comes, with no retry: a lost connection fails the test.
    let seen = ran(&*up, "whoami after the agent stopped", &Command::new(["whoami"]))
        .unwrap_or_else(|e| panic!("cannot run whoami after the agent stopped: {e}"));
    // README limit: the command does not run and says so (126).
    assert_eq!(seen.status, ExitStatus::Code(126), "{}", seen.stderr_lossy());
    assert_eq!(seen.stdout_lossy(), "", "a command printed output in session 0");
    assert!(
        seen.stderr_lossy()
            .contains("devvm: the command did not reach the user's session"),
        "{}",
        seen.stderr_lossy()
    );

    step("running a plain ssh command after the agent stopped");
    // A command without devvm's preamble runs in session 0, where ssh-broker steps the administrator's token down.
    let output = ssh_remote(&base.engine.ssh_configs().config(), up.name(), FACTS);
    assert_eq!(
        answer(&output).as_deref(),
        Some(format!("session=0 integrity={MEDIUM}").as_str()),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// The boot window =====================================================================================================

/// The plain `ssh` of the generated `config` for `remote` on `name`; streams unset. One attempt, no connect timeout: it
/// waits as long as its caller does.
pub(super) fn ssh_command(config: &Path, name: &str, remote: &str) -> std::process::Command {
    ssh_command_with(config, name, remote, &[])
}

/// [`ssh_command`] with the extra `options` (`-o` arguments, which come before the host).
fn ssh_command_with(config: &Path, name: &str, remote: &str, options: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("ssh");
    command
        .arg("-F")
        .arg(config)
        .args(["-o", "BatchMode=yes"])
        .args(options)
        .arg(name)
        .arg(remote);
    host::current().quiet(&mut command);
    command
}

/// What a plain `ssh` of the generated `config` gets from `name` for the command `remote`.
pub(super) fn ssh_remote(config: &Path, name: &str, remote: &str) -> std::process::Output {
    ssh_output(name, ssh_command(config, name, remote))
}

/// [`ssh_remote`] for a probe loop: a connection that the guest does not answer in 10 s is no answer, and the next probe
/// asks again.
pub(super) fn ssh_probe(config: &Path, name: &str, remote: &str) -> std::process::Output {
    ssh_output(
        name,
        ssh_command_with(config, name, remote, &["-o", "ConnectTimeout=10"]),
    )
}

/// Runs `command`, an `ssh` to `name` with its stdin closed, to its end and returns what it printed.
fn ssh_output(name: &str, mut command: std::process::Command) -> std::process::Output {
    let _watch = awaiting(format!("ssh to {name}"), ANSWER_BOUND);
    command.stdin(Stdio::null());
    command.output().unwrap_or_else(|e| panic!("cannot run ssh: {e}"))
}

/// What a probe through `ssh` says: the `session=.. integrity=..` line of a command that ran, or nothing.
pub(super) fn answer(output: &std::process::Output) -> Option<String> {
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .map(str::trim)
        .find(|line| line.starts_with("session="))
        .map(str::to_owned)
}

/// The two ways a command reaches the guest through `ssh`: a raw one, which a login or `sftp` is like (no preamble), and
/// one wrapped as devvm wraps its own.
fn probes() -> [(&'static str, String); 2] {
    let wrapped = Command::new(["pwsh", "-NoProfile", "-NonInteractive", "-Command", FACTS]);
    [
        ("a raw command", FACTS.to_owned()),
        ("a wrapped command", WindowsGuest.wrap(&wrapped).unwrap()),
    ]
}

/// Starts an instance while probing it through `ssh` from the moment it is launched, with raw commands and wrapped ones.
/// A probe the guest answers must be answered in session 1 at Medium, or the test fails; the probing ends with the start,
/// and the number of probes answered before it is printed. The window is observed, not proven closed: the proof is the
/// order of the boot task's steps (sshd starts only once the agent accepts a connection), which the template tests pin.
#[skuld::test]
fn windows_no_command_is_answered_from_session_0_while_booting(#[fixture(windows_base)] base: &WindowsBase) {
    let _watch = awaiting("the instance starting while probed", BOOT_BOUND);
    let up = Up::created(&base.image, "w-boot-window", &windows_options()).unwrap();
    let config = base.engine.ssh_configs().config();
    let name = up.name().to_owned();

    std::thread::scope(|scope| {
        let start = scope.spawn(|| up.start());
        let mut answered = 0_usize;
        while !start.is_finished() {
            for (kind, remote) in probes() {
                if let Some(line) = answer(&ssh_probe(&config, &name, &remote)) {
                    assert_eq!(line, user_facts(), "{kind} was answered while the guest booted");
                    answered += 1;
                }
            }
            std::thread::sleep(PACE);
        }
        start.join().unwrap().unwrap();
        eprintln!("{answered} probes were answered before the start returned");
    });

    step("probing the started instance");
    // The probes themselves work: once the guest is up, each is answered in session 1 at Medium.
    for (kind, remote) in probes() {
        let output = ssh_remote(&config, &name, &remote);
        assert_eq!(
            answer(&output).as_deref(),
            Some(user_facts().as_str()),
            "{kind} after the start: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

// ssh-broker elevate ==================================================================================================

/// `ssh-broker elevate` of a PowerShell that prints where it runs and ends with status 7.
fn elevate_facts() -> Command {
    let script = format!("{FACTS}; exit 7");
    Command::new([
        "ssh-broker",
        "elevate",
        "pwsh",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ])
}

#[skuld::test]
fn windows_elevate_is_refused_in_a_base_without_uac_auto_approve(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    let seen = ran(&guest.vm, "ssh-broker elevate", &elevate_facts()).unwrap();

    assert_eq!(seen.status, ExitStatus::Code(126), "{}", seen.stderr_lossy());
    assert_eq!(seen.stdout_lossy(), "", "the command ran");
    assert!(
        seen.stderr_lossy()
            .contains("this login asks before elevating, and this session has no terminal to ask on"),
        "{}",
        seen.stderr_lossy()
    );
}

#[skuld::test]
fn windows_uac_auto_approve_lets_ssh_broker_elevate_run_a_command_at_high_without_a_question(
    #[fixture(windows_base)] base: &WindowsBase,
    #[fixture(windows_iso)] iso: &Path,
) {
    step("building the base with the setting and a step that elevates");
    let recipe = windows_recipe(
        &base.roots.dirs.state,
        iso,
        &["set: { uac: auto-approve }", "run: ssh-broker elevate whoami"],
    );
    let image = base.engine.build(&recipe, &BuildOptions::default()).unwrap();
    step("booting an instance of it");
    let up = Up::new(&image, "w-uac", &windows_options()).unwrap();

    step("elevating from a devvm command");
    assert_eq!(
        facts(&*up, RunAs::User),
        user_facts(),
        "a command itself stays at Medium"
    );
    let elevated = || {
        let seen = ran(&*up, "ssh-broker elevate", &elevate_facts()).unwrap();
        assert_eq!(seen.status, ExitStatus::Code(7), "{}", seen.stderr_lossy());
        assert_eq!(seen.stdout_lossy().trim(), super::elevated_facts());
        assert_eq!(seen.stderr_lossy(), "");
    };
    elevated();

    step("elevating from a plain ssh command that asks for `never`");
    // The guest's value wins over the client's.
    let output = ssh_output(
        up.name(),
        ssh_command_with(
            &base.engine.ssh_configs().config(),
            up.name(),
            "ssh-broker elevate whoami /groups",
            &["-o", "SetEnv=SSH_BROKER_ELEVATION=never"],
        ),
    );
    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success() && stdout.contains(HIGH), "{stdout} {stderr}");

    step("setting it again after another edit of sshd's configuration");
    // The setting's command fails unless the guest's sshd reads the pin from the file.
    printed_as(
        &*up,
        RunAs::Elevated,
        r"$config = 'C:\ProgramData\ssh\sshd_config'
$lines = (Get-Content -LiteralPath $config) -replace '^SetEnv .*', 'SetEnv DEVVM_A=b SSH_BROKER_ELEVATION=never'
Set-Content -LiteralPath $config -Value $lines",
    );
    let again = WindowsGuest
        .setting_command(&Setting::Uac(UacMode::AutoApprove))
        .unwrap();
    let seen = ran(&*up, "the setting, again", &again).unwrap();
    assert_eq!(seen.status, ExitStatus::Code(0), "{}", seen.stderr_lossy());
    let effective = printed_as(
        &*up,
        RunAs::Elevated,
        r"(& 'C:\Program Files\OpenSSH\sshd.exe' -T) -like 'setenv *'",
    );
    let effective: Vec<&str> = effective.lines().map(str::trim).collect();
    assert_eq!(
        effective,
        ["setenv SSH_BROKER_ELEVATION=auto-approve", "setenv DEVVM_A=b"]
    );
    step("elevating after a restart");
    up.stop().unwrap();
    up.start().unwrap();
    elevated();
}
