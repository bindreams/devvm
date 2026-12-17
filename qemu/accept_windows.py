"""The Windows part of accept.py: QMP over a named pipe, a reduced PATH, and the ANSI code page check."""

import os
import winreg

EXE = ".exe"
ACCEL = "whpx"
NATIVE = "qemu-system-x86_64"  # the emulator of the host's architecture, which the accelerator serves
DEPS_SCRIPT = "pe_deps.py"
PAUSE_AND_RESUME = None  # the forwarded-port burst check is not run: its reset was measured on macOS only
ERROR_PIPE_BUSY = 231


def deps_args(pin: dict[str, str]) -> list[str]:
    """Nothing beyond the zip root."""
    return []


def child_env(bin_dir) -> dict[str, str]:
    """The environment of QEMU children: this script's own, with PATH of System32 and the Windows directory alone.
    `bin_dir` is unused."""
    system_root = os.environ["SystemRoot"]
    return {**os.environ, "PATH": f"{system_root}\\System32;{system_root}"}


def apply_modes(archive, root):
    """Nothing: Windows files have no permission bits."""


def registry_acp() -> str:
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Nls\CodePage") as key:
        return winreg.QueryValueEx(key, "ACP")[0]


def acp_is_not_utf8(z):
    acp = registry_acp()
    print(f"info: system ANSI code page (ACP) is {acp}")
    assert acp != "65001", "the ANSI code page is UTF-8, so the checks below would pass without the manifest"


FIRST_CHECKS = [acp_is_not_utf8]


class Endpoint:
    """A QMP named pipe. QEMU's `-chardev pipe` creates it in the Windows pipe namespace and blocks its own start-up in
    ConnectNamedPipe until a client opens it."""

    def __init__(self, name: str):
        self.name = name

    def chardev(self) -> str:
        return f"pipe,id=qmp,path={self.name}"

    def open(self):
        return open(rf"\\.\pipe\{self.name}", "r+b", buffering=0)

    def not_yet(self, error: OSError) -> bool:
        """Whether `error` from `open` means QEMU has not created the pipe yet."""
        return isinstance(error, FileNotFoundError) or getattr(error, "winerror", None) == ERROR_PIPE_BUSY

    def close(self):
        pass
