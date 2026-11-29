# The first-logon script of the base build: run once from the answer disk by Setup's FirstLogonCommands, as the
# administrator `user` (elevated), in Windows PowerShell 5.1. It reports through the serial port (lib.ps1) and ends the
# VM: DEVVM-BASE-DONE and a shutdown, or DEVVM-BASE-FAILED and a shutdown, so a failure is never read as a Setup reboot.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
. (Join-Path $PSScriptRoot 'lib.ps1')

$devvm = @@DEVVM_DIR@@
$scripts = 'C:\Program Files\devvm'
$sshd = 'C:\Program Files\OpenSSH'
$ssh = 'C:\ProgramData\ssh'
$pwsh = @@PWSH_EXE@@
$pwshDir = Split-Path -Parent $pwsh
$brokerExe = @@BROKER_EXE@@
$brokerDir = Split-Path -Parent $brokerExe
$work = Join-Path $env:TEMP 'devvm-dl'

# Downloads and checks the sha256 before anything is extracted or run: a truncated exe started from a console waits on a
# dialog nobody sees.
function Get-Pinned([string]$Url, [string]$Sha256, [string]$To) {
    Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $To
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $To).Hash.ToLowerInvariant()
    if ($actual -ne $Sha256) { throw "sha256 of $Url is $actual, expected $Sha256" }
}

# Only SYSTEM and Administrators, as sshd demands of its files.
function Protect-File([string]$Path) {
    icacls.exe $Path /inheritance:r /grant '*S-1-5-18:F' /grant '*S-1-5-32-544:F' | Out-Null
    Assert-Exit "icacls on $Path"
}

# The boot task's host-key descriptor, owned by Administrators: `sshd -T` rejects the key as ssh-keygen leaves it, owned
# by `user` with a grant to `user`, as too open.
function Protect-HostKey([string]$Path) {
    $security = New-ProtectedFileSecurity
    $security.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    [IO.File]::SetAccessControl($Path, $security)
}

# `install` exits 0 after an unfinished step and reports it only on stderr. The stopped-sshd notice is expected.
function Install-Broker([string]$Exe) {
    # Windows PowerShell 5.1 under `Stop` ends the script at the first line of a redirected stderr.
    $ErrorActionPreference = 'Continue'
    $operational = 'Microsoft-Windows-TaskScheduler/Operational'
    & wevtutil.exe sl $operational /e:true
    $started = Get-Date
    Send-Line "DEVVM-DIAG=install started $($started.ToString('o'))"
    $said = @(& $Exe install 2>&1)
    $ErrorActionPreference = 'Stop'
    Send-Line "DEVVM-DIAG=install returned $((Get-Date).ToString('o')) status $LASTEXITCODE"
    $ids = 100, 101, 102, 103, 106, 110, 129, 140, 141, 200, 201, 203
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = $operational; StartTime = $started.AddMinutes(-1); Id = $ids } -ErrorAction SilentlyContinue |
        Where-Object { $_.Message -like '*ssh-broker-install-sshd*' } | Sort-Object TimeCreated)
    Send-Line "DEVVM-DIAG=$($events.Count) Task Scheduler events for ssh-broker-install-sshd"
    foreach ($e in $events) {
        Send-Line "DEVVM-DIAG=$($e.TimeCreated.ToString('o')) id $($e.Id): $($e.Message -replace '\s+', ' ')"
    }
    foreach ($line in $said) { Send-Line "DEVVM-DIAG=said: $line" }
    Assert-Exit 'ssh-broker install' $said
    $warnings = @($said | Where-Object { $_ -is [Management.Automation.ErrorRecord] } | ForEach-Object { "$_" } |
        Where-Object { $_ -ne 'sshd is not running; it reads the change when it starts' })
    if ($warnings.Count -gt 0) { throw "ssh-broker install warned: $($warnings -join ' | ')" }
}

