#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.13"
# dependencies = []
# ///
"""Acceptance checks for the QEMU release zip, on Windows or macOS.

Extracts the zip into `<work-dir>/unicode-é Ж 世 😀/qemu zip` (spaces, non-ASCII characters and a surrogate pair in
every path), with the permission bits its entries record, and runs every check with QEMU children in a reduced
environment and an empty working directory. Prints one `ok:`, `FAIL:` or `skip:` line per check and exits non-zero if any
failed. On Windows, meant for a runner whose ANSI code page is not UTF-8: the first check fails on 65001, since the rest
would then prove nothing.

`--accel` adds a check that boots the host's own emulator under the host's accelerator (hvf, whpx) instead of TCG, with
devvm's default CPU count and memory, until its firmware reaches the boot manager. It needs a machine with the
hypervisor, which GitHub-hosted runners lack.
"""

import argparse
import itertools
import json
import os
import queue
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import zipfile
from pathlib import Path, PurePath

from third_party import PIN

if sys.platform == "win32":
    import accept_windows as platform
else:
    import accept_macos as platform

HERE = Path(__file__).resolve().parent
VERSION = PIN["QEMU_VERSION"]

CHECKS = []

# Failure bounds on external processes that might hang; expiry fails the check, it never proves state.
RUN_BOUND = 120  # seconds for one QEMU tool invocation
QEMU_BOUND = 180  # seconds for one QEMU system emulator session

# Spelled with escapes so no editor can normalise it; same name as the lib's `UNICODE_DIR`.
UNICODE_DIR = "unicode-\u00e9 \u0416 \u4e16 \U0001f600"


def check(func):
    CHECKS.append(func)
    return func


class Zip:
    """The extracted zip and the environment QEMU children run in."""

    def __init__(self, archive: Path, work: Path):
        self.user_dir = work / UNICODE_DIR
        self.root = self.user_dir / "qemu zip"
        if self.user_dir.exists():
            shutil.rmtree(self.user_dir)
        self.root.mkdir(parents=True)
        with zipfile.ZipFile(archive) as z:
            z.extractall(self.root)
            platform.apply_modes(z, self.root)
        self.bin = self.root / "bin"
        self.env = platform.child_env(self.bin)
        self.original_env = dict(os.environ)
        self.share = self.root / "share"

    def empty_cwd(self) -> tempfile.TemporaryDirectory:
        """A fresh, empty working directory for one QEMU child, as devvm gives each (backend.rs `qemu-cwd`)."""
        return tempfile.TemporaryDirectory(prefix="qemu cwd ", dir=self.user_dir)

    def tool(self, name: str) -> Path:
        return self.bin / f"{name}{platform.EXE}"

    def run(self, argv, **kwargs) -> subprocess.CompletedProcess:
        """Run a QEMU tool; fail with its output if it exits non-zero."""
        try:
            with self.empty_cwd() as cwd:
                done = subprocess.run(
                    [str(a) for a in argv], env=self.env, cwd=cwd, capture_output=True, timeout=RUN_BOUND, **kwargs
                )
        except subprocess.TimeoutExpired:
            raise AssertionError(f"{argv[0]} did not finish within {RUN_BOUND}s and was killed") from None
        stdout = done.stdout.decode("utf-8", errors="replace")
        stderr = done.stderr.decode("utf-8", errors="replace")
        if done.returncode != 0:
            raise AssertionError(f"{argv[0]} exited {done.returncode}\nstdout: {stdout}\nstderr: {stderr}")
        return subprocess.CompletedProcess(done.args, 0, stdout, stderr)


CHECKS.extend(platform.FIRST_CHECKS)


@check
def version_and_accel(z: Zip):
    for system in ("qemu-system-x86_64", "qemu-system-aarch64"):
        out = z.run([z.tool(system), "--version"]).stdout
        pattern = rf"QEMU emulator version {re.escape(VERSION)}(?:\s|$)"
        assert re.match(pattern, out), f"{system} --version printed: {out!r}"
    accels = z.run([z.tool(platform.NATIVE), "-accel", "help"]).stdout.split()
    assert platform.ACCEL in accels, f"-accel help lists {accels}"


@check
def data_dir_is_the_zips_share(z: Zip):
    # No -L anywhere in these checks: QEMU must find the zip's share/ (ROMs, keymaps) relative to its own executable.
    for system in ("qemu-system-x86_64", "qemu-system-aarch64"):
        out = z.run([z.tool(system), "-L", "help"]).stdout
        searched = [os.path.normcase(os.path.normpath(line)) for line in out.splitlines() if line]
        expected = os.path.normcase(os.path.normpath(z.root / "share"))
        assert expected in searched, f"{system} -L help lists {out!r}, not {expected}"


