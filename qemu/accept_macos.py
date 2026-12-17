"""The macOS part of accept.py: QMP over a Unix socket, and QEMU children with nothing on PATH but the zip's `bin`."""

import hashlib
import os
import shutil
import signal
import socket
import tempfile
from pathlib import Path

from third_party import PATCHES_LABEL, PIN

EXE = ""
ACCEL = "hvf"
NATIVE = "qemu-system-aarch64"  # the emulator of the host's architecture, which the accelerator serves
DEPS_SCRIPT = "macho_deps.py"


def pause(process):
    """Hold QEMU's main loop, which accepts connections, and return once QEMU has stopped: SIGSTOP alone is
    asynchronous. The wait reaps nothing (`WNOWAIT`), so an exit stays `process`'s to collect. `os.waitid` is in macOS
    builds of Python from 3.13, hence accept.py's floor."""
    os.kill(process.pid, signal.SIGSTOP)
    info = os.waitid(os.P_PID, process.pid, os.WSTOPPED | os.WEXITED | os.WNOWAIT)
    assert info.si_code == os.CLD_STOPPED, f"QEMU ended instead of stopping (si_code {info.si_code}, status {info.si_status})"


def resume(process):
    os.kill(process.pid, signal.SIGCONT)


PAUSE_AND_RESUME = (pause, resume)


def deps_args(pin: dict[str, str]) -> list[str]:
    """The arguments of `DEPS_SCRIPT check` beyond the zip root: the lowest macOS every file must run on."""
    return ["--min-macos", pin["DARWIN_MIN_MACOS"]]


def child_env(bin_dir: Path) -> dict[str, str]:
    """The environment of QEMU children, the one devvm gives QEMU on macOS (sidecar.rs `QemuInstall::environment`):
    PATH of the zip's `bin` and nothing else."""
    return {"PATH": str(bin_dir)}


def apply_modes(archive, root: Path):
    """Give each extracted file the permission bits its entry records, as devvm's extraction (sidecar.rs `extract`)
    does for the entries assets.py writes."""
    for info in archive.infolist():
        if not info.is_dir():
            (root / info.filename).chmod(unix_mode(info))


def unix_mode(info) -> int:
    """The permission bits of a file entry, which assets.py records on every one as a Unix entry."""
    mode = info.external_attr >> 16 & 0o777
    assert info.create_system == 3 and mode, f"{info.filename} records no Unix mode (create_system {info.create_system})"
    return mode


def libslirp_is_the_pinned_source_build(z):
    """lib/libslirp.0.dylib holds the pinned version with the build's suffix as its version string
    (`slirp_version_string`), which no Homebrew bottle does: the library is the one build-macos.sh builds, patched."""
    expected = f"{PIN['LIBSLIRP_VERSION']}{PIN['LIBSLIRP_VERSION_SUFFIX']}".encode() + b"\0"
    dylib = z.root / "lib" / "libslirp.0.dylib"
    assert expected in dylib.read_bytes(), f"{dylib.name} does not hold the version string {expected[:-1].decode()!r}"


def build_info_lists_the_libslirp_patches(z):
    """BUILD-INFO.txt's patches line lists every file of qemu/libslirp-patches/ with its hash, and the directory holds
    at least one: the build applied what the repository carries. The version string above does not show that."""
    directory = Path(__file__).parent / "libslirp-patches"
    patches = sorted(directory.glob("*.patch"))
    assert patches, f"{directory} holds no patch"
    lines = (z.root / "BUILD-INFO.txt").read_text(encoding="utf-8").splitlines()
    line = next((text for text in lines if text.startswith(PATCHES_LABEL)), None)
    assert line is not None, f"BUILD-INFO.txt has no {PATCHES_LABEL!r} line"
    for patch in patches:
        entry = f"libslirp-patches/{patch.name} sha256:{hashlib.sha256(patch.read_bytes()).hexdigest()}"
        assert entry in line, f"BUILD-INFO.txt does not list {entry}: {line}"


FIRST_CHECKS = [libslirp_is_the_pinned_source_build, build_info_lists_the_libslirp_patches]


class Endpoint:
    """A QMP Unix socket. With `server=on,wait=on` QEMU creates it and blocks its own start-up until a client connects.
    It lives in a short directory of its own: the work directory's path is longer than a socket path may be."""

    def __init__(self, name: str):
        self.dir = Path(tempfile.mkdtemp(prefix="qmp-", dir="/tmp"))
        self.path = self.dir / "qmp.sock"
        self.socket = None

    def chardev(self) -> str:
        return f"socket,id=qmp,path={self.path},server=on,wait=on"

    def open(self):
        connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            connection.connect(str(self.path))
        except OSError:
            connection.close()
            raise
        self.socket = connection
        return connection.makefile("rwb", buffering=0)

    def not_yet(self, error: OSError) -> bool:
        """Whether `error` from `open` means QEMU has not created or not yet listens on the socket."""
        return isinstance(error, (FileNotFoundError, ConnectionRefusedError))

    def close(self):
        if self.socket is not None:
            self.socket.close()
        shutil.rmtree(self.dir)
