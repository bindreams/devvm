# Runs a VM suite as CI's `vm` and `vm-windows` jobs do. The library's helper `suite-env`
# (crates/devvm/src/test_groups/suites.rs) gives the suite's parts, each with its cargo arguments, test groups' switches
# and labels. Each part's tests run with them, and stop-job-qemu.ps1 then stops the machines they left. That stops every
# machine running from the tests' shared cache, another run's too: run one suite at a time on a machine. A failure to
# stop them ends the run. The variables the script sets get their earlier values back.
#
#   -Suite     the suite, as `suite-env` names it
#   -Part      one part, as `suite-env` names it; every part of the suite, in order, when left out
#   -Off       groups (by fixture name) this host cannot run; their tests are ignored
#   the rest   passed to the test binary, e.g. --nocapture
[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory)][string]$Suite,
    [string]$Part,
    [string[]]$Off = @(),
    [Parameter(ValueFromRemainingArguments)][string[]]$TestArgs = @()
)
$ErrorActionPreference = 'Stop'
# Pinned, not taken from the caller: cargo's status is read, not thrown, and a warning does not end the run.
$PSNativeCommandUseErrorActionPreference = $false
$WarningPreference = 'Continue'

# The caller's value of each variable the script set, `$null` for one that was unset.
$prior = @{}
function Set-RunVariable([string]$Name, [string]$Value) {
    if (-not $prior.ContainsKey($Name)) { $prior[$Name] = [Environment]::GetEnvironmentVariable($Name) }
    [Environment]::SetEnvironmentVariable($Name, $Value)
}
function Restore-RunVariables {
    foreach ($name in $prior.Keys) {
        # PowerShell passes `$null` to a .NET string as "", which would leave the variable set and empty.
        [Environment]::SetEnvironmentVariable($name, ($prior[$name] ?? [NullString]::Value))
    }
}

$helperArgs = @($Suite) + @(if ($Part) { '--part', $Part }) + @($Off | ForEach-Object { '--off', $_ })
try {
    Set-RunVariable DEVVM_TEST_HELPER 'suite-env'
    $lines = cargo test -p devvm --lib --locked -q -- @helperArgs
    $helperStatus = $LASTEXITCODE
} finally {
    Restore-RunVariables
}
if ($helperStatus) {
    "suite-env failed with status $helperStatus, so no part ran"
    exit $helperStatus
}
$parts = @()
foreach ($line in $lines) {
    if ($line -match '^part (\S+) (.+)$') {
        $parts += [pscustomobject]@{ Name = $Matches[1]; CargoArgs = $Matches[2] -split ' '; Variables = [ordered]@{} }
    } elseif ($parts.Count -and $line -match '^([A-Z0-9_]+)=(.*)$') {
        $parts[-1].Variables[$Matches[1]] = $Matches[2]
    } else {
        throw "suite-env printed a line that is neither a part nor NAME=VALUE: $line"
    }
}
# A suite with no part, or without the part asked for, must not pass.
if (-not $parts.Count) { throw "suite-env printed no part for $helperArgs" }
if ($Part -and ($parts.Count -ne 1 -or $parts[0].Name -ne $Part)) {
    throw "suite-env printed the parts $($parts.Name -join ', ') for -Part $Part"
}

$failed = $null
function Exit-Run {
    if ($failed.Stop) {
        "stopping the machines after the $($failed.Part) part of the $Suite suite failed"
    } elseif ($failed) {
        "the $($failed.Part) part of the $Suite suite failed with status $($failed.Status)"
    }
    if ($failed) {
        exit $failed.Status
    }
    exit 0
}
foreach ($runPart in $parts) {
    $status = $null
    $stopError = $null
    try {
        foreach ($name in $runPart.Variables.Keys) {
            "$name=$($runPart.Variables[$name])"
            Set-RunVariable $name $runPart.Variables[$name]
        }
        cargo test @($runPart.CargoArgs) --locked -- @TestArgs
        $status = $LASTEXITCODE
    } finally {
        try {
            & (Join-Path $PSScriptRoot 'stop-job-qemu.ps1')
        } catch {
            # Said here, so a run that ends on another exception says it too.
            Write-Warning "stopping the machines the $($runPart.Name) part left failed, so the run ends: $_"
            $stopError = $_
        }
        # The next part gets only its own variables.
        Restore-RunVariables
    }
    if ($status -and -not $failed) {
        $failed = [pscustomobject]@{ Part = $runPart.Name; Status = $status }
    }
    # Machines left running would share the next part's host and cache, so the run ends here.
    if ($stopError) {
        if (-not $failed) { $failed = [pscustomobject]@{ Part = $runPart.Name; Status = 1; Stop = $true } }
        Exit-Run
    }
}
Exit-Run