@check
def qemu_img_backing_chain_at_unicode_path(z: Zip):
    qemu_img = z.tool("qemu-img")
    base = z.user_dir / "base image.qcow2"
    overlay = z.user_dir / "overlay image.qcow2"
    z.run([qemu_img, "create", "-f", "qcow2", base, "1M"])
    z.run([qemu_img, "create", "-f", "qcow2", "-b", base, "-F", "qcow2", overlay])
    chain = json.loads(z.run([qemu_img, "info", "--backing-chain", "--output=json", overlay]).stdout)
    names = [PurePath(image["filename"]) for image in chain]
    assert names == [PurePath(overlay), PurePath(base)], f"backing chain is {names}"


class Qmp:
    """A synchronous QMP session over the transport devvm itself uses on the platform (`platform.Endpoint`).

    QEMU blocks its own start-up until a client connects, so `__init__` connects as soon as the endpoint exists. QEMU is
    an external process that may hang, so a watchdog kills it after `QEMU_BOUND` seconds: every blocked read then ends,
    and the check fails instead of the job.
    """

    ids = itertools.count()

    def __init__(self, argv, env, cwd: str, log_path: Path):
        self.log_path = log_path
        self.log = open(log_path, "wb")
        self.endpoint = platform.Endpoint(f"devvm-accept-{os.getpid()}-{next(self.ids)}")
        self.expired = False
        self.proc = subprocess.Popen(
            [*(str(a) for a in argv), "-chardev", self.endpoint.chardev(), "-mon", "chardev=qmp,mode=control"],
            stdin=subprocess.DEVNULL, stdout=self.log, stderr=subprocess.STDOUT, env=env, cwd=cwd,
        )  # fmt: skip
        self.watchdog = threading.Timer(QEMU_BOUND, self.expire)
        self.watchdog.daemon = True
        self.watchdog.start()
        try:
            self.pipe = self.connect()
        except BaseException:
            self.close(quit_acknowledged=False)
            raise

    def expire(self):
        self.expired = True
        self.proc.kill()

    def log_text(self) -> str:
        if not self.log.closed:
            self.log.flush()
        return self.log_path.read_text(encoding="utf-8", errors="replace")  # QEMU writes UTF-8 (activeCodePage)

    def explain(self, what: str) -> AssertionError:
        """The failure for a QMP step that QEMU did not complete; raise it `from` the OSError that ended the step."""
        code = self.proc.wait()  # first: `expired` is set before the watchdog's kill, so it is final once QEMU is gone
        if self.expired:
            return AssertionError(f"QEMU did not {what} within {QEMU_BOUND}s and was killed; output: {self.log_text()}")
        return AssertionError(f"QEMU exited {code} before it could {what}; output: {self.log_text()}")

    def connect(self):
        # Repeats while QEMU is alive and has not created the endpoint yet; the watchdog bounds a QEMU that never does.
        while True:
            try:
                return self.endpoint.open()
            except OSError as error:
                if not self.endpoint.not_yet(error):
                    raise
                last = error
            try:
                self.proc.wait(timeout=0.02)
            except subprocess.TimeoutExpired:
                continue
            raise self.explain("open the QMP endpoint") from last

    def receive(self) -> dict:
        cause = None
        try:
            line = self.pipe.readline()  # blocks until QEMU speaks, exits or is killed
        except OSError as error:
            line, cause = b"", error  # a broken pipe is EOF
        if not line:
            raise self.explain("answer on the QMP endpoint") from cause
        return json.loads(line)

    def command(self, name: str, arguments: dict | None = None) -> dict:
        request = {"execute": name, **({"arguments": arguments} if arguments else {})}
        data = (json.dumps(request) + "\n").encode()
        try:
            while data:
                data = data[self.pipe.write(data) :]
        except OSError as error:
            raise self.explain(f"accept {name}") from error
        while True:
            message = self.receive()
            if "return" in message or "error" in message:
                return message

    def close(self, quit_acknowledged: bool) -> int:
        """Reap QEMU. After an acknowledged `quit` it exits by itself (or the watchdog kills it); otherwise kill it."""
        if not quit_acknowledged:
            self.proc.kill()
        try:
            if getattr(self, "pipe", None) is not None:
                try:
                    self.pipe.read()  # to EOF: QEMU has closed its end, so it is done writing
                except OSError:
                    pass  # broken pipe is EOF
                self.pipe.close()
            code = self.proc.wait()
        finally:
            self.watchdog.cancel()
            self.log.close()
            self.endpoint.close()
        return code


# Per emulator: the machine as devvm starts it (args.rs `build_args`), and its edk2 code and vars template in share/.
FIRMWARE = {
    "qemu-system-x86_64": (["-machine", "q35", "-cpu", "max"], "edk2-x86_64-code.fd", "edk2-i386-vars.fd"),
    "qemu-system-aarch64": (
        ["-machine", "virt,gic-version=3", "-cpu", "max"], "edk2-aarch64-code.fd", "edk2-arm-vars.fd"
    ),
}


