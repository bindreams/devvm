#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["delocate==0.13.0"]
# ///
"""Bundle and check the dylibs of QEMU's macOS executables; the macOS counterpart of pe_deps.py.

`bundle` copies every non-system dylib the executables in `<stage>/bin` need (transitively) into `<stage>/lib`,
rewrites every reference to one as relative to the file that loads it and its install name as `@rpath/<name>`, and
signs everything ad hoc again, the `qemu-system-*` emulators with `--entitlements`. `check` verifies an extracted
release zip: every dependency of every Mach-O file is a system library or a file of the zip reached through
`@loader_path`, `@executable_path` or `@rpath`, no install name or rpath names a path outside the zip, no file needs a
macOS newer than `--min-macos` (LC_BUILD_VERSION minos), every signature verifies, and each emulator carries the
hypervisor entitlement. System libraries are those under /usr/lib and /System.
"""

import argparse
import plistlib
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

from delocate.delocating import delocate_path
from delocate.tools import set_install_id
from macholib import mach_o
from macholib.MachO import MachO

SYSTEM = ("/usr/lib/", "/System/Library/")
HYPERVISOR = "com.apple.security.hypervisor"


def is_macho(path: Path) -> bool:
    with path.open("rb") as f:
        return f.read(4) in (b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe")


def files(root: Path) -> list[Path]:
    """The Mach-O files of `bin/` and `lib/` under `root`."""
    found = [p for d in ("bin", "lib") if (root / d).is_dir() for p in (root / d).iterdir()]
    return sorted(p for p in found if p.is_file() and is_macho(p))


def emulators(root: Path) -> list[Path]:
    return sorted((root / "bin").glob("qemu-system-*"))


def codesign(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["codesign", *args], capture_output=True, text=True)


def sign(path: Path, entitlements: Path | None) -> None:
    extra = ["--entitlements", str(entitlements)] if entitlements is not None else []
    done = codesign("--force", "--sign", "-", *extra, str(path))
    if done.returncode != 0:
        raise SystemExit(f"FAIL: codesign {path.name}: {done.stderr.strip()}")


LOADS = (
    mach_o.LC_LOAD_DYLIB, mach_o.LC_LOAD_WEAK_DYLIB, mach_o.LC_REEXPORT_DYLIB, mach_o.LC_LAZY_LOAD_DYLIB,
    mach_o.LC_LOAD_UPWARD_DYLIB,
)  # fmt: skip


@dataclass
class LoadCommands:
    """What a Mach-O file says about loading: its install name, the libraries it loads, its rpaths, and the lowest
    macOS it runs on (LC_BUILD_VERSION minos), over every architecture it holds."""

    install_id: str | None = None
    loads: list[str] = field(default_factory=list)
    rpaths: list[str] = field(default_factory=list)
    minimum_macos: tuple[int, int] | None = None


def load_commands(path: Path) -> LoadCommands:
    found = LoadCommands()
    for header in MachO(str(path)).headers:
        for command, body, data in header.commands:
            text = data.split(b"\0", 1)[0].decode() if isinstance(data, bytes) else ""
            if command.cmd == mach_o.LC_ID_DYLIB:
                found.install_id = text
            elif command.cmd in LOADS:
                found.loads.append(text)
            elif command.cmd == mach_o.LC_RPATH:
                found.rpaths.append(text)
            elif command.cmd == mach_o.LC_BUILD_VERSION:
                minos = body.minos >> 16, (body.minos >> 8) & 0xFF
                found.minimum_macos = max(minos, found.minimum_macos or minos)
    return found


def resolve(name: str, file: Path, root: Path) -> list[Path]:
    """Where `name`, a dependency of `file`, can be loaded from: one path, or one per rpath for `@rpath`."""
    if name.startswith("@loader_path/"):
        return [file.parent / name.removeprefix("@loader_path/")]
    if name.startswith("@executable_path/"):
        return [root / "bin" / name.removeprefix("@executable_path/")]
    if name.startswith("@rpath/"):
        rest = name.removeprefix("@rpath/")
        return [p for rpath in load_commands(file).rpaths for p in resolve(f"{rpath}/{rest}", file, root)]
    return []


def macos_version(text: str) -> tuple[int, int]:
    """`26` or `26.1` as (major, minor)."""
    major, _, minor = text.partition(".")
    return int(major), int(minor or 0)


def problems(root: Path, min_macos: tuple[int, int]) -> list[str]:
    found = []
    for file in files(root):
        commands = load_commands(file)
        if commands.minimum_macos is None:
            found.append(f"{file.name}: states no minimum macOS (LC_BUILD_VERSION)")
        elif commands.minimum_macos > min_macos:
            found.append(f"{file.name}: needs macOS {'.'.join(map(str, commands.minimum_macos))}, newer than "
                         f"{'.'.join(map(str, min_macos))}")  # fmt: skip
        if commands.install_id is not None and not commands.install_id.startswith("@rpath/"):
            found.append(f"{file.name}: install name {commands.install_id} is outside the zip")
        for rpath in commands.rpaths:
            if not rpath.startswith(("@loader_path", "@executable_path")):
                found.append(f"{file.name}: rpath {rpath} is outside the zip")
        for name in commands.loads:
            if name.startswith(SYSTEM):
                continue
            candidates = resolve(name, file, root)
            inside = [c.resolve() for c in candidates if c.is_file() and c.resolve().is_relative_to(root.resolve())]
            if not inside:
                found.append(f"{file.name}: loads {name}, which is not a system library or a file of the zip")
        verify = codesign("--verify", "--strict", str(file))
        if verify.returncode != 0:
            found.append(f"{file.name}: signature does not verify: {verify.stderr.strip()}")
    for emulator in emulators(root):
        shown = codesign("--display", "--entitlements", "-", "--xml", str(emulator))
        if shown.returncode != 0:
            found.append(f"{emulator.name}: codesign --display failed: {shown.stderr.strip()}")
            continue
        entitlements = plistlib.loads(shown.stdout.encode()) if shown.stdout.strip() else {}
        if entitlements.get(HYPERVISOR) is not True:
            found.append(f"{emulator.name}: lacks the {HYPERVISOR} entitlement")
    return found


def cmd_bundle(args: argparse.Namespace) -> int:
    copied = delocate_path(str(args.stage / "bin"), str(args.stage / "lib"))
    for path in sorted(copied):
        print(f"bundled: {Path(path).name} (from {path})")
    for dylib in sorted((args.stage / "lib").glob("*.dylib")):
        set_install_id(str(dylib), f"@rpath/{dylib.name}")
    for file in files(args.stage):
        sign(file, args.entitlements if file in emulators(args.stage) else None)
    return 0


def cmd_check(args: argparse.Namespace) -> int:
    if not emulators(args.root):
        print(f"FAIL: no qemu-system-* in {args.root / 'bin'}")
        return 1
    found = problems(args.root, args.min_macos)
    for problem in found:
        print(f"FAIL: {problem}")
    stated = sorted({load_commands(f).minimum_macos for f in files(args.root)} - {None})
    print(f"info: LC_BUILD_VERSION minos of the Mach-O files: {', '.join(f'{a}.{b}' for a, b in stated) or 'none'}")
    if not found:
        print(f"ok: {len(files(args.root))} Mach-O files, every dependency in the zip or the system, none newer than "
              f"macOS {'.'.join(map(str, args.min_macos))}")  # fmt: skip
    return 1 if found else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    bundle = sub.add_parser("bundle", help="copy the dylib closure of <stage>/bin into <stage>/lib and sign")
    bundle.add_argument("--stage", type=Path, required=True)
    bundle.add_argument("--entitlements", type=Path, required=True, help="for the qemu-system-* emulators")
    bundle.set_defaults(func=cmd_bundle)

    check = sub.add_parser("check", help="verify an extracted zip: dependencies, lowest macOS, signatures, entitlement")
    check.add_argument("root", type=Path)
    check.add_argument("--min-macos", type=macos_version, required=True, help="e.g. 26 or 26.1 (pin.env)")
    check.set_defaults(func=cmd_check)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
