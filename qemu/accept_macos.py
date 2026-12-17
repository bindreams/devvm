"""The macOS part of accept.py: QMP over a Unix socket, and QEMU children with nothing on PATH but the zip's `bin`."""

import shutil
import socket
import tempfile
from pathlib import Path

from third_party import PIN

EXE = ""
ACCEL = "hvf"
NATIVE = "qemu-system-aarch64"  # the emulator of the host's architecture, which the accelerator serves
DEPS_SCRIPT = "macho_deps.py"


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


FIRST_CHECKS = [libslirp_is_the_pinned_source_build]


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
