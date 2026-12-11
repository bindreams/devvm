#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# ///
"""Drives the `dev` guest that `dev.devvm.yaml` makes, from the host: brings its source to your latest commit and runs
devvm's VM suites in it.

    uv run scripts/dev-guest.py refresh
    uv run scripts/dev-guest.py test vm
    uv run scripts/dev-guest.py copy-iso C:/isos/windows.iso
    uv run scripts/dev-guest.py test windows-guest --edition "Windows 11 IoT Enterprise LTSC 2024"

Each guest step is a PowerShell script sent with `pwsh -EncodedCommand`, so nothing in it is quoted twice. The script
exits with the status of the step that failed.
"""

import argparse
import base64
import re
import subprocess
import sys
import tempfile
from pathlib import Path

# The repository's root: `git archive` packs only the directory it runs in.
ROOT = Path(__file__).resolve().parent.parent

# Where the guest keeps the source and the ISO, relative to its home.
SOURCE = "devvm"
ARCHIVE = "devvm-src.tar"
ISO = "windows.iso"

# `target` stays, so the install builds incrementally. `tar`'s `m` gives each file the current time: with the commit's time, a file can be older than cargo's last build, which cargo then
# keeps.
REFRESH = rf"""
Get-ChildItem ~/{SOURCE} -Force | Where-Object Name -ne target | Remove-Item -Recurse -Force
tar -xmf "$HOME\{ARCHIVE}" -C "$HOME\{SOURCE}"
if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}
Remove-Item "$HOME\{ARCHIVE}"
Set-Location ~/{SOURCE}
cargo install --path crates/devvm-cli --locked
exit $LASTEXITCODE
"""


def run(step: str, *args: str) -> None:
    """Runs a host command; a failure ends this script with its status, naming `step`."""
    status = subprocess.run(args).returncode
    if status:
        print(f"{step} failed with status {status}", file=sys.stderr)
        sys.exit(status)


def in_guest(name: str, script: str) -> None:
    """Runs a PowerShell script in the guest `name`, stopping at its first PowerShell error; a native command's status is
    the script's to check."""
    # Without a console, pwsh writes progress records to stderr as CLIXML (`-OutputFormat Text` covers errors and
    # warnings, not progress).
    script = '$ErrorActionPreference = "Stop"\n$ProgressPreference = "SilentlyContinue"\n' + script
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    run(
        f"the step in {name}",
        *["devvm", "ssh", name, "--", "pwsh", "-NoProfile", "-NonInteractive", "-OutputFormat", "Text"],
        *["-EncodedCommand", encoded],
    )


def quoted(text: str) -> str:
    """`text` as a PowerShell string literal. PowerShell ends one at any of the five single quotes, so each is doubled."""
    return "'" + re.sub("(['\u2018\u2019\u201a\u201b])", r"\1\1", text) + "'"


def refresh(args: argparse.Namespace) -> None:
    with tempfile.TemporaryDirectory() as scratch:
        archive = Path(scratch) / ARCHIVE
        run("git archive", "git", "-C", str(ROOT), "archive", "--format", "tar", "-o", str(archive), "HEAD")
        run("devvm cp", "devvm", "cp", str(archive), f"{args.name}:{ARCHIVE}")
    in_guest(args.name, REFRESH)


def copy_iso(args: argparse.Namespace) -> None:
    run("devvm cp", "devvm", "cp", args.iso, f"{args.name}:{ISO}")


def test(args: argparse.Namespace) -> None:
    script = ""
    if args.suite == "windows-guest":
        script += f'$env:DEVVM_WINDOWS_ISO = "$HOME\\{ISO}"\n'
        if args.edition is not None:
            script += f"$env:DEVVM_WINDOWS_EDITION = {quoted(args.edition)}\n"
        if args.product_key is not None:
            script += f"$env:DEVVM_WINDOWS_PRODUCT_KEY = {quoted(args.product_key)}\n"
    runner = [".github/scripts/run-vm-suite.ps1", "-Suite", quoted(args.suite)]
    runner += ["-Off", ", ".join(quoted(group) for group in args.off)]
    if args.suite == "windows-guest":
        # The base build's progress lines land in the output on a pass too.
        runner.append("--nocapture")
    script += f"Set-Location ~/{SOURCE}\n& {' '.join(runner)}\nexit $LASTEXITCODE\n"
    in_guest(args.name, script)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--name", default="dev", help="the guest's instance name (default: dev)")
    commands = parser.add_subparsers(required=True)

    command = commands.add_parser("refresh", help="bring the guest's source to HEAD (committed files only) and install it")
    command.set_defaults(run=refresh)

    command = commands.add_parser("copy-iso", help="copy a Windows ISO into the guest for the windows-guest suite")
    command.add_argument("iso", help="the ISO on the host")
    command.set_defaults(run=copy_iso)

    command = commands.add_parser("test", help="run a VM suite in the guest with .github/scripts/run-vm-suite.ps1")
    command.add_argument("suite", help="vm or windows-guest")
    command.add_argument(
        "--off",
        action="append",
        default=["unicode_base"],
        metavar="GROUP",
        help="also turn off this test group (unicode_base is always off: the guest's user cannot write to C:\\Users)",
    )
    command.add_argument("--edition", help="the `edition` of the recipe the ISO's guest is built with, if it has one")
    command.add_argument("--product-key", help="the `product-key` of that recipe, if it has one")
    command.set_defaults(run=test)

    args = parser.parse_args()
    if args.run is test and args.suite != "windows-guest" and (args.edition, args.product_key) != (None, None):
        parser.error("--edition and --product-key are for the windows-guest suite")
    args.run(args)


if __name__ == "__main__":
    main()
