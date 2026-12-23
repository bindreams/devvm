//! Which session and integrity level a command runs in: a wrapped command (`devvm run`, `devvm ssh <name> -- <command>`)
//! in the user's session 1 at Medium, never in session 0, High only when asked for (`--elevated`, `ssh-broker
//! elevate`). Once the agent is gone, one without the wrapper (plain ssh, interactive `devvm ssh <name>`, `devvm cp`)
//! runs in session 0 at Medium.

use std::path::Path;
use std::process::Stdio;

use super::bounds::{BOOT_BOUND, STATE_BOUND};
use super::machine::{NUMBERED_PROMPT, Terminal, numbered_prompt};
use super::{
    FACTS, HIGH, MEDIUM, PACE, SharedWindowsGuest, WindowsBase, facts, printed_as, pwsh, ran, user_facts,
    windows_options,
};
use super::{shared_windows_guest, windows_base, windows_iso, windows_recipe};
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::host;
use crate::progress::strip_ansi;
use crate::test_support::fixtures::TO_THE_END;
use crate::vm_suite::fixture::Up;
use crate::vm_suite::waits::{ANSWER_BOUND, awaiting, step};
use crate::{BuildOptions, Command, ExitStatus, Guest, RunAs};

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

/// Prints where it runs and ends with status 7.
fn facts_script() -> String {
    format!("{FACTS}; exit 7")
}

