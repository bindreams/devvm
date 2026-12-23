# The boot task: PowerShell 7 as SYSTEM, at every boot. It names the computer after the instance, applies the instance's
# seed, makes C: as large as the disk, and starts sshd last, once the agent of ssh-broker answers.
# sshd is a Manual service, so a failed step leaves it stopped (fail closed).
$ErrorActionPreference = 'Stop'
@@!UTF8_OUTPUT@@
. (Join-Path $PSScriptRoot 'lib.ps1')
Add-Type -LiteralPath (Join-Path $PSScriptRoot @@NATIVE_DLL@@)

$root = @@EB_ROOT@@
$bootIdFile = @@BOOT_ID_FILE@@
# The name the last boot restarted for: a boot that still has another name finds that the rename did not take.
$renamedFile = Join-Path @@DEVVM_DIR@@ 'renamed-to'
$ssh = 'C:\ProgramData\ssh'
# The seed's files for sshd, each with its name in $ssh.
$seed = [ordered]@{ @@!SEED_SSHD_TABLE@@ }
# The seed's members after its marker.
$seedNames = @(@@SEED_META@@) + @($seed.Keys)

# A file's bytes on the disk, whole or not at all: a temp file next to it, created with its ACL (nothing inherited, so no
# one else can open it and no byte is written before the ACL holds), flushed to the disk, then renamed over the target,
# and the directory flushed. SYSTEM and Administrators get full control (New-ProtectedFileSecurity); the SIDs in
# $ReadSids may read.
function Write-Whole([string]$Target, [byte[]]$Bytes, [string[]]$ReadSids = @()) {
    $temp = "$Target.devvm-tmp"
    $rights = [Security.AccessControl.FileSystemRights]
    $security = New-ProtectedFileSecurity $ReadSids
    # A temp file left by a boot that was cut short has its own ACL: it is removed, never reused.
    [IO.File]::Delete($temp)
    $stream = [IO.FileSystemAclExtensions]::Create([IO.FileInfo]::new($temp), [IO.FileMode]::CreateNew, $rights::Write, [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $security)
    try { $stream.Write($Bytes, 0, $Bytes.Length); $stream.Flush($true) } finally { $stream.Dispose() }
    [IO.File]::Move($temp, $Target, $true)
    [Devvm.Disk]::FlushDirectory((Split-Path -Parent $Target))
}

# Restarts now, retrying while the system refuses as not ready (21, 1722, 1190; each distinct status logged once). Any
# other refusal ends the boot. 1190 means a shutdown is scheduled: it is aborted, then the request is retried. One
# already in progress (1115) counts as accepted. Status codes, not localized text, are read.
function Restart-Now {
    $seen = @()
    while ($true) {
        shutdown.exe /r /f /t 0 | Out-Null
        $status = $LASTEXITCODE
        if ($status -in 0, 1115) { return }
        if ($status -notin 21, 1722, 1190) { throw "shutdown.exe /r ended with status $status" }
        if ($status -notin $seen) {
            Send-Line "DEVVM-RESTART-REFUSED=$status"
            $seen += $status
        }
        if ($status -eq 1190) { shutdown.exe /a | Out-Null }
        Start-Sleep -Milliseconds 200
    }
}

# Whether Windows says that no restart or shutdown is scheduled or under way. Only a request for one tells: it is refused
# when one is due. One that is accepted, with the longest delay there is (10 years), is taken back. Windows that is going
# down may refuse with any status, or not start a process at all, so no other answer means that none is due.
function Test-NoShutdownDue {
    try {
        shutdown.exe /r /t 315360000 | Out-Null
        # Not ready, as in Restart-Now.
        while ($LASTEXITCODE -in 21, 1722) {
            Start-Sleep -Milliseconds 200
            shutdown.exe /r /t 315360000 | Out-Null
        }
        if ($LASTEXITCODE -ne 0) { return $false }
        shutdown.exe /a | Out-Null
        return $LASTEXITCODE -eq 0
    } catch { return $false }
}

# Sends the failure that ended the task: as a warning, and then, when the guest is not going down, as the final line, at
# which the host gives up on the guest. A shutdown can be the cause, and then the next boot runs the task again.
function Send-Failure([string]$Failure) {
    Send-Line "DEVVM-WARNING=$Failure"
    if (Test-NoShutdownDue) { Send-Line "@@!BOOT_TASK_FAILED@@$Failure" }
}

# The pending computer name on the disk: Rename-Computer writes it to the registry, which is flushed lazily.
function Save-ComputerName {
    $names = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\ComputerName\ComputerName')
    try { $names.Flush() } finally { $names.Dispose() }
}

# The seed's files by name, read from devvm's seed archive on a raw disk. With no file system on it, Windows gives the
# disk no volume, and only an administrator can open the disk itself. The seed disk is the one whose archive starts
# with the member $marker. It is read into memory, since a raw disk reads only whole sectors. Nothing while no disk holds
# the seed. A failure to list the disks or to read one may pass, so the caller polls again: each distinct one is sent
# once, and the caller keeps $Unread across polls.
function Read-Seed([string[]]$Names, [Collections.Generic.HashSet[string]]$Unread) {
    $marker = @@SEED_MARKER@@
    try { $disks = @(Get-Disk -ErrorAction Stop) } catch {
        $failure = "the disks cannot be listed: $($_.Exception.Message)"
        if ($Unread.Add($failure)) { Send-Line "DEVVM-WARNING=$failure" }
        return
    }
    foreach ($disk in $disks) {
        $image = $null
        $stream = $null
        try {
            $stream = [IO.FileStream]::new($disk.Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite, 0)
            # A tar header is 512 bytes.
            if ($disk.LogicalSectorSize -lt 512 -or $disk.Size -lt $disk.LogicalSectorSize) {
                throw [IO.IOException]::new("Windows reports $($disk.Size) bytes in sectors of $($disk.LogicalSectorSize)")
            }
            $sector = [byte[]]::new($disk.LogicalSectorSize)
            $stream.ReadExactly($sector, 0, $sector.Length)
            # A member's name is the first 100 bytes of its header, padded with NULs.
            if ([Text.Encoding]::ASCII.GetString($sector, 0, 100).TrimEnd([char]0) -ceq $marker) {
                $image = [byte[]]::new($disk.Size)
                $stream.Position = 0
                $stream.ReadExactly($image, 0, $image.Length)
            }
        } catch [IO.IOException], [UnauthorizedAccessException] {
            $failure = "the disk $($disk.Path): $($_.Exception.Message)"
            if ($Unread.Add($failure)) { Send-Line "DEVVM-WARNING=$failure" }
            continue
        } finally {
            if ($stream) { $stream.Dispose() }
        }
        if ($image) { return , (Read-SeedArchive $image $Names) }
    }
}

# The files of the seed archive $Image by name: an empty first member, then each of $Names once as a regular file. Any
# other archive is refused, so nothing of it is applied.
function Read-SeedArchive([byte[]]$Image, [string[]]$Names) {
    $regular = [Formats.Tar.TarEntryType]::RegularFile
    $reader = [Formats.Tar.TarReader]::new([IO.MemoryStream]::new($Image, $false))
    $first = $reader.GetNextEntry($false)
    if ($first.EntryType -ne $regular -or $first.Length -ne 0) { throw "the seed's first member, $($first.Name), is not an empty file" }
    $files = [Collections.Generic.Dictionary[string, byte[]]]::new([StringComparer]::Ordinal)
    while ($null -ne ($entry = $reader.GetNextEntry($false))) {
        $name = $entry.Name
        if ($name -cnotin $Names) { throw "the seed holds a member devvm does not write: $name" }
        if ($files.ContainsKey($name)) { throw "the seed holds $name twice" }
        if ($entry.EntryType -ne $regular) { throw "the seed's member $name is not a file" }
        $bytes = [byte[]]::new($entry.Length)
        if ($bytes.Length -gt 0) { $entry.DataStream.ReadExactly($bytes, 0, $bytes.Length) }
        $files[$name] = $bytes
    }
    foreach ($name in $Names) {
        if (-not $files.ContainsKey($name)) { throw "the seed has no $name" }
    }
    , $files
}

# Names the computer after the `local-hostname` of the seed's meta.json, $Meta. A name takes effect at a restart: a
# computer with another name is renamed and restarted, and the result is $true (the boot ends there). The result is the
# function's only output. $Marker holds the name the last boot restarted for.
function Set-ComputerNameFromSeed([byte[]]$Meta, [string]$Marker) {
    $hostname = ([Text.Encoding]::UTF8.GetString($Meta) | ConvertFrom-Json).'local-hostname'
    if (-not $hostname) { throw "the seed's meta.json has no local-hostname" }
    if ($env:COMPUTERNAME -eq $hostname) { return $false }
    if ((Test-Path -LiteralPath $Marker) -and ((Get-Content -LiteralPath $Marker -Raw) -eq $hostname)) {
        throw "the computer is still named $env:COMPUTERNAME after the rename to $hostname and a restart"
    }
    $null = Rename-Computer -NewName $hostname -Force
    # The pending name is on the disk before the marker says a restart is owed for it.
    $null = Save-ComputerName
    $null = Write-Whole $Marker ([Text.Encoding]::UTF8.GetBytes($hostname))
    $null = Send-Line "DEVVM-RENAMED=$hostname"
    $null = Restart-Now
    return $true
}

@@!EB_REMOVE_REQUEST@@
# What the last boot left in the root: no caller survives a boot, so every request is stale. Each is tried once; one that
# stays is a warning, never a failed boot, and the next runner's sweep takes it.
function Remove-StaleRequests([string]$Root) {
    try {
        # Only a root that is not there is quiet: one that cannot be read is a warning.
        try { $leftovers = [IO.Directory]::GetFileSystemEntries((Get-Verbatim $Root)) }
        catch [IO.DirectoryNotFoundException] { return }
        foreach ($leftover in $leftovers) {
            try {
                Remove-Request $leftover -Once
                if ([IO.File]::Exists($leftover) -or [IO.Directory]::Exists($leftover)) { Send-Line "DEVVM-WARNING=a leftover is still there after one try: $leftover" }
            }
            catch {
                Send-Line "DEVVM-WARNING=a leftover could not be removed: $leftover`: $($_.Exception.Message)"
            }
        }
    }
    catch {
        Send-Line "DEVVM-WARNING=the leftovers could not be listed: $($_.Exception.Message)"
    }
}

# Whether the agent of `user` accepts a connection on its socket, which is in the user's profile (found by SID: the
# profile list names it). `user` is an administrator, so the agent runs at High and binds in the elevated folder. A
# connect that succeeds is the condition under which the shim does not fail open.
function Test-AgentSocket([string]$Sid) {
    $profile = (Get-ItemProperty -LiteralPath "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$Sid" -ErrorAction SilentlyContinue).ProfileImagePath
    if (-not $profile) { return $false }
    $socket = [Net.Sockets.Socket]::new([Net.Sockets.AddressFamily]::Unix, [Net.Sockets.SocketType]::Stream, [Net.Sockets.ProtocolType]::Unspecified)
    try {
        $socket.Connect([Net.Sockets.UnixDomainSocketEndPoint]::new((Join-Path $profile 'AppData\Local\ssh-broker-elevated\agent.sock')))
        return $true
    } catch [Net.Sockets.SocketException] {
        return $false
    } finally {
        $socket.Dispose()
    }
}

try {
    Remove-StaleRequests $root

    # The disk may appear after the boot has started.
    $unread = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    while (-not ($files = Read-Seed $seedNames $unread)) { Start-Sleep -Milliseconds 200 }

    # A boot that renames restarts and ends here: the seed, the boot id and sshd are the next boot's, which has the name.
    $restarting = Set-ComputerNameFromSeed $files[@@SEED_META@@] $renamedFile
    if ($restarting -isnot [bool]) { throw "Set-ComputerNameFromSeed answered $restarting, not a bool" }
    if ($restarting) { exit 0 }

    New-Item -ItemType Directory -Force -Path $ssh | Out-Null
    foreach ($name in $seed.Keys) {
        $target = Join-Path $ssh $seed[$name]
        Write-Whole $target $files[$name]
        Send-Line "DEVVM-SEED-WRITTEN=$name"
    }
    # This boot's id, before sshd starts, so that any command that reaches the guest reads it.
    $bytes = [byte[]]::new(16)
    [Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    Write-Whole $bootIdFile ([Text.Encoding]::ASCII.GetBytes([Convert]::ToHexString($bytes).ToLowerInvariant())) @('S-1-5-32-545')

    # C: as large as the disk. No partition follows it, so it can grow; a C: that is as large as the disk needs nothing.
    $largest = (Get-PartitionSupportedSize -DriveLetter C).SizeMax
    if ($largest - (Get-Partition -DriveLetter C).Size -ge 1MB) { Resize-Partition -DriveLetter C -Size $largest }

    # No cap: if autologon fails the agent never comes and the host's boot bound ends the wait.
    $sid = ([Security.Principal.NTAccount]::new('user')).Translate([Security.Principal.SecurityIdentifier]).Value
    while (-not (Test-AgentSocket $sid)) { Start-Sleep -Milliseconds 200 }

    Start-Service -Name sshd
} catch {
    Send-Failure ($_ | Out-String)
    exit 1
}
