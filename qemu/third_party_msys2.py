"""The MSYS2 libraries bundled with the Windows QEMU (`bin/*.dll`): their packages, licence texts and source archives.
Runs in the MSYS2 UCRT64 shell; see third_party.py."""

import os
import re
import shutil
import subprocess
from pathlib import Path

from third_party import Failure, Package, Texts, asset_name, classify, fetch

SOURCES_URL = "https://repo.msys2.org/mingw/sources"
RECIPES_URL = "https://github.com/msys2/MINGW-packages/tree/master"
PREFIX = "mingw-w64-ucrt-x86_64-"

TEXTS = Texts(
    libraries="Libraries from MSYS2 (bin/*.dll), each built from the MSYS2 recipe and source archive named below.",
    recipe="MSYS2 recipe",
    origin="MSYS2 file name",
    qemu_changes="The build\n"
    "    patches this tarball in two ways: qemu/build.sh adds devvm.manifest to the source root and one line to\n"
    "    version.rc (it embeds the UTF-8 application manifest), and it applies qemu/patches/*.patch in name order",
    archives="exactly the versions in bin/",
    replace="The libraries are separate DLLs beside the executables. A modified build of the same source can replace a "
    "DLL in bin/",
)


def package(name: str, version: str, licenses: str, klass: str, base: str, dlls: list[str]) -> Package:
    """The package `name` (pkgbase `base`); MSYS2 writes an epoch "1:2.0-1" as "1~2.0-1" in its file names."""
    source_asset = f"{base}-{version.replace(':', '~')}.src.tar.zst"
    return Package(
        name=name.removeprefix(PREFIX),
        version=version,
        licenses=licenses,
        klass=klass,
        recipe=f"{RECIPES_URL}/{base}",
        mirror_asset=asset_name(source_asset),
        origin_asset=source_asset,
        files=dlls,
    )


# Everything that touches the system is below, so a check can replace it -----------------------------------------------


def pacman(*args: str) -> str:
    done = subprocess.run(["pacman", *args], capture_output=True, text=True)
    if done.returncode != 0:
        raise Failure(f"pacman {' '.join(args)} failed: {done.stderr.strip()}")
    return done.stdout


def msys_prefix() -> tuple[str, Path]:
    """The MSYSTEM prefix as `pacman` prints paths ("/ucrt64") and as Windows writes it.

    The MSYS2 shell converts POSIX paths in the environment of a native program (this python), so MSYSTEM_PREFIX can
    arrive as "D:/a/_temp/msys64/ucrt64"; `cygpath -u` maps either form back.
    """

    def cygpath(flag: str, path: str) -> str:
        return subprocess.run(["cygpath", flag, path], capture_output=True, text=True, check=True).stdout.strip()

    posix = cygpath("-u", os.environ["MSYSTEM_PREFIX"])
    return posix, Path(cygpath("-w", posix))


def package_base(name: str, version: str) -> str:
    """pkgbase of an installed package: `%BASE%` in its pacman database entry (`pacman -Qi` does not show it)."""
    local = subprocess.run(["cygpath", "-w", "/var/lib/pacman/local"], capture_output=True, text=True, check=True)
    for desc in Path(local.stdout.strip()).glob(f"{name}-*/desc"):
        fields = parse_desc(desc.read_text(encoding="utf-8"))
        if fields.get("NAME") == name and fields.get("BASE"):
            return fields["BASE"]
    raise Failure(f"no pkgbase in the pacman database for {name} {version}")


# Parsing --------------------------------------------------------------------------------------------------------------


def parse_desc(text: str) -> dict[str, str]:
    fields: dict[str, str] = {}
    for block in text.split("\n\n"):
        lines = block.strip().splitlines()
        if len(lines) >= 2 and lines[0].startswith("%") and lines[0].endswith("%"):
            fields[lines[0].strip("%")] = lines[1].strip()
    return fields


def parse_info(text: str) -> dict[str, str]:
    fields = {}
    for line in text.splitlines():
        match = re.match(r"^(\S[^:]*?)\s*:\s*(.*)$", line)
        if match:
            fields[match.group(1)] = match.group(2).strip()
    return fields


def licence_files(listing: str, prefix: str) -> list[tuple[str, Path]]:
    """The licence files in a `pacman -Ql` listing (`<package> <absolute path>` per line), as (path under `prefix`,
    path under `licenses/<package>/`). The package's own directory under share/licenses is dropped from the second."""
    root = f"{prefix}/share/licenses/"
    found = []
    for line in listing.splitlines():
        path = line.split(" ", 1)[1] if " " in line else ""
        if not path.startswith(root) or path.endswith("/"):
            continue
        inner = Path(path[len(root) :])
        found.append((path[len(prefix) + 1 :], Path(*inner.parts[1:] or inner.parts[-1:])))
    return found


# The work -------------------------------------------------------------------------------------------------------------


def collect(stage: Path) -> list[tuple[str, Package]]:
    """The packages owning `<stage>/bin/*.dll`, each with its full pacman name."""
    prefix, _ = msys_prefix()
    packages: dict[str, Package] = {}
    for dll in sorted((stage / "bin").glob("*.dll")):
        owner = pacman("-Qoq", f"{prefix}/bin/{dll.name}").strip()
        if not owner:
            raise Failure(f"{dll.name} is owned by no package")
        if owner not in packages:
            info = parse_info(pacman("-Qi", owner))
            version = info.get("Version")
            if not version:
                raise Failure(f"{owner}: pacman -Qi shows no version")
            licenses = info.get("Licenses", "")
            packages[owner] = package(
                owner, version, licenses, classify(licenses, owner), package_base(owner, version), []
            )
        packages[owner].files.append(dll.name)
    return list(packages.items())


def copy_licenses(stage: Path, packages: list[tuple[str, Package]]) -> None:
    prefix, native = msys_prefix()
    for owner, package in packages:
        listing = pacman("-Ql", owner)
        files = licence_files(listing, prefix)
        if not files:
            raise Failure(
                f"{owner}: the package installs no licence file under {prefix}/share/licenses; "
                f"pacman -Ql began: {listing.splitlines()[:5]}"
            )
        for relative, inner in files:
            target = stage / "licenses" / package.name / inner
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(native / relative, target)


def mirror_sources(sources: Path, packages: list[Package]) -> None:
    sources.mkdir(parents=True, exist_ok=True)
    for package in packages:
        target = sources / package.mirror_asset
        if package.klass == "copyleft" and not target.exists():
            fetch(f"{SOURCES_URL}/{package.origin_asset}", target)


def document(stage: Path, sources: Path) -> list[Package]:
    owned = collect(stage)
    copy_licenses(stage, owned)
    packages = [package for _, package in owned]
    mirror_sources(sources, packages)
    return packages