$failed = $false
try {
    Send-Line "DEVVM-PROGRESS=first logon: $(whoami.exe) session $([Diagnostics.Process]::GetCurrentProcess().SessionId)"
    New-Item -ItemType Directory -Force -Path $work | Out-Null

    # Where the guest's own files live. The data directory is shared by SYSTEM and `user`, so its ACL is explicit.
    New-Item -ItemType Directory -Force -Path $devvm, $scripts | Out-Null
    icacls.exe $devvm /inheritance:r /grant '*S-1-5-18:(OI)(CI)F' /grant '*S-1-5-32-544:(OI)(CI)F' /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
    Assert-Exit "icacls on $devvm"
    foreach ($name in 'lib.ps1', 'boot-task.ps1', 'eb-runner.ps1') {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $name) -Destination $scripts -Force
    }
    # The native helper the scripts load: compiled here, once, so that no request and no boot compiles it.
    Add-Type -TypeDefinition (Get-Content -LiteralPath (Join-Path $PSScriptRoot @@NATIVE_SOURCE@@) -Raw) -OutputAssembly (Join-Path $scripts @@NATIVE_DLL@@)

    # The account: an administrator (by SID, never by the group's localized name) whose password never expires.
    $member = Get-LocalGroupMember -SID S-1-5-32-544 | Where-Object { $_.Name -like '*\user' }
    if (-not $member) { Add-LocalGroupMember -SID S-1-5-32-544 -Member 'user' }
    Set-LocalUser -Name 'user' -PasswordNeverExpires $true
    net.exe accounts /maxpwage:unlimited | Out-Null
    Assert-Exit 'net accounts'
    # `PasswordNeverExpires` is no property of LocalUser; the CIM class says it.
    if ((Get-CimInstance Win32_UserAccount -Filter "Name='user'").PasswordExpires -ne $false) { throw 'the password of user can expire' }

    # Autologon stays on with no logon count, so an interactive session exists at every boot. Its domain is the local
    # machine (`.`), not the computer's name at the build: each instance renames the computer at its first boot.
    $winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
    Set-ItemProperty -Path $winlogon -Name AutoAdminLogon -Value '1'
    Set-ItemProperty -Path $winlogon -Name DefaultDomainName -Value '.'
    Remove-ItemProperty -Path $winlogon -Name AutoLogonCount -ErrorAction SilentlyContinue

    # No sleep, hibernation (which also ends Fast Startup), lock screen or update restarts; the power button shuts down.
    powercfg.exe /h off
    Assert-Exit 'powercfg /h off'
    powercfg.exe /change standby-timeout-ac 0
    Assert-Exit 'powercfg standby-timeout'
    powercfg.exe /change monitor-timeout-ac 0
    Assert-Exit 'powercfg monitor-timeout'
    powercfg.exe /setacvalueindex SCHEME_CURRENT SUB_BUTTONS PBUTTONACTION 3
    Assert-Exit 'powercfg PBUTTONACTION'
    powercfg.exe /setactive SCHEME_CURRENT
    Assert-Exit 'powercfg /setactive'
    New-Item -Force -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization' | Out-Null
    Set-ItemProperty -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization' -Name NoLockScreen -Value 1 -Type DWord
    New-Item -Force -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' | Out-Null
    Set-ItemProperty -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' -Name NoAutoRebootWithLoggedOnUsers -Value 1 -Type DWord

    Send-Line 'DEVVM-PROGRESS=installing OpenSSH'
    Get-Pinned @@OPENSSH_URL@@ @@OPENSSH_SHA256@@ "$work\openssh.zip"
    Expand-Archive -LiteralPath "$work\openssh.zip" -DestinationPath "$work\openssh" -Force
    Move-Item -LiteralPath (Get-ChildItem "$work\openssh" -Directory | Select-Object -First 1).FullName -Destination $sshd
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$sshd\install-sshd.ps1"
    Assert-Exit 'install-sshd.ps1'
    # A folder moved from the temp directory keeps that ACL, and sftp-server.exe then cannot start for `user`.
    icacls.exe $sshd /reset /T /C /Q | Out-Null
    Assert-Exit "icacls /reset on $sshd"
    # The boot task starts sshd, after the seed is in place and the agent is up.
    Set-Service -Name sshd -StartupType Manual
    New-NetFirewallRule -Name devvm-sshd -DisplayName 'devvm sshd' -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 -Profile Any | Out-Null
    New-Item -ItemType Directory -Force -Path $ssh | Out-Null
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'sshd_config') -Destination "$ssh\sshd_config" -Force
    Protect-File "$ssh\sshd_config"

    Send-Line 'DEVVM-PROGRESS=installing PowerShell'
    Get-Pinned @@POWERSHELL_URL@@ @@POWERSHELL_SHA256@@ "$work\pwsh.zip"
    Expand-Archive -LiteralPath "$work\pwsh.zip" -DestinationPath $pwshDir -Force
    # The zip puts nothing on PATH: the commands devvm runs name `pwsh`, and the agent that starts in a later boot reads
    # the machine value.
    $machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    if (($machinePath -split ';') -notcontains $pwshDir) {
        [Environment]::SetEnvironmentVariable('Path', "$machinePath;$pwshDir", 'Machine')
    }

    Send-Line 'DEVVM-PROGRESS=installing ssh-broker'
    Get-Pinned @@SSH_BROKER_URL@@ @@SSH_BROKER_SHA256@@ "$work\ssh-broker.exe"
    # `install` refuses an install directory it did not make, so the config goes in after it. It starts the agent in
    # this session. Its sshd step runs `sshd -T`, which fails without a host key; the keys are temporary, as an
    # instance's comes from its seed.
    if (Test-Path -LiteralPath $brokerDir) { Remove-Item -LiteralPath $brokerDir -Recurse -Force }
    & "$sshd\ssh-keygen.exe" -A
    Assert-Exit 'ssh-keygen -A'
    Protect-HostKey "$ssh\ssh_host_ed25519_key"
    Install-Broker "$work\ssh-broker.exe"
    Get-ChildItem -LiteralPath $ssh -Filter 'ssh_host_*' -Force | Remove-Item -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'broker-config.yaml') -Destination "$brokerDir\config.yaml" -Force

    # The boot task (every boot, as SYSTEM) and the elevated helper's task (started once per request, as `user` with the
    # highest privileges and an interactive token; its request id is the task's first argument). The account is named by
    # its SID: a name would carry the computer's name at the build.
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    $bootAction = New-ScheduledTaskAction -Execute $pwsh -Argument ('-NoProfile -NonInteractive -File "' + $scripts + '\boot-task.ps1"')
    Register-ScheduledTask -TaskName 'devvm-boot' -Action $bootAction -Trigger (New-ScheduledTaskTrigger -AtStartup) -Settings $settings `
        -Principal (New-ScheduledTaskPrincipal -UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest) | Out-Null
    $helperSettings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances Parallel
    $helperAction = New-ScheduledTaskAction -Execute $pwsh -Argument ('-NoProfile -NonInteractive -File "' + $scripts + '\eb-runner.ps1" $(Arg0)')
    New-Item -ItemType Directory -Force -Path @@EB_ROOT@@ | Out-Null
    $userSid = ([Security.Principal.NTAccount]::new('user')).Translate([Security.Principal.SecurityIdentifier]).Value
    Register-ScheduledTask -TaskName @@EB_TASK@@ -Action $helperAction -Settings $helperSettings `
        -Principal (New-ScheduledTaskPrincipal -UserId $userSid -LogonType Interactive -RunLevel Highest) | Out-Null

    # Setup adds a Recovery partition behind C:, which stops the boot task growing C: into a larger instance disk, so
    # remove it. Storage cmdlets, not diskpart: its text is localized. reagentc's exit code is logged only; the
    # no-partition-after-C: check is the gate.
    reagentc.exe /disable
    Send-Line "DEVVM-PROGRESS=reagentc /disable exited $LASTEXITCODE"
    $system = Get-Partition -DriveLetter C
    $recoveryType = '{de94bba4-06d1-4d40-a16a-bfd50179d6ac}'
    Get-Partition -DiskNumber $system.DiskNumber | Where-Object { $_.Offset -gt $system.Offset -and $_.GptType -eq $recoveryType } |
        Remove-Partition -Confirm:$false
    $behind = @(Get-Partition -DiskNumber $system.DiskNumber | Where-Object { $_.Offset -gt $system.Offset })
    if ($behind.Count -gt 0) {
        throw "a partition follows C:: $(($behind | ForEach-Object { "type $($_.GptType), $($_.Size) bytes" }) -join '; ')"
    }

    # The license, read as numbers and identifiers. A system no product has a key for (a retail install nobody
    # activated) has no row: that is a read too, and is sent as null.
    # A fresh evaluation reads "grace time expired" (0xC004F009) until Windows activates it, which it does online
    # shortly after the first logon. The guest reads the family only to decide whether to activate: the host says whether
    # this image is an evaluation, and a license family ending in Eval says so too (the rule of `names_an_evaluation`
    # in iso/wim.rs). Activating one here, synchronously, makes the read its own state; the host decides the expiry.
    # What the activation came to is sent with the read.
    $filter = "PartialProductKey IS NOT NULL AND ApplicationId='55c92734-d682-4d71-983e-d6ec3f16059f'"
    $product = Get-CimInstance SoftwareLicensingProduct -Filter $filter | Select-Object -First 1
    $outcome = $null; $message = $null; $native = $null; $status = $null; $returned = $null
    if ($product -and $product.LicenseStatus -ne 1 -and (@@!EVALUATION@@ -or $product.LicenseFamily -like '*Eval')) {
        Send-Line 'DEVVM-PROGRESS=activating Windows'
        try {
            $returned = ($product | Invoke-CimMethod -MethodName Activate -ErrorAction Stop).ReturnValue
            if ($null -eq $returned) {
                $outcome = 'failed'
                $message = 'Activate gave no return value'
            } elseif ($returned -eq 0) {
                $outcome = 'succeeded'
                $returned = $null
            } else {
                $outcome = 'failed'
                $returned = [int64]$returned
            }
        } catch {
            $exception = $_.Exception
            $outcome = 'failed'
            # One line: the serial channel ends a message at a line break.
            $message = ($exception.Message -replace '[\r\n]', ' ').Trim()
            # The codes are a CimException's; any other exception has none.
            if ($exception.PSObject.Properties['NativeErrorCode']) { $native = [string]$exception.NativeErrorCode }
            if ($exception.PSObject.Properties['StatusCode']) { $status = [int64]$exception.StatusCode }
        }
        $product = Get-CimInstance SoftwareLicensingProduct -Filter $filter | Select-Object -First 1
    }
    # The account is flat fields: Windows PowerShell 5.1 does not serialize a nested table as plain scalars.
    $json = if ($product) {
        $product | Select-Object -Property LicenseStatus, GracePeriodRemaining, Description, LicenseFamily,
            @{ n = 'ActivationOutcome'; e = { $outcome } },
            @{ n = 'ActivationMessage'; e = { $message } },
            @{ n = 'ActivationNativeErrorCode'; e = { $native } },
            @{ n = 'ActivationStatusCode'; e = { $status } },
            @{ n = 'ActivationReturnValue'; e = { $returned } } |
            ConvertTo-Json -Compress
    } else { 'null' }
    # ASCII only: the serial channel carries no localized text.
    $json = [regex]::Replace($json, '[^\x00-\x7F]', [System.Text.RegularExpressions.MatchEvaluator]{ param($m) '\u{0:x4}' -f [int][char]$m.Value })
    Send-Line "DEVVM-LICENSE=$json"

    Remove-Item -LiteralPath $work -Recurse -Force
    Write-VolumeCache -DriveLetter C
} catch {
    $failed = $true
    Send-Line "DEVVM-BASE-FAILED=$($_ | Out-String)"
}

if (-not $failed) { Send-Line 'DEVVM-BASE-DONE' }
shutdown.exe /s /t 0
