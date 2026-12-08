#!/usr/bin/env python3
"""Document and mirror the libraries bundled with QEMU: from MSYS2 on Windows (third_party_msys2.py, run in the MSYS2
UCRT64 shell after `pe_deps.py bundle`), from Homebrew on macOS (third_party_homebrew.py, run after
`macho_deps.py bundle`).

    third_party.py --stage <dir> --sources <dir> --qemu-source <dir> --tag <release tag> --repo <owner/repo>

For every bundled library: find the owning package, classify its licence (an unknown or missing licence fails), copy its
licence files into `<stage>/licenses/<package>/`, and for copyleft packages put the source archive of the installed
version into `<sources>` (it becomes a release asset). Writes `THIRD-PARTY.txt` and `SOURCE.txt` into the stage;
THIRD-PARTY.txt also inventories every file under `<stage>/share` against the extracted QEMU source. Standard library
only.
"""

import argparse
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

# Licence families whose terms require offering the source: mirrored.
COPYLEFT = ("GPL", "LGPL", "AGPL", "MPL", "EPL", "CDDL", "EUPL", "OSL", "GFDL")
# Licences that ask only for attribution. Anything else is unknown and fails the build: add it here after reading it.
PERMISSIVE = (
    "MIT", "BSD", "ISC", "ZLIB", "APACHE", "BSL", "CC0", "UNLICENSE", "X11", "LIBPNG", "CURL", "HPND", "UNICODE",
    "OPENSSL", "BZIP2", "FTL", "IJG", "0BSD",
)  # fmt: skip

QEMU_LICENCE = "GPL-2.0 as a whole; individual files carry their own terms, see licenses/qemu/LICENSE"

# The prebuilt firmware and ROMs left in share/ (build.sh `prune`), by the directory of the QEMU tarball that holds
# their source. A file in share/ matching none of these fails the build: add it here after finding its source.
BLOB_SOURCES = (
    ("edk2-*.fd", "roms/edk2"),
    ("bios*.bin", "roms/seabios"),
    ("vgabios*.bin", "roms/seabios"),
    ("qboot.rom", "roms/qboot"),
    ("pxe-*.rom", "roms/ipxe"),
    ("efi-*.rom", "roms/ipxe"),
    ("*_bootrom.bin", "roms/vbootrom"),
    ("kvmvapic.bin", "pc-bios/optionrom"),
    ("linuxboot_dma.bin", "pc-bios/optionrom"),
    ("multiboot_dma.bin", "pc-bios/optionrom"),
    ("pvh.bin", "pc-bios/optionrom"),
    ("keymaps/*", "pc-bios/keymaps"),
)
# Licence texts of the projects whose prebuilt firmware ships in share/, by the tarball directory that holds them.
# Copied to licenses/qemu-firmware/<project>/; the build fails if one is missing. edk2 is in edk2-licenses.txt.
FIRMWARE_LICENCES = {
    "seabios": ("roms/seabios", ("COPYING", "COPYING.LESSER")),
    "ipxe": ("roms/ipxe", ("COPYING", "COPYING.GPLv2", "COPYING.UBDL")),
    "vbootrom": ("roms/vbootrom", ("LICENSE",)),
    "qboot": ("roms/qboot", ("LICENSE",)),
}
# The top-level recipes that produce the prebuilt files from roms/; named in THIRD-PARTY.txt. Each source directory
# also holds its own build recipe (option ROMs: pc-bios/optionrom/Makefile; vbootrom: a Makefile per chip directory).
BLOB_RECIPES = ("roms/Makefile", "roms/edk2-build.config")


HERE = Path(__file__).resolve().parent
PIN = dict(line.split("=", 1) for line in (HERE / "pin.env").read_text().splitlines() if "=" in line)
QEMU_VERSION = PIN["QEMU_VERSION"]
# The line of BUILD-INFO.txt that lists the applied patches; build.sh writes it, the texts below point readers at it.
PATCHES_LABEL = "Patches applied:"


class Failure(Exception):
    """A condition that must stop the build, with the message to show."""


@dataclass
class Package:
    """A bundled library package as THIRD-PARTY.txt and SOURCE.txt describe it."""

    name: str  # as shown, and the directory of its licence texts under licenses/
    version: str
    licenses: str
    klass: str
    recipe: str  # URL of the recipe that built it
    mirror_asset: str  # the release asset holding its source (copyleft only)
    origin_asset: str  # the source archive's name where it came from, when it is not `mirror_asset`
    files: list[str] = field(default_factory=list)


@dataclass(frozen=True)
class Texts:
    """The wording of THIRD-PARTY.txt and SOURCE.txt that depends on where the libraries come from."""

    libraries: str  # THIRD-PARTY.txt heading of the library list
    recipe: str  # label of a package's recipe URL
    origin: str  # label of a package's `origin_asset`
    qemu_changes: str  # SOURCE.txt: how the build changes the QEMU tarball
    archives: str  # SOURCE.txt: what each mirrored source archive holds
    replace: str  # SOURCE.txt: how the libraries can be replaced (LGPL section 6)


