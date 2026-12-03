//! `set: { uac: auto-approve }` on a Windows guest: sshd gives every session `SSH_BROKER_ELEVATION=auto-approve`, so
//! that `ssh-broker elevate` in it asks no question.
//!
//! sshd reads its configuration when it starts. The step restarts nothing: the steps after it and the instances of the
//! image boot from its disk.

use super::WindowsGuest;
use super::wrap::literal;
use crate::guest::GuestOs;
use crate::recipe::Shell;
use crate::{Command, Result, RunAs};

#[cfg(test)]
#[path = "elevation_pin_tests.rs"]
mod elevation_pin_tests;

#[cfg(all(test, windows))]
#[path = "elevation_pin_pwsh_tests.rs"]
mod elevation_pin_pwsh_tests;

/// The program of the guest's sshd service.
pub(super) const SSHD_EXE: &str = r"C:\Program Files\OpenSSH\sshd.exe";
/// The configuration that program reads.
pub(super) const SSHD_CONFIG: &str = r"C:\ProgramData\ssh\sshd_config";

/// The command of the setting.
pub(super) fn command() -> Result<Command> {
    Ok(Command {
        argv: WindowsGuest.shell_argv(Some(Shell::Pwsh), &script(SSHD_CONFIG, SSHD_EXE))?,
        run_as: RunAs::Elevated,
        cwd: None,
    })
}

/// The PowerShell text of [`command`]: pins the variable in the file `config`, and fails if `sshd` does not read the pin
/// from it.
///
/// sshd takes the first global `SetEnv` line and ignores the others, and a `SetEnv` line of a `Match` block replaces it.
/// So the pin goes into every `SetEnv` line. It replaces any other value of the variable; the line's other variables
/// stay. A file with no global `SetEnv` line gets one, above the first `Match`. The file is written in place, so its ACL
/// stays.
fn script(config: &str, sshd: &str) -> String {
    const SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
trap {
    [Console]::Error.WriteLine("devvm: cannot set uac to auto-approve: $($_.Exception.Message)")
    exit 1
}
$config = @@CONFIG@@
$sshd = @@SSHD@@
$pin = 'SSH_BROKER_ELEVATION=auto-approve'
# One argument as sshd splits them: quotes join, a backslash escapes.
$argument = '(?:\\.|"(?:\\.|[^"\\])*"|''(?:\\.|[^''\\])*''|[^\s"''])+'
$pinned = $false
$inMatch = $false
$lines = @(foreach ($line in [IO.File]::ReadAllLines($config)) {
    if ($line -match '^\s*Match[\s=]') {
        if (-not $pinned) { "SetEnv $pin"; $pinned = $true }
        $inMatch = $true
    }
    if ($line -match '^\s*SetEnv(?:\s*=\s*|\s+)(.*)$') {
        $others = [regex]::Matches($Matches[1], $argument) | ForEach-Object Value |
            Where-Object { ($_ -replace '["'']') -notlike 'SSH_BROKER_ELEVATION=*' }
        $line = (@("SetEnv $pin") + @($others)) -join ' '
        if (-not $inMatch) { $pinned = $true }
    }
    $line
})
if (-not $pinned) { $lines += "SetEnv $pin" }
[IO.File]::WriteAllLines($config, [string[]]$lines)

$said = @(& $sshd -T -f $config 2>&1 | ForEach-Object { "$_" })
if ($LASTEXITCODE -ne 0) { throw "sshd -T ended with status ${LASTEXITCODE}: $($said -join ' | ')" }
if ($said -notcontains "setenv $pin") { throw "sshd does not read $pin from ${config}: $(($said -like 'setenv *') -join ' | ')" }
"#;
    SCRIPT
        .replace("@@CONFIG@@", &literal(config))
        .replace("@@SSHD@@", &literal(sshd))
}
