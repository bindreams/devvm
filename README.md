# devvm

Disposable virtual machines for tests: recipes, a layer cache, and QEMU (Apple's Virtualization.framework for macOS
guests).

## Install

devvm runs these guests with hardware acceleration:

| Host                                 | Linux guests | Windows guests           | macOS guests |
| ------------------------------------ | ------------ | ------------------------ | ------------ |
| Windows x86_64                       | amd64        | amd64, from an x64 ISO   | no           |
| Apple-silicon Mac, macOS 27 or later | arm64        | arm64, from an arm64 ISO | arm64        |
| Apple-silicon Mac, macOS 26          | arm64        | arm64, from an arm64 ISO | no           |

### Prerequisites on Windows

- Rust 1.89 or newer with the MSVC toolchain (`stable-x86_64-pc-windows-msvc`) as the default (on Windows, QEMU
  is published for that target only), and the Visual Studio Build Tools (C++ workload) it needs to link and to compile
  its C dependencies. No CMake or NASM is needed.
- Hardware virtualization turned on in the firmware (or nested virtualization, if the PC is itself a VM).
- The Windows Hypervisor Platform: in an elevated PowerShell,
  `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform`, then restart.
- `git` and OpenSSH's `ssh` on `PATH`.

### Prerequisites on a Mac

- Apple's Command Line Tools, which bring the linker, the C compiler and `git`: `xcode-select --install`. `ssh` comes
  with macOS.
- Rust 1.89 or newer from [rustup](https://rustup.rs), with `aarch64-apple-darwin` as the default host (on a Mac,
  QEMU and devvm's macOS VM helper are published for that target only).

### Installing and checking devvm

Install from `main`:

```sh
cargo install --git https://github.com/bindreams/devvm --locked devvm-cli
```

This puts `devvm` (`devvm.exe` on Windows) in `~/.cargo/bin`. A cold build takes about one minute on a 32-core machine.
Running the same command again installs the newer `main`.

Check the host:

```sh
devvm doctor
```

`doctor` prints one `pass` or `fail` line per check (accelerator, free space, `ssh`, `git`, QEMU, and on a Mac the
macOS VM helper) and exits 125 if any failed, or prints an error and exits 125 if it cannot find devvm's directories. It
downloads nothing: QEMU and the helper are downloaded on first use.

On a Mac, the `macos guests` line always passes and says which macOS the host runs. Below macOS 27 it says that macOS
guests need macOS 27.

`devvm --help` lists the commands.

### Older versions of macOS

devvm's QEMU needs macOS 26 or later. On an older macOS, `devvm doctor` fails its `qemu` line, and `build`, `up` and
`run` of a Linux or Windows guest refuse before they download anything, unless `~/.config/devvm/config.yaml` names a
QEMU of your own:

```yaml
qemu:
  path: /Users/you/qemu/bin
```

`path` is the absolute path of the directory that holds `qemu-img` and `qemu-system-aarch64`. QEMU's firmware must be in
a directory named `share`, inside that directory or beside it.

## Usage

Each instance has a name: 1 to 63 of the ASCII letters, digits and `-`, starting and ending with a letter or digit,
not a Windows device name (`con`, `nul`, `com1`, ...), and lowercased (`--name Dev` makes `dev`). `up` builds a guest
from a recipe, starts it and prints its name; `ssh`, `cp`, `stop`, `start` and `rm` take that name.

A guest's hostname is `devvm-` plus the first 8 hex digits of the instance id (`devvm-0a1b2c3d`; `ls` shows it as
HOSTNAME), not the name. It is set at first boot and kept across `stop`/`start`; a Windows guest restarts once to take
it. Two instances collide with chance 2^-32; devvm does not check. A Windows instance made before this version does not
start: `rm` it and `up` again.

The examples work in Terminal on a Mac and in Git Bash on Windows; `blob.bin` stands for any file of yours. Git Bash
rewrites arguments that look like paths (`/tmp/x`, `/c`), also after `--`: set `MSYS_NO_PATHCONV=1` for such a command,
and write its local paths as `C:/x` or relative ones.

### A Linux guest

The guest account of the embedded `ubuntu-24.04` is `user`, with passwordless `sudo`.