def asset_name(name: str) -> str:
    """A release asset name for `name`. GitHub rewrites characters such as `~` in asset names, so anything outside
    [A-Za-z0-9._-] becomes `_` here, deterministically, instead of depending on what GitHub does."""
    return re.sub(r"[^A-Za-z0-9._-]", "_", name)


def fetch(url: str, dest: Path) -> None:
    done = subprocess.run(["curl", "-fsSL", "-o", str(dest), url], capture_output=True, text=True)
    if done.returncode != 0:
        raise Failure(f"cannot download {url}: {done.stderr.strip() or done.returncode}")


# Licence classification -----------------------------------------------------------------------------------------------


def spdx_ids(licenses: str) -> list[str]:
    """The licence identifiers in a licence field.

    MSYS2 writes each entry as `spdx:<expression>` or `<component>:spdx:<expression>` and pacman joins the entries with
    two spaces, so `spdx:LGPL-2.1-or-later  documentation:spdx:GPL-3.0-or-later` holds two; Homebrew writes a bare
    expression. Expressions use AND, OR, WITH and parentheses; the operand of WITH is an exception, not a licence.
    Anything else (`custom:BSD`, a bare legacy name, NONE, UNKNOWN) is returned as written for the caller to classify.
    """
    ids = []
    after_with = False
    for token in re.split(r"[\s(),]+", licenses):
        token = re.sub(r"^(?:[^\s:]+:)*spdx:", "", token, flags=re.IGNORECASE)
        if not token:
            continue
        if token.upper() == "WITH":
            after_with = True
        elif token.upper() in ("AND", "OR"):
            after_with = False
        elif after_with:
            after_with = False
        else:
            ids.append(token)
    return ids


def classify(licenses: str, package: str) -> str:
    """"copyleft" or "permissive"; raises Failure for an empty or unrecognised licence."""
    tokens = spdx_ids(licenses)
    if not tokens:
        raise Failure(f"{package}: the package states no licence ({licenses!r})")

    unknown = [t for t in tokens if not t.upper().startswith(COPYLEFT + PERMISSIVE)]
    if unknown:
        raise Failure(f"{package}: unrecognised licence {', '.join(unknown)} in {licenses!r}; classify it in third_party.py")
    return "copyleft" if any(t.upper().startswith(COPYLEFT) for t in tokens) else "permissive"


# Firmware -------------------------------------------------------------------------------------------------------------


def copy_firmware_licences(stage: Path, qemu_source: Path) -> None:
    """Copy the licence texts of FIRMWARE_LICENCES from the extracted tarball to `<stage>/licenses/qemu-firmware/`."""
    missing = [f"{directory}/{name}" for directory, names in FIRMWARE_LICENCES.values() for name in names
               if not (qemu_source / directory / name).is_file()]  # fmt: skip
    if missing:
        raise Failure(f"licence files not in the QEMU tarball: {', '.join(missing)}")
    for project, (directory, names) in FIRMWARE_LICENCES.items():
        target = stage / "licenses" / "qemu-firmware" / project
        target.mkdir(parents=True, exist_ok=True)
        for name in names:
            shutil.copyfile(qemu_source / directory / name, target / name)


def blob_matches(pattern: str, file: str) -> bool:
    """Whether a BLOB_SOURCES pattern matches a path under share/. `*` stays inside one path component."""
    return re.fullmatch(re.escape(pattern).replace(r"\*", "[^/]*"), file) is not None


def share_inventory(share: Path, qemu_source: Path) -> list[str]:
    """One line per entry of `share`: the prebuilt file in the tarball and the directory holding its source (a
    directory is one line, its files copied from the same directory of the tarball). Fails for a file with no entry
    in BLOB_SOURCES and for any named path that `qemu_source` (the extracted tarball) lacks."""
    missing = [path for path in BLOB_RECIPES if not (qemu_source / path).is_file()]
    lines = []
    for entry in sorted(share.iterdir()):
        files = [entry.name]
        if entry.is_dir():
            files = sorted(p.relative_to(share).as_posix() for p in entry.rglob("*") if p.is_file())
        if not files:
            raise Failure(f"share/{entry.name}/ holds no file")
        prebuilt = []
        entry_sources = set()
        for file in files:
            sources = [source for pattern, source in BLOB_SOURCES if blob_matches(pattern, file)]
            if not sources:
                raise Failure(f"share/{file} has no entry in BLOB_SOURCES; find its source in the tarball and add it")
            entry_sources.add(sources[0])
            candidates = [f"pc-bios/{file}", f"pc-bios/{file}.bz2"]
            found = next((c for c in candidates if (qemu_source / c).is_file()), None)
            if found is None:
                missing.append(candidates[0])
            if not (qemu_source / sources[0]).is_dir() or not any((qemu_source / sources[0]).iterdir()):
                missing.append(sources[0])
            prebuilt.append(found)
        if len(entry_sources) != 1:
            raise Failure(f"share/{entry.name}/ has files from different sources: {', '.join(sorted(entry_sources))}")
        (source,) = entry_sources
        if entry.is_dir():
            lines.append(f"  share/{entry.name}/: pc-bios/{entry.name}/, source {source}")
        else:
            lines.append(f"  share/{entry.name}: {prebuilt[0]}, source {source}")
    if missing:
        raise Failure(f"not in the QEMU tarball, or an empty directory: {', '.join(dict.fromkeys(missing))}")
    return lines


