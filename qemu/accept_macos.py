"""The macOS part of accept.py: QMP over a Unix socket, and QEMU children with nothing on PATH but the system's."""

import os
import shutil
import socket
import tempfile
from pathlib import Path

EXE = ""
ACCEL = "hvf"
NATIVE = "qemu-system-aarch64"  # the emulator of the host's architecture, which the accelerator serves
DEPS_SCRIPT = "macho_deps.py"


def deps_args(pin: dict[str, str]) -> list[str]:
    """The arguments of `DEPS_SCRIPT check` beyond the zip root: the lowest macOS every file must run on."""
    return ["--min-macos", pin["DARWIN_MIN_MACOS"]]


def child_env() -> dict[str, str]:
    """The environment of QEMU children: PATH of the system directories only and no DYLD_* variable, so no Homebrew
    library or tool helps."""
    env = {name: value for name, value in os.environ.items() if not name.startswith("DYLD_")}
    return {**env, "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}


def apply_modes(archive, root: Path):
    """Give each extracted file the permission bits devvm's extraction gives it (sidecar.rs `extract`)."""
    for info in archive.infolist():
        if not info.is_dir():
            (root / info.filename).chmod(extracted_mode(info))


def extracted_mode(info) -> int:
    """`unix_mode().map_or(0o644, |mode| mode & 0o777)` in sidecar.rs, with the zip crate's (9.6) `unix_mode`."""
    attributes = info.external_attr
    unix = attributes >> 16 & 0o777
    if attributes == 0:
        return 0o644
    if info.create_system == 3:  # Unix
        return unix
    if info.create_system == 0:  # MS-DOS: a directory or a file, either read-only or not
        mode = 0o775 if attributes & 0x10 else 0o664
        return mode & ~0o222 if attributes & 0x01 else mode
    return unix if attributes >> 16 else 0o644


FIRST_CHECKS = []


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