/// `ssh-broker elevate` of a PowerShell that runs [`facts_script`].
fn elevate_facts(run_as: RunAs) -> Command {
    let script = facts_script();
    Command {
        run_as,
        ..Command::new([
            "ssh-broker",
            "elevate",
            "pwsh",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
    }
}

/// [`elevate_facts`] as a line of the guest's PowerShell.
fn elevate_facts_line() -> String {
    format!(
        "ssh-broker elevate pwsh -NoProfile -NonInteractive -Command '{}'",
        facts_script().replace('\'', "''")
    )
}

/// [`elevate_facts`] as the text of a plain `ssh` command.
fn elevate_facts_text() -> String {
    format!("{}; exit $LASTEXITCODE", elevate_facts_line())
}

/// A word of the question that ssh-broker puts on the terminal before it elevates ("a program in this session asks to
/// run as administrator:"), which nothing else in these sessions prints.
const QUESTION: &str = "administrator:";

/// What `ssh -tt` to `name` printed when [`elevate_facts_line`] was typed in it, up to the prompt after that command, or
/// up to the question that nobody answers. The command's status is printed as `status=<n>-ended`, which the echo of the
/// typed line does not hold.
fn elevate_facts_in_terminal(config: &Path, name: &str) -> String {
    let mut terminal = Terminal::open(config, name);
    let line = format!(
        "{NUMBERED_PROMPT}; {}; 'sta' + \"tus=$LASTEXITCODE-\" + 'ended'\r",
        elevate_facts_line()
    );
    terminal.send(line.as_bytes());
    let seen = terminal
        .await_output(&[&numbered_prompt(1), QUESTION], "ssh-broker elevate was typed")
        .to_owned();
    if !seen.contains(QUESTION) {
        terminal.end();
    }
    seen
}

/// How a command ended and what it printed, trimmed and with `\n` line ends.
#[derive(Debug)]
struct Answer {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Answer {
    fn new(status: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Answer {
        let text = |bytes| String::from_utf8_lossy(bytes).replace("\r\n", "\n").trim().to_owned();
        Answer {
            status,
            stdout: text(stdout),
            stderr: text(stderr),
        }
    }

    /// What devvm's own run of `command` got.
    fn of_run(guest: &dyn Guest, what: &str, command: &Command) -> Answer {
        let output = ran(guest, what, command).unwrap_or_else(|e| panic!("cannot run {what}: {e}"));
        let status = match output.status {
            ExitStatus::Code(code) => Some(code),
            ExitStatus::Signal { .. } => None,
        };
        Answer::new(status, &output.stdout, &output.stderr)
    }

    /// What a plain `ssh` to `name` got for `remote`, sending `SSH_BROKER_ELEVATION=<elevation>` if there is one.
    fn of_ssh(base: &WindowsBase, name: &str, remote: &str, elevation: Option<&str>) -> Answer {
        let sent = elevation.map(|value| format!("SetEnv=SSH_BROKER_ELEVATION={value}"));
        let options: Vec<&str> = sent.iter().flat_map(|sent| ["-o", sent.as_str()]).collect();
        let config = base.engine.ssh_configs().config();
        let output = ssh_output(name, ssh_command_with(&config, name, remote, &options));
        Answer::new(output.status.code(), &output.stdout, &output.stderr)
    }
}

/// Collects failed checks and prints every answer, so that one run of the test shows all of them.
///
/// These end the test early: a command that devvm or `ssh` cannot start, a terminal session that ends
/// before the prompt after the typed command or does not print it in time, and an instance that fails to build, start,
/// stop or restart. Any other command that gives no answer in time, and a terminal session that does not end after
/// `exit`, end the whole test process.
#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}

impl Checks {
    /// Checks the status and the standard output of `answer`. A failure is recorded, not raised as a panic.
    fn check(&mut self, what: &str, answer: &Answer, status: i32, stdout: &str) {
        let passed = answer.status == Some(status) && answer.stdout == stdout;
        eprintln!("{what}: {}: {answer:?}", if passed { "ok" } else { "FAILED" });
        if !passed {
            self.failed.push(format!(
                "{what}: expected status {status} and {stdout:?}, saw {answer:?}"
            ));
        }
    }

    /// Checks that the command of [`elevate_facts`] ran at High and that its status came back.
    fn high(&mut self, what: &str, answer: &Answer) {
        self.check(what, answer, 7, &super::elevated_facts());
    }

    /// Checks that a terminal shows that [`elevate_facts_line`] ran at High with status 7 and that nothing was asked.
    /// A terminal moves the cursor and wraps lines: the text is compared without its control sequences and white space.
    fn high_in_terminal(&mut self, what: &str, seen: &str) {
        let plain = |text: &str| -> String { strip_ansi(text).split_whitespace().collect() };
        let shown = plain(seen);
        let passed = shown.contains(&plain(&super::elevated_facts()))
            && shown.contains("status=7-ended")
            && !shown.contains(QUESTION);
        eprintln!("{what}: {}: {seen:?}", if passed { "ok" } else { "FAILED" });
        if !passed {
            self.failed.push(format!(
                "{what}: expected {:?}, status 7 and no question, saw {seen:?}",
                super::elevated_facts()
            ));
        }
    }

    fn end(self) {
        assert!(self.failed.is_empty(), "{}", self.failed.join("\n"));
    }
}

/// Starts a child with `runas` and prints how it ended and where it ran. Windows may show a question that nobody here
/// answers, so the wait ends after [`STATE_BOUND`] with a failure that says which programs are still running.
fn runas_script() -> String {
    let bound = STATE_BOUND.as_millis();
    format!(
        r#"$ErrorActionPreference = 'Stop'
$out = 'C:\ProgramData\devvm\runas-facts.txt'
Remove-Item -LiteralPath $out -ErrorAction Ignore
function Encode([string]$text) {{ [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($text)) }}
$child = Encode @'
& {{ {FACTS} }} | Set-Content -LiteralPath 'C:\ProgramData\devvm\runas-facts.txt'; exit 7
'@
$starter = Encode @"
`$child = Start-Process -FilePath pwsh -Verb RunAs -Wait -PassThru -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', '$child'
exit `$child.ExitCode
"@
$psi = [Diagnostics.ProcessStartInfo]::new('pwsh')
foreach ($word in '-NoProfile', '-NonInteractive', '-EncodedCommand', $starter) {{ $psi.ArgumentList.Add($word) }}
$process = [Diagnostics.Process]::Start($psi)
if (-not $process.WaitForExit({bound})) {{
    "the runas child did not end within {bound} ms; still running: $((Get-Process -Name consent, pwsh -ErrorAction Ignore).ProcessName -join ' ')"
    $process.Kill($true)
    exit 1
}}
"exit=$($process.ExitCode)"
if (Test-Path -LiteralPath $out) {{ Get-Content -LiteralPath $out }}"#
    )
}

#[skuld::test]
fn windows_without_uac_auto_approve_elevate_is_refused_unless_the_login_allows_it_or_the_command_is_high_already(
    #[fixture(windows_base)] base: &WindowsBase,
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    let mut checks = Checks::default();

    let refused = Answer::of_run(&guest.vm, "ssh-broker elevate", &elevate_facts(RunAs::User));
    checks.check("elevate from a devvm command", &refused, 126, "");
    let reason = "this login asks before elevating, and this session has no terminal to ask on";
    if !refused.stderr.contains(reason) {
        checks
            .failed
            .push(format!("the refusal does not say {reason:?}: {refused:?}"));
    }

    let elevated = Answer::of_run(
        &guest.vm,
        "ssh-broker elevate, elevated",
        &elevate_facts(RunAs::Elevated),
    );
    checks.high("elevate from an elevated command", &elevated);

    let allowed = Answer::of_ssh(base, guest.vm.name(), &elevate_facts_text(), Some("auto-approve"));
    checks.high("elevate from a plain ssh command that sends auto-approve", &allowed);

    let always = Answer::of_ssh(base, guest.vm.name(), &elevate_facts_text(), Some("always"));
    checks.high("elevate from a plain ssh command that sends always", &always);

    checks.end();
}

#[skuld::test]
fn windows_uac_auto_approve_lets_ssh_broker_elevate_run_a_command_at_high_without_a_question(
    #[fixture(windows_base)] base: &WindowsBase,
    #[fixture(windows_iso)] iso: &Path,
) {
    let mut checks = Checks::default();
    let set = "set: { uac: auto-approve }";
    step("building the base with the setting");
    let recipe = windows_recipe(&base.roots.dirs.state, iso, &[set]);
    let image = base.engine.build(&recipe, &BuildOptions::default()).unwrap();
    step("booting an instance of it");
    let up = Up::new(&image, "w-uac", &windows_options()).unwrap();

    let plain = Answer::of_run(&*up, "a command itself", &pwsh(RunAs::User, FACTS));
    checks.check("a command itself", &plain, 0, &user_facts());

    let run = Answer::of_run(&*up, "ssh-broker elevate", &elevate_facts(RunAs::User));
    checks.high("elevate from a devvm command", &run);

    let ssh = Answer::of_ssh(base, up.name(), &elevate_facts_text(), None);
    checks.high("elevate from a plain ssh command", &ssh);

    let terminal = elevate_facts_in_terminal(&base.engine.ssh_configs().config(), up.name());
    checks.high_in_terminal("elevate from a terminal", &terminal);

    let elevated = Answer::of_run(&*up, "ssh-broker elevate, elevated", &elevate_facts(RunAs::Elevated));
    checks.high("elevate from an elevated command", &elevated);

    let always = Answer::of_ssh(base, up.name(), FACTS, Some("always"));
    checks.check(
        "a plain ssh command that sends always",
        &always,
        0,
        &super::elevated_facts(),
    );

    step("restarting the instance");
    up.stop(&TO_THE_END).unwrap();
    up.start().unwrap();
    let restarted = Answer::of_run(&*up, "ssh-broker elevate", &elevate_facts(RunAs::User));
    checks.high("elevate after a restart", &restarted);

    // After the checks of a running guest: a question that Windows shows may stay on its screen.
    let runas = Answer::of_run(&*up, "a runas child", &pwsh(RunAs::User, &runas_script()));
    checks.check("a runas child", &runas, 0, &format!("exit=7\n{}", user_facts()));

    // While the instance exists: a failure prints its serial log tail.
    checks.end();

    step("building a later step that elevates");
    // Frees this instance's memory: the build boots a guest of its own.
    up.remove().unwrap();
    let elevate = format!(
        "run: $groups = ssh-broker elevate whoami /groups; $status = $LASTEXITCODE; $groups; \
         if ($status -ne 0) {{ exit $status }}; if (-not ($groups -match '{HIGH}')) {{ exit 1 }}"
    );
    let later = windows_recipe(&base.roots.dirs.state, iso, &[set, &elevate]);
    base.engine.build(&later, &BuildOptions::default()).unwrap();
}