```sh
devvm up ubuntu-24.04 --name dev
devvm ssh dev
devvm ssh dev -- uname -a
devvm cp blob.bin dev:blob.bin
devvm cp dev:blob.bin blob.back
devvm ls
devvm stop dev
devvm start dev
devvm rm dev
```

- A command that needs a guest (`up`, `run` or `build`) downloads QEMU and the guest image the first time, with
  progress on stderr. For `up` and `run`, `--cpus` and `--memory` size the guest and `--network none` cuts it off from
  the internet. The guest has the host's architecture unless `--arch` (also for `build`) names the other one: `arm64`
  on a PC and `amd64` on a Mac run under software emulation, slowly.
- `ssh` with no command opens a login shell. `devvm ssh dev -- <command>` runs one command and exits with its status.
- The words after `--` are one argv, not a shell string, and nothing in them is expanded by the guest: `-- 'a; b'`
  looks for a program named `a; b` and exits 127. For a pipeline, `~` or `$HOME`, run a shell:
  `devvm ssh dev -- bash -c 'cd ~/proj && ls'`. `devvm run` takes its command the same way.
- `cp` takes `INSTANCE:PATH` on one side and a local path on the other. A relative guest path starts in the user's
  home. `devvm cp --help` lists the names it cannot carry.
- Between a Linux or macOS host and guest, a file or directory that `cp` creates gets the source's permission bits
  (read, write and execute for owner, group and others) less the destination's umask, as `scp` and `rsync` do. A
  private file (0600) or directory (0700) stays private. Setuid, setgid and sticky bits are not copied.
- On Linux, inside a setgid directory whose group you are not in, a created directory loses the setgid bit if `cp` has
  to change its mode (the umask removes your write or execute bit, or the source lacks a bit of yours that the umask
  left); what is later created in it gets your group. To keep the bit, create the directory first and run `cp` again.
- From a Windows host to a Linux or macOS guest, a file gets 0644 and a directory 0755, less the umask. From a Windows
  guest, a directory gets 0755 and a file 0644, or 0755 when the guest shows it as executable.
- On a Windows host or guest, what `cp` creates gets the ACL that its folder passes down, as Explorer, zip and tar do.
- A copied file replaces the file at its destination and takes the source's bits. A directory that is already there
  keeps its own, and `cp` fails if it is not writable to you: make it writable, or remove it, and rerun. A second copy
  of a tree with read-only directories fails the same way after the first, and can fail the same way if both run at
  once.
- A directory that `cp` creates is writable to you while it is filled, and gets the source's bits after. The missing
  parents of a destination get the default mode, with your write and execute bits added where the umask removed them,
  as `mkdir -p` does. A guest whose SFTP server lacks `lsetstat@openssh.com` leaves a directory with the bits it was
  filled with and warns, naming it (under umask 022, a 0555 directory lands as 0755). Such a guest fails the copy when
  its umask removes your write or execute bit from a directory `cp` creates.
- `cp` finds files and directories by name while it copies. An account that can create or rename entries in or above the
  source or the destination meanwhile can have `cp` read, replace or change the mode and time of anything you could.
  Copy only between places where no other account can do that.
- On a Linux or macOS host whose umask removes the owner's read bit, a copy to the host fails where it creates a
  directory and the umask also removes the write or execute bit, or the source directory lacks one of them.
- `ls` lists the instances created from the current directory; `ls --all` lists every one.
- `stop` keeps the disk; `start` boots it again. The guest's `/tmp` is empty after a restart: keep files under `~`.
- On a Mac, when `devvm run` or `devvm build` is killed, interrupted with Ctrl-C or loses its terminal, its guest runs
  on until the next devvm command, which ends it first.
- `stop` asks the guest to shut down and waits up to 30 seconds for it to power off. `--timeout 2m30s` (or a number of
  seconds, `--timeout 1.5`) sets another limit and `--no-timeout` none; a request that cannot be sent is then still given
  up on after 10 minutes. The time starts once other devvm commands on the instance (a `run`, a `cp`) are done; waiting
  for them has no limit. Finding the VM and asking the guest, over SSH for a macOS guest, are part of it. A guest that is not off in
  time makes `stop` exit 124 and leaves the VM running: a guest that is only slow still powers off, and a second `stop`
  waits for it again.