# devvm's default `-smp` and `-m` (vm/image.rs `DEFAULT_CPUS`, `DEFAULT_MEMORY`).
DEVVM_SIZE = ["-smp", "2", "-m", "4096"]

# What edk2 prints on the serial port once its boot manager tries a boot option, past platform and device set-up.
BOOT_MANAGER = b"BdsDxe: "


def firmware_and_drive_open(z: Zip, system: str, accel: str, boot: bool = False):
    """Start `system` frozen under `accel` with its firmware, a drive and a NIC, and quit it over QMP.

    With `boot`: at devvm's size, resumed until the firmware's serial output shows it reached the boot manager.
    """
    machine, code, vars_template = FIRMWARE[system]
    name = f"{system} {accel}"
    log = z.user_dir / f"serial {name}.log"
    vars_copy = z.user_dir / f"vars {name}.fd"
    shutil.copyfile(z.share / vars_template, vars_copy)
    overlay = z.user_dir / "overlay image.qcow2"
    if not overlay.exists():
        z.run([z.tool("qemu-img"), "create", "-f", "qcow2", overlay, "1M"])
    argv = [
        z.tool(system), *machine, "-accel", accel, *(DEVVM_SIZE if boot else ["-m", "256"]), "-S",
        "-display", "none", "-monitor", "none", "-parallel", "none",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={z.share / code}",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
        "-drive", f"if=none,id=disk0,format=qcow2,file={overlay}",
        "-device", "virtio-blk-pci,drive=disk0",
        "-nic", "user",
        "-serial", f"file:{log}",
    ]  # fmt: skip
    with z.empty_cwd() as cwd:
        session = Qmp(argv, z.env, cwd, z.user_dir / f"stderr {name}.txt")
        quit_acknowledged = False
        try:
            greeting = session.receive()
            assert "QMP" in greeting, f"first message is not a QMP greeting: {greeting}"
            assert "return" in session.command("qmp_capabilities")
            status = session.command("query-status")["return"]
            assert status["running"] is False, f"query-status: {status}"
            if boot:
                assert "return" in session.command("cont")
                reach_boot_manager(session, log)
            assert "return" in session.command("quit")
            quit_acknowledged = True
        finally:
            code_ = session.close(quit_acknowledged)
    assert code_ == 0, f"{system} exited {code_}; output: {session.log_text()}"
    assert log.exists(), f"{log} was not created"


def reach_boot_manager(session: Qmp, log: Path):
    """Wait until the serial log shows `BOOT_MANAGER`; fail if the guest stops or QEMU exits first."""
    # Re-checks until the firmware gets there; the watchdog bounds a guest that never does.
    while BOOT_MANAGER not in log.read_bytes():
        status = session.command("query-status")["return"]
        assert status["running"], f"the guest stopped ({status['status']}); output: {session.log_text()}"
        try:
            session.proc.wait(timeout=0.05)
        except subprocess.TimeoutExpired:
            continue
        raise session.explain("show the firmware's boot manager on the serial port")


@check
def firmware_and_drive_open_x86_64(z: Zip):
    firmware_and_drive_open(z, "qemu-system-x86_64", "tcg")


@check
def firmware_and_drive_open_aarch64(z: Zip):
    firmware_and_drive_open(z, "qemu-system-aarch64", "tcg")


def firmware_and_drive_open_accelerated(z: Zip):
    """`--accel` only: with no other accelerator to fall back to, QEMU exits if the host's cannot run the guest."""
    firmware_and_drive_open(z, platform.NATIVE, platform.ACCEL, boot=True)


# Clients connecting to a forwarded port at once.
BURST_CLIENTS = 32
HOST_FORWARD_ROW = re.compile(r"HOST_FORWARD\]\s+\d+\s+127\.0\.0\.1\s+(\d+)\s")  # a row of `info usernet`


