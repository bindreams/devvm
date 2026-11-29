# Stops the QEMU machines that a test step of this job left running. They run from the sidecar in the tests' shared
# cache, a `devvm-test-cache` directory that only the tests make; the path, not the name, picks them. For a hosted
# runner, where no other job shares the machine.
$ErrorActionPreference = 'Stop'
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
            $null = $process.Handle
        } catch {
            # A machine that ended since the listing is what the script is for; any other failure fails the step. An ended
            # process cannot be opened to ask, so its id is looked up again.
            if (Get-Process -Id $process.Id -ErrorAction Ignore) { throw }
            return
        }
        if (-not (Test-InCache $process.Path)) {
            return
        }
        "stopping $($process.Id): $($process.Path)"
        try {
            $process.Kill()
        } catch {
            # A machine that ended since the listing is what the script is for; any other failure fails the step.
            if (-not $process.HasExited) { throw }
        }
        # The next step starts once the machine is gone, not once it was told to go.
        $process.WaitForExit()
    }