- After a `stop` that did not see the guest power off (exit 124, `--timeout 0`, or a `stop` that was interrupted), the
  next `start` waits for the guest to power off, then boots it. If the guest is still up after 10 minutes, `start` exits
  125 and leaves the VM running; `stop --kill` ends it. It exits 125 at once when it can ask QEMU and QEMU has stopped
  the VM, as it does when the host's disk is full. `start` does not notice a shutdown begun inside the guest: until the
  guest has powered off, the instance counts as running and `start` does nothing.
- `stop --kill` kills the VM when the time runs out, and still exits 124. It also kills a VM whose guest cannot be asked
  to shut down; when that is for another reason than the time, `stop` exits 125. A guest that was sent the request but
  whose answer was lost, or that an earlier `stop` asked, may be shutting down: `stop`, with or without `--kill`, gives
  it the rest of the time, whether or not it can be asked again. With `--no-timeout` that has no limit.
- `stop --timeout 0` sends the request and exits 0 without waiting for the guest; with `--kill` it sends the request,
  kills the VM at once and exits 124. Sending the request and getting its answer may take up to 20 seconds; a request
  that cannot be sent by then, or whose answer is lost while the guest is still up, exits 125, or 124 with `--kill`.
- macOS runs a macOS guest in a process of its own, which can outlive the VM and still holds the instance's serial log.
  When only that process is left as the time runs out, `stop` exits 124, says so and kills nothing. `stop --timeout 0`
  does that only for a VM that had ended before: when the guest powers off after this `stop` asked it, it exits 0. After a kill, macOS
  gets up to 30 seconds to end it; `stop` then names it in its error, with the exit code it had. In both cases the next
  `start` waits for that process.
- A command that waits for another process on the same instance says
  `waiting for <program> (PID <pid>) on instance <name>`, where `<program>` is the name of the holder's executable.
  Only a holder of the exclusive lock is named (`start`, `stop`, `rm`, and devvm's own cleanup of abandoned
  instances and dead VMs); a holder of `run`, `ssh` or `cp` is not, nor is the one moving an unreadable instance to
  quarantine, and the wait says `another devvm command`. The wait names the holder at the moment it began: a holder
  that has not yet written its record is not named, and the name stays on screen after that holder finishes.

### Output

- stdout carries what a program would read: `ls`, `doctor`, the name `up` prints and the guest's own output. Everything
  devvm says about itself goes to stderr.
