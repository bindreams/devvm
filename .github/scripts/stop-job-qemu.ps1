# Stops the QEMU machines that a test run left running. They run from the sidecar in the tests' shared
# cache, a `devvm-test-cache` directory that only the tests make; the path, not the name, picks them. For a hosted
# runner, where no other job shares the machine, and the dev guest, where one suite runs at a time.
$ErrorActionPreference = 'Stop'
# Whether the process with this id, read without a handle, runs from the cache now: an id may have been reused since the
# listing.
function Test-StillInCache([int]$Id) {
    $now = Get-CimInstance Win32_Process -Filter "ProcessId = $Id"
    $now -and (Test-InCache $now.ExecutablePath)
}
function Test-InCache([string]$Path) {
    $Path -and $Path.Contains('\devvm-test-cache\', [StringComparison]::OrdinalIgnoreCase)
}
Get-CimInstance Win32_Process -Filter "Name LIKE 'qemu-system-%'" |
    Where-Object { Test-InCache $_.ExecutablePath } |
    ForEach-Object {
        # The listing holds no handle, so its id may be another process's by now. Reading Handle first opens one that the
        # object keeps, and Windows does not reuse an id while a handle to it is open: the path read by id after it, the
        # kill and the wait all reach the process the handle holds.
        $process = Get-Process -Id $_.ProcessId -ErrorAction Ignore
        if (-not $process) { return }
        try {
            # The getter called as a method: read as a property, a failure to open gives `$null` and no error.
            $null = $process.get_Handle()
        } catch {
            # The machine may have ended since the listing, and its id been reused. Only a process still running from the
            # cache is a real failure.
            if (Test-StillInCache $process.Id) { throw }
            return
        }
        # A method again: the `Path` property gives `$null` and no error where the modules cannot be read.
        try {
            $path = $process.get_MainModule().FileName
        } catch {
            if (Test-StillInCache $process.Id) { throw }
            return
        }
        if (-not (Test-InCache $path)) {
            return
        }
        "stopping $($process.Id): $path"
        try {
            $process.Kill()
        } catch {
            # A machine that ended since the listing is what the script is for; any other failure fails the script.
            if (-not $process.HasExited) { throw }
        }
        # The script goes on once the machine is gone, not once it was told to go.
        $process.WaitForExit()
    }