# The texts ------------------------------------------------------------------------------------------------------------


def write_third_party(
    stage: Path, packages: list[Package], tag: str, repo: str, inventory: list[str], texts: Texts
) -> None:
    release = f"https://github.com/{repo}/releases/download/{tag}"
    lines = [
        "Third-party components in this QEMU build",
        "=========================================",
        "",
        f"QEMU ({QEMU_LICENCE})",
        f"  Source: {release}/qemu-{QEMU_VERSION}.tar.xz, the tarball the build started from;",
        f"  the `{PATCHES_LABEL}` line of BUILD-INFO.txt lists the patches applied to it.",
        "",
        "Firmware, ROMs and keymaps (share/): prebuilt files that ship inside the QEMU tarball, not rebuilt here.",
        "Each line names the file in the tarball and the tarball directory that holds its source. That directory",
        f"holds its own build recipe (option ROMs: pc-bios/optionrom/Makefile); {' and '.join(BLOB_RECIPES)}",
        "drive the builds. Provenance and licences: licenses/qemu/pc-bios-README, licenses/qemu/edk2-licenses.txt, and",
        f"licenses/qemu-firmware/<project>/ for {', '.join(FIRMWARE_LICENCES)}.",
        *inventory,
        "",
        texts.libraries,
        "",
    ]
    for package in sorted(packages, key=lambda p: p.name):
        lines += [
            f"{package.name} {package.version}",
            f"  Licence: {package.licenses} ({package.klass})",
            f"  Files: {', '.join(sorted(package.files))}",
            f"  Licence texts: licenses/{package.name}/",
            f"  {texts.recipe}: {package.recipe}",
        ]
        if package.klass == "copyleft":
            lines.append(f"  Source archive: {release}/{package.mirror_asset}")
            if package.mirror_asset != package.origin_asset:
                lines.append(f"    ({texts.origin}: {package.origin_asset})")
        else:
            lines.append("  Source archive: not mirrored (permissive licence)")
        lines.append("")
    (stage / "THIRD-PARTY.txt").write_text("\n".join(lines), encoding="utf-8", newline="\n")


def write_source_offer(stage: Path, packages: list[Package], tag: str, repo: str, texts: Texts) -> None:
    release = f"https://github.com/{repo}/releases/tag/{tag}"
    mirrored = [p.mirror_asset for p in sorted(packages, key=lambda p: p.name) if p.klass == "copyleft"]
    text = f"""Source code for this build
==========================

The complete corresponding source of everything in this archive is attached to the release it came from:

  {release}

  - qemu-{QEMU_VERSION}.tar.xz and .sig: the upstream QEMU source (GPL-2.0 as a whole), signature included. {texts.qemu_changes}
    (the `{PATCHES_LABEL}` line of BUILD-INFO.txt lists them with their hashes).
  - {tag}-build-scripts.tar.gz: qemu/ and .github/workflows/qemu.yaml at the commit that built it (BUILD-INFO.txt
    names the commit): the pin, the build script, the patches, the configure options and the workflow.
  - The source archives of the bundled LGPL/GPL libraries, {texts.archives}:
{chr(10).join(f"      {name}" for name in mirrored) or "      (none)"}
  - {tag}-qapi.zip: QEMU's QAPI schema (qapi/*.json).

{texts.replace}
(LGPL section 6). If a release asset is ever unavailable, ask for the source at
https://github.com/{repo}/issues and it will be provided for three years from the release date.
"""
    (stage / "SOURCE.txt").write_text(text, encoding="utf-8", newline="\n")


# Main -----------------------------------------------------------------------------------------------------------------


def generate(stage: Path, sources: Path, qemu_source: Path, tag: str, repo: str, origin) -> None:
    """`origin` is the module for where the libraries come from: `document(stage, sources)` and `TEXTS`."""
    inventory = share_inventory(stage / "share", qemu_source)
    packages = origin.document(stage, sources)
    copy_firmware_licences(stage, qemu_source)
    write_third_party(stage, packages, tag, repo, inventory, origin.TEXTS)
    write_source_offer(stage, packages, tag, repo, origin.TEXTS)
    for package in packages:
        print(f"{package.name} {package.version}: {package.licenses} ({package.klass}), {len(package.files)} files")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--sources", type=Path, required=True)
    parser.add_argument("--qemu-source", type=Path, required=True, help="the extracted QEMU tarball")
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", required=True)
    args = parser.parse_args()
    if sys.platform == "darwin":
        import third_party_homebrew as origin
    else:
        import third_party_msys2 as origin
    try:
        generate(args.stage, args.sources, args.qemu_source, args.tag, args.repo, origin)
    except Failure as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    # The platform modules import this file as `third_party`; run that module, not a second copy of it as __main__,
    # so the Failure they raise is the one main() catches.
    import third_party

    sys.exit(third_party.main())