- On a terminal, stderr shows progress bars and a task tree. Windows Terminal and the Windows console get bars; mintty
  (Git Bash's own window) and any stream that is not a terminal get one concise line per event.
- A failed step shows its last 20 lines in the error. `-v` (or `DEVVM_VERBOSE=1`) also shows step output and debug
  notes as they happen. A single line of step output longer than 64 KiB is shown and logged in parts, and an escape
  sequence cut by a part boundary can leave stray characters.
- `NO_COLOR` turns colour off. With colour, `pass`, `fail` and `warning:` are coloured, and so is the `devvm-error:`
  prefix of the final error line; piped, that line is plain text.
- Every run writes a log with all the detail to `logs` in the state directory (`~/.local/state/devvm/logs` unless
  `XDG_STATE_HOME` says otherwise, on every OS). A failed command prints `log: <path>` before its error line, with
  `(incomplete: <error>)` after it when a write to the log failed. Only the user can read a log, and logs older than 14
  days are removed when a new one is made, unless their command is still running.
- When a failed command also removes the guest (`run`, `build`, or an `up` that was creating the instance), the serial
  log its error names is a copy, `devvm-...serial.log` in the same `logs` directory, kept as long as a log is.
- `up` and `start` wait for the guest until it is ready. They fail when the VM exits or ten minutes have passed, and the
  error names the serial log and ends with its last lines.
- They also fail as soon as the guest's serial console shows that the boot cannot finish: the firmware is at the UEFI
  shell (nothing to boot: Linux and Windows guests boot through UEFI only), or a Linux kernel has panicked and stopped.
  The error then names that cause.
- Any other stall lasts the ten minutes, such as a boot menu that waits for a key. So does a Windows guest whose boot
  task failed: the error then quotes the failure, in a line that starts with `DEVVM-BOOT-FAILED=`. A Windows arm64
  guest's firmware output is not logged, so there a disk with nothing to boot takes the ten minutes too.
- A disk whose `startup.nsh` boots nothing can take the ten minutes too. A `startup.nsh` that hides (`@`) a program
  which only moves the cursor, before its first shown command, can be taken for the shell's prompt.
- A Ctrl-C or a crash (a panic) can leave the last frame of the progress bars on screen above the error line.

### A project in a recipe

A recipe file ends in `.devvm.yaml`. Save this one as `proj.devvm.yaml` in a git repository: it starts from the embedded
recipe and copies the files git tracks there into the guest (an untracked or ignored file stays behind).

```yaml
from: ubuntu-24.04
steps:
  - copy: { from: git-tracked, to: ~/proj }
```

```sh
devvm run proj.devvm.yaml -- bash -c 'cd ~/proj && ls -R'
```

`run` boots a throwaway guest from the recipe, runs the command, destroys the guest and exits with the command's
status. `devvm up proj.devvm.yaml --name dev` keeps the guest instead. `devvm build proj.devvm.yaml` builds the image
and starts nothing.

Each step's result is cached as a layer: a rerun rebuilds from the first step that changed.

After a step, its temporary guest is shut down. If devvm cannot reach the guest within 10 minutes to ask, or the guest is
not off within 2 hours, its VM is killed, the step is not cached and the build exits 124. The step is cached only if the
guest flushed its disk and the VM's process then ended without a failure; if not, the build fails.

What a recipe file takes (an unknown key is an error):

- `from:` (required) is one of:
  - `ubuntu-24.04`, `macos-27`, `macos-26` or `macos-15`, the embedded recipes;
  - another recipe file, `../base.devvm.yaml`, relative to this file;
  - `{ iso, edition, product-key }`, a Windows ISO (see [Windows ISOs](#windows-isos));
  - `{ url, sha256 }` or `{ url, sha512 }` (exactly one of the two), a Linux cloud image with cloud-init (qcow2 or
    another format `qemu-img` converts); `amd64:` and `arm64:` each take one.
  - `{ ipsw: { url, sha256 } }`, Apple's macOS restore image (see [macOS guests](#macos-guests)).
- `name:` names the recipe; the default is the file name without `.devvm.yaml`.
- `resources:` takes `cpus`, `memory` and `disk`, as `8GiB` or a byte count.
- `steps:` run in order. A step is exactly one of:
  - `run: <script>`, with optional `shell: bash | sh | pwsh | cmd`, `elevated: true` and `cwd: <guest path>`. The
    default shell is `bash` on Linux and macOS and `pwsh` on Windows. Linux and macOS guests refuse `cmd`, and have
    `pwsh` only if an earlier step installs it (`ubuntu-24.04` has none).
  - `copy: { from: git-tracked, to: <guest path>, read-only: true }`. It copies the files git tracks in the repository
    that contains the recipe, as they are on disk; `read-only` is optional. Relative `to` paths and `~` start in the
    user's home.
  - `set: { uac: auto-approve }`, on Windows only.

### A macOS guest

A macOS guest needs a Mac with macOS 27 or later. The guest account is `user`, with passwordless `sudo`.

```sh
devvm up macos-27 --name mac
devvm ssh mac
devvm ssh mac -- sw_vers
devvm cp blob.bin mac:blob.bin
devvm cp mac:blob.bin blob.back
devvm stop mac
devvm start mac
devvm rm mac
```

`macos-26` and `macos-15` are the other macOS recipes. The first command that needs a release downloads it from Apple
(16 to 24 GiB) and installs it; later commands reuse the installed base.

A project's recipe, `proj-mac.devvm.yaml` in its git repository, starts from a macOS release as it does from
`ubuntu-24.04`:

```yaml
from: macos-27
steps:
  - copy: { from: git-tracked, to: ~/proj }
```

```sh
devvm run proj-mac.devvm.yaml -- bash -c 'cd ~/proj && ls -R'
```

[macOS guests](#macos-guests) has the download sizes, the limit of two running guests and what differs between the
releases.

### A Windows guest

`win/windows.devvm.yaml`, from an installer ISO you downloaded ([Windows ISOs](#windows-isos) has the rules for
`edition` and `product-key`):

```yaml
from:
  iso: C:/isos/windows.iso
  edition: Windows 11 IoT Enterprise LTSC 2024
```

On a Mac, `iso` names an arm64 ISO, for example `/Users/you/isos/windows-arm64.iso`.

```sh
devvm up win/windows.devvm.yaml --name win
devvm ssh win -- whoami
devvm ssh win
devvm cp blob.bin win:blob.bin
devvm cp win:blob.bin blob.back
devvm stop win
devvm start win
devvm rm win
```

A project's recipe can start from it and add steps. `proj/proj-win.devvm.yaml`, where `proj/` is the root of the
project's git repository and `win/` sits beside it, outside the repository, because the ISO's path is per user and so
does not belong in a committed recipe:

```yaml
from: ../win/windows.devvm.yaml
steps:
  - copy: { from: git-tracked, to: ~/proj }
```

```sh
devvm run proj/proj-win.devvm.yaml -- pwsh -c 'Get-ChildItem -Recurse -Name ~/proj'
```

- The first command that needs the Windows base builds it from the ISO, which takes minutes. The build downloads the
  virtio drivers from fedorapeople.org (about 0.9 GB) and OpenSSH, PowerShell 7 and ssh-broker from github.com. Later
  commands reuse the base. An evaluation edition's base is rebuilt from the ISO 10 days before its evaluation ends; a
  base built with a product key does not expire.
- `ssh win` opens PowerShell 7; the home (`~`, and where relative guest paths start) is the user's profile.
- A `cmd` builtin such as `dir` is not a program: `devvm ssh win -- dir` exits 127 (it is also a PowerShell alias: run
  it through `pwsh -c`). For `cmd`'s, use `MSYS_NO_PATHCONV=1 devvm ssh win -- cmd /c dir`.
- [Windows guests](#windows-guests) has how programs, shells, paths and `copy` work in a Windows guest.

## Windows ISOs

A recipe starts a Windows guest from an installer ISO you downloaded:

```yaml
from: { iso: ../isos/windows.iso, edition: Windows 11 Enterprise Evaluation }
```

- `edition` is the image's name in the ISO's `install.wim` (or `install.esd`). An ISO with one image does not need it;
  with several, the error lists their names.
- devvm installs a non-evaluation edition with Microsoft's generic KMS client setup key when it knows one for the
  edition: Windows 10 and 11 volume editions, Enterprise LTSC and LTSB, IoT Enterprise LTSC 2024 and LTSC 2021 (media
  of build 19044.2905 or later), and Windows Server 2016 and later (Standard and Datacenter). The keys are on
  Microsoft's page [Key Management Services (KMS) client activation and product keys](https://learn.microsoft.com/en-us/windows-server/get-started/kms-client-activation-keys).
- `product-key: XXXXX-XXXXX-XXXXX-XXXXX-XXXXX` in `from:` installs with another key instead: your own, or one for an
  edition devvm does not know. An edition with neither is refused before anything boots, naming `product-key`. An
  evaluation edition takes no key, and a recipe that gives it one is refused. devvm checks the key's shape only, not
  which edition it is for. A key of your own (retail or MAK) is a secret: put it in a base recipe outside the
  repository (the `../win/windows.devvm.yaml` of [A Windows guest](#a-windows-guest)) that the project's recipe
  starts `from:`, so it is neither committed nor copied in by a `copy` step.
- Windows installs unactivated; activate it however you are licensed.
- The image must be of the guest's architecture (`--arch`, the host's by default): x64 for amd64, arm64 for arm64. The
  install language is the image's default language.
- On a Mac, devvm is tested with one arm64 ISO, that of Windows 11 IoT Enterprise LTSC 2024. Its base took 13 minutes to
  build on an M5 Pro. Microsoft offers a
  [90-day evaluation of that edition](https://www.microsoft.com/en-us/evalcenter/evaluate-windows-11-iot-enterprise-ltsc)
  as an arm64 ISO, after registration; devvm is not tested with it. If the ISO has no image named as your `edition`, the
  error lists the names it has.
- Keep the ISO at the recipe's path. devvm never copies it, and a rebuild before the base expires reads it again.
  The layer is keyed by the ISO's content, so moving or renaming it does not rebuild.
- On Windows, a build holds the ISO open while it makes the base layer: other programs can read it, but cannot change,
  move or delete it. An ISO that a program has open for writing is refused, naming the ISO.
- On a Mac, nothing stops another program from changing the ISO while a build reads it: leave it alone until the build
  ends.
- `devvm doctor` hashes every ISO a build has keyed again and fails on one that changed. One that is not found is listed
  as information: a moved ISO shows up so until a build names it at its new path.

## Windows guests

The guest account is `user`, a member of Administrators with UAC on, logged in automatically. Commands run as that
user, not elevated, through ssh-broker in the user's own session, so they see its profile and registry.
The base has no Windows Recovery Environment.
On a Windows host, a Windows guest can run VMs of its own (nested virtualization) under the QEMU build devvm downloads.
Measured: devvm in the guest booting a Linux guest, on an AMD host. An Intel host is untested
([#215](https://github.com/bindreams/devvm/issues/215)).

- **Programs.** `argv[0]` is looked up as a program on the guest's `PATH`, never as a PowerShell cmdlet or alias. A name
  that is not found exits 127, and when it is a PowerShell command the message says to run it through `pwsh -c`. A
  program's output reaches you byte for byte, and a status the guest ends with (`0xC0000005`, say) is passed on in all
  32 bits on a Windows host; a Unix host keeps the low byte.
- **Shells.** A `run` step uses `pwsh` (PowerShell 7) unless it says `shell: cmd`. `sh` and `bash` do not exist in a
  Windows guest. A `cmd` script is one line, and a line break in it is refused before the build starts: use
  `shell: pwsh`, or `copy` a `.cmd` file in and run it.
- **`copy`.** A `copy` step extracts its archive with PowerShell. A tracked symlink ends the step with an error that
  names it: the guest's user cannot create one. A file that exists is overwritten, whatever its ReadOnly, Hidden or
  System attributes. A successful overwrite clears Hidden and System; ReadOnly follows the archive's mode (set when the
  entry has no owner-write bit). A failed write restores the file's old attributes. `read-only: true` sets the ReadOnly
  attribute on the copied files; directories stay writable.
- **Paths.** Write guest paths with `/`: `C:/x/y`, `~/x`. `~` is the user's profile; `~\x` and `C:\x` are refused with the
  spelling that works.
- **`elevated: true`, `--elevated`** run at High integrity with no prompt, through a scheduled task. Each costs 2 to 6
  seconds (5 to 7 seconds for the first in a boot). Any process of the user at Medium integrity can start that task, so
  the guest has no separation between the user and the administrator, as a Linux guest has none with its passwordless
  `sudo`.
- **`set: { uac: auto-approve }`** makes `ssh-broker elevate <command>` run the command at High integrity without asking.
  It works in a session that ssh-broker hosts: `devvm run`, `devvm ssh`, plain `ssh`, and the later steps of the recipe.
  - Without the setting, `ssh-broker elevate` with no terminal exits 126 and runs nothing, unless your `ssh` sends
    `SSH_BROKER_ELEVATION=auto-approve` or `always`.
  - With the setting, a value of `SSH_BROKER_ELEVATION` that your `ssh` sends wins: `always` makes the whole session High.
  - With the setting, ssh-broker refuses a login whose unelevated session it cannot make: it runs nothing and exits 255.
  - An elevated command (`elevated: true`, `--elevated`) is at High already. `ssh-broker elevate` works in it, with or
    without the setting.
  - In an unelevated ssh-broker session, the setting does not raise a program that asks Windows itself to elevate
    (`runas`): it runs at Medium integrity.
- A command is refused when the command line that carries its script is over 32,766 UTF-16 units (the script is quoted
  as one argument, which makes the line at least about 46 units longer than the script, and more for each quote in an
  argument), and the error names both lengths. Each argument is in the script twice, next to its fixed text, so the
  arguments get about 14,930 characters; the text of `cmd /c` is there a third time (about 9,900), and less fits when
  the command is elevated (about 10,360, and 6,850 for `cmd`). `longest_fit` in
  `crates/devvm/src/guest/windows/wrap_tests.rs` measures them.

Limits:

- After the guest's agent stops, interactive `devvm ssh <name>` and `devvm cp` run in session 0 at Medium integrity;
  `devvm run` and `devvm ssh <name> -- <command>` exit 126 "the command did not reach the user's session". A program that returns 126 looks the same; the message on stderr
  tells them apart. A restart of the instance brings the agent back.
- A command whose connection to the guest's agent breaks, or meets a protocol error, exits 254. One whose agent closes
  without an exit status exits 255. A program that returns either looks the same.
- Piping large input through system `ssh` (interactive `devvm ssh <name>`, or your own `ssh` with devvm's generated
  config), or into a .NET program such as Windows PowerShell 5.1, can hang that session; `devvm stop` and `devvm start`
  recover it. `devvm run` and `devvm ssh <name> -- <command>` send no stdin.
- Interactive `devvm ssh <name>` and `ssh -t` end with status 0 on a Windows guest; commands keep their status.
- On a Windows guest, a session that asks for a terminal (`ssh -t`/`-tt`) while its input is not a terminal (`</dev/null`,
  a pipe that ends, or a library that sends end-of-input) may end with status 0 without running the command. Drop `-t`,
  or keep the input open.
- devvm does not end a guest command whose client went away (a killed `devvm`, a closed reader). The command finds out
  when it next writes, as a command run by ssh without a terminal does. A command that writes nothing keeps running
  until it ends or the instance stops (`devvm stop`).

## macOS guests

Each embedded macOS recipe installs one release from Apple's restore image (IPSW). devvm is tested with these three:

| Recipe     | macOS  | Download |
| ---------- | ------ | -------- |
| `macos-27` | 27.2.1 | 23.8 GiB |
| `macos-26` | 26.6.2 | 18.4 GiB |
| `macos-15` | 15.6.1 | 15.7 GiB |

- A macOS 26 or 15 base is set up by a macOS 27 guest, so building `macos-26` or `macos-15` also downloads and builds
  `macos-27`, unless it is built already. With nothing downloaded yet, that is 42.3 GiB for `macos-26` and 39.5 GiB for
  `macos-15`.
- On an M5 Pro, the first `devvm up macos-27` took 64 minutes, download included. A `macos-26` or `macos-15` base took 3
  to 5 minutes once its image was downloaded and the `macos-27` base was built.
- An interrupted download continues where it stopped. The images stay in `~/.cache/devvm/downloads`. You can delete one
  once its base is built; building that base again downloads it again.
- macOS runs at most two macOS VMs at a time on one Mac, and those of every other program count. Building a macOS base
  or a step on it takes one of the two places while it runs. At the limit, `up`, `run`, `start` and a
  `build` that has something to build exit 125 with an error that says:

  ```
  macOS allows two running macOS VMs; stop one of them
  ```

  If the guest's base is not built yet, the refusal comes only after its restore image is downloaded; the image is kept.
  A refused `up` leaves no instance, and an instance whose `start` is refused stays stopped. Linux and Windows guests do
  not count.

- `devvm up` and `devvm run` of a macOS guest with `--network none` are refused before anything is downloaded
  ([#251](https://github.com/bindreams/devvm/issues/251)).
- The base has no Command Line Tools: a step that needs `git` or a compiler has to install them first.
- An instance's disk is an APFS clone of its base's, so devvm's data and state directories (`~/.local/share/devvm` and
  `~/.local/state/devvm`) must be on one APFS volume. They are unless you moved one.
- In a macOS 27 guest, the account `user` is logged in at the console. In macOS 26 and 15 guests nobody is, so a program
  that needs a graphical session does not work there.
- In macOS 26 and 15 guests, macOS's privacy protection stops programs run over SSH, root's included, from listing
  `~/Desktop`, `~/Documents`, `~/Downloads` and `~/Library/Autosave Information`: `ls` there fails with
  `Operation not permitted`, `find ~` reports the same error, and `devvm cp` cannot copy one of these folders out whole.
  Do not keep files in these folders: after `devvm stop` and `devvm start`, macOS can refuse to open, change or delete
  files made there earlier. `sudo` does not help: root cannot read, copy, move or delete them either. Keep projects
  elsewhere, such as `~/proj`. macOS 27 guests do not have this limit.
- All instances built from one `macos-27` base share the password of the account `user`, and any program in such a guest
  can read it. devvm's SSH accepts no passwords. Do not turn on a service that does, such as Screen Sharing or File
  Sharing, where something you do not trust can reach the guest: whoever has the password can log in.
- macOS uses your login keychain to install and start macOS guests. While it is locked, which it can be when you use the
  Mac over SSH and are not logged in at its screen, both can fail, and the error may not name the keychain. Log in at
  the Mac's screen, or run `security unlock-keychain login.keychain` over SSH.

<!-- t11: how devvm keeps reaching a macOS guest after the SSH session that started it ends; the approach is open. -->

A recipe can name another restore image, and the guest's size:

```yaml
from:
  ipsw:
    url: https://updates.cdn-apple.com/2026FallFCS/c202a724-db7e-4d56-917b-110aa0226507/UniversalMac_27.2.1_26B131_Restore.ipsw
    sha256: 233e85a09887579d47d0b195e7db72be7f204261059c6946f719acf6b300814f
resources: { cpus: 4, memory: 8GiB, disk: 100GiB }
```

Apple publishes no SHA-256 for these images: compute it from your own download with `shasum -a 256`. macOS is installed
on a disk of `resources.disk`, 64 GiB by default and at least 32 GiB; a recipe that asks for another size gets a base of
its own.

## Developing devvm

On a Windows x86_64 host, `dev.devvm.yaml` makes a Windows guest with devvm's source, Rust, the MSVC build tools and
hardware acceleration, in which devvm's own VM suites run. It starts from `../win/windows.devvm.yaml`, the recipe of
[A Windows guest](#a-windows-guest) beside the repository, so that recipe has to exist first.

```sh
devvm up dev.devvm.yaml --name dev
devvm ssh dev -- devvm doctor
```

Measured on an AMD host: the first `up` takes about 30 minutes, 10 of them for the Windows base, and `doctor` in the
guest reports `accelerator: whpx`. The guest has 8 CPUs, 16GiB of memory and a 160GiB disk. On the host, the instance's
disk file does not shrink when the guest frees space: after several suite runs it was 152GiB. The layers under it take
another 28GB.

`scripts/dev-guest.py` drives the guest from the host. Run it with [uv](https://docs.astral.sh/uv/);
`--name`, given before the subcommand, picks another instance than `dev`.

`devvm up` does not update an instance that exists: it builds the image, then refuses the name. To bring the guest's
`~/devvm` to your latest commit and install devvm from it:

```sh
uv run scripts/dev-guest.py refresh
```

Unlike `up`, it carries only what is committed. It deletes everything in the guest's `~/devvm` except `target`,
including edits you made there. It took 47 s, most of it the install.

The Linux-guest suite:

```sh
uv run scripts/dev-guest.py test vm
```

It runs `.github/scripts/run-vm-suite.ps1` in the guest: the library's tests, then the `devvm` executable's, with the
test groups and labels of CI's `vm` job. The executable's tests run even when the library's fail, and the exit status
is that of the first part that failed. After each part it stops every QEMU running from the tests' cache, another run's
too, so run one suite at a time. If that stop fails, the run ends there, with the status of the first part that failed, or 1 if none did.

The `unicode_base` group is always off in the guest: it puts the tests' directories in `C:\Users`, where the guest's
unelevated user cannot make one, so they go in the temporary directory instead. The `acp_1252` tests need the guest's
ANSI code page to be 1252, as on an English Windows; on another code page, add `--off acp_1252`. The suite took 27 and
59 minutes in two passing runs.

The Windows-guest suite needs your ISO in the guest (copying 4.8 GiB took 27 minutes):

```sh
uv run scripts/dev-guest.py copy-iso C:/isos/windows.iso
uv run scripts/dev-guest.py test windows-guest --edition "Windows 11 IoT Enterprise LTSC 2024"
```

`--edition` is the `edition` of your `../win/windows.devvm.yaml`: leave it out if that recipe has none. If the recipe
has a `product-key`, pass it with `--product-key`.

The suite took between 2 h 28 min and 4 h 5 min in three full runs.

Run the suites on an otherwise quiet PC with memory to spare. devvm waits 10 minutes for a guest to answer. With one
inner Windows guest running, a second one answered in 2 to 4 minutes on an idle PC, and in up to 9 minutes with eight
builds running beside it. With the PC at 77% CPU on average and the dev guest's own CPU at 96 to 99%, none of six
answered within the 10 minutes.