def hostfwd_accepts_a_burst(z: Zip):
    """A burst of connections to a forwarded port is accepted whole: none is reset or closed.

    No guest: QEMU runs with only a user network that forwards a host port, and is paused (`platform.PAUSE_AND_RESUME`)
    while `BURST_CLIENTS` clients connect and send a byte, so each connection waits in the listening socket's queue
    and a queue shorter than the burst (libslirp's `listen(s, 1)`) loses the rest. Once QEMU runs again the check ends
    on the first event: every connection listed by `info usernet` (accepted), or a client that was reset or closed.
    """
    pause, resume = platform.PAUSE_AND_RESUME
    argv = [
        z.tool(platform.NATIVE), "-machine", "none", "-S", "-display", "none", "-monitor", "none", "-nodefaults",
        "-netdev", "user,id=burst,hostfwd=tcp:127.0.0.1:0-:22",  # port 0: QEMU binds a free port itself
    ]  # fmt: skip

    def usernet() -> list[str]:
        reply = session.command("human-monitor-command", {"command-line": "info usernet"})
        assert "return" in reply, reply
        return reply["return"].splitlines()

    settled = threading.Semaphore(0)  # one release per client once its connect and send have ended, either way
    ended = threading.Event()  # set by the first client whose connection is reset or closed
    outcomes: queue.Queue[str] = queue.Queue()

    def client(port: int):
        released = False
        try:
            with socket.create_connection(("127.0.0.1", port)) as connection:
                connection.sendall(b"x")
                settled.release()
                released = True
                connection.recv(1)  # blocks while the connection is healthy: there is no guest to answer
                outcomes.put("closed by the peer")
        except OSError as error:
            outcomes.put(f"{type(error).__name__}: {error}")
            if not released:
                settled.release()
        ended.set()

    with z.empty_cwd() as cwd:
        session = Qmp(argv, z.env, cwd, z.user_dir / "stderr hostfwd burst.txt")
        quit_acknowledged = False
        try:
            assert "QMP" in session.receive(), "first message is not a QMP greeting"
            assert "return" in session.command("qmp_capabilities")
            rows = [row for line in usernet() if (row := HOST_FORWARD_ROW.search(line))]
            assert len(rows) == 1, f"info usernet lists {len(rows)} forwarded ports, not 1"
            port = int(rows[0][1])
            clients = [threading.Thread(target=client, args=(port,), daemon=True) for _ in range(BURST_CLIENTS)]
            pause(session.proc)
            try:
                for thread in clients:
                    thread.start()
                for _ in clients:
                    settled.acquire()
            finally:
                resume(session.proc)
            # Re-checks until every connection is accepted or one failed.
            while not ended.is_set():
                if sum("SYN_SENT" in line for line in usernet()) == BURST_CLIENTS:
                    break
                ended.wait(0.05)
            failures = []
            while not outcomes.empty():  # the main thread is the only reader
                failures.append(outcomes.get_nowait())
            assert not failures, f"{len(failures)} of {BURST_CLIENTS} connections failed: {sorted(set(failures))}"
            assert "return" in session.command("quit")
            quit_acknowledged = True
        finally:
            code = session.close(quit_acknowledged)
    for thread in clients:
        thread.join()
    assert code == 0, f"{platform.NATIVE} exited {code}; output: {session.log_text()}"


# Checks this platform does not run, each with why; printed as `skip:` lines.
SKIPPED: list[tuple[str, str]] = []
if platform.PAUSE_AND_RESUME is not None:
    CHECKS.append(hostfwd_accepts_a_burst)
else:
    SKIPPED.append((hostfwd_accepts_a_burst.__name__, "the forwarded-port burst is measured on macOS hosts only"))


@check
def dependencies_and_manifest(z: Zip):
    # Needs uv, so it runs with the original PATH; only QEMU children get the reduced one.
    uv = shutil.which("uv", path=z.original_env.get("PATH"))
    assert uv is not None, "uv is not on PATH"
    try:
        done = subprocess.run(
            [uv, "run", "--script", str(HERE / platform.DEPS_SCRIPT), "check", str(z.root), *platform.deps_args(PIN)],
            env=z.original_env, capture_output=True, timeout=RUN_BOUND,
        )  # fmt: skip
    except subprocess.TimeoutExpired:
        raise AssertionError(f"{platform.DEPS_SCRIPT} check did not finish within {RUN_BOUND}s and was killed") from None
    output = done.stdout.decode("utf-8", errors="replace") + done.stderr.decode("utf-8", errors="replace")
    print(output.rstrip())
    assert done.returncode == 0, f"{platform.DEPS_SCRIPT} check failed"


def main() -> int:
    # Before argparse, which prints the non-ASCII docstring. Line-buffered: stdout is a pipe in CI, and a check that
    # hangs must still have printed its name.
    sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace", line_buffering=True)
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--accel", action="store_true", help=f"also boot {platform.NATIVE} under {platform.ACCEL}")
    parser.add_argument("zip", type=Path)
    parser.add_argument("work", type=Path, metavar="work-dir")
    args = parser.parse_args()
    z = Zip(args.zip.resolve(), args.work.resolve())
    checks = [*CHECKS, firmware_and_drive_open_accelerated] if args.accel else CHECKS
    failed = 0
    for name, why in SKIPPED:
        print(f"skip: {name}: {why}")
    for func in checks:
        print(f"run: {func.__name__}")
        try:
            func(z)
        except Exception as error:  # noqa: BLE001 - report every check, whatever it raised
            failed += 1
            print(f"FAIL: {func.__name__}: {error}")
        else:
            print(f"ok: {func.__name__}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
