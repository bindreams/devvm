"""Tests for the licence parsing in third_party.py, on licence fields as `pacman -Qi` prints them.

Run: uv run --with pytest pytest qemu/test_third_party.py

The strings are `%LICENSE%` entries of the MSYS2 ucrt64 package database (two constructed cases are marked). `pacman -Qi` joins the entries of one
package with two spaces; an entry is `spdx:<expression>` or `<component>:spdx:<expression>`.
"""

import os
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import third_party  # noqa: E402
import third_party_homebrew as homebrew  # noqa: E402
import third_party_msys2 as msys2  # noqa: E402
from third_party_msys2 import TEXTS, licence_files, msys_prefix  # noqa: E402
from third_party import (  # noqa: E402
    Failure,
    Package,
    FIRMWARE_LICENCES,
    classify,
    copy_firmware_licences,
    share_inventory,
    spdx_ids,
    write_source_offer,
    write_third_party,
)


# (package, licence field as pacman -Qi prints it, SPDX ids, class). The first block is what the QEMU bundle contains.
BUNDLED = [
    ("glib2", "spdx:LGPL-2.1-or-later", ["LGPL-2.1-or-later"], "copyleft"),
    (
        "libiconv",
        "spdx:LGPL-2.1-or-later  documentation:spdx:GPL-3.0-or-later",
        ["LGPL-2.1-or-later", "GPL-3.0-or-later"],
        "copyleft",
    ),
    (
        "gettext-runtime",
        "spdx:GPL-3.0-or-later AND LGPL-2.1-or-later",
        ["GPL-3.0-or-later", "LGPL-2.1-or-later"],
        "copyleft",
    ),
    ("pcre2", "spdx:BSD-3-Clause", ["BSD-3-Clause"], "permissive"),
    ("pixman", "spdx:MIT", ["MIT"], "permissive"),
    ("libslirp", "spdx:BSD-3-Clause", ["BSD-3-Clause"], "permissive"),
    ("winpthreads", "spdx:MIT AND BSD-3-Clause", ["MIT", "BSD-3-Clause"], "permissive"),
    ("zlib", "spdx:Zlib", ["Zlib"], "permissive"),
]

OTHER = [
    (
        "gcc-libs",
        "spdx:GPL-3.0-or-later WITH GCC-exception-3.1 AND GFDL-1.3-or-later",
        ["GPL-3.0-or-later", "GFDL-1.3-or-later"],
        "copyleft",
    ),
    ("xz", "spdx:0BSD AND LGPL-2.1-or-later AND GPL-2.0-or-later", ["0BSD", "LGPL-2.1-or-later", "GPL-2.0-or-later"], "copyleft"),
    ("0bsd only", "spdx:0BSD", ["0BSD"], "permissive"),
    ("clang", "spdx:Apache-2.0 WITH LLVM-exception", ["Apache-2.0"], "permissive"),
    ("b3sum", "spdx:CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception", ["CC0-1.0", "Apache-2.0", "Apache-2.0"], "permissive"),
    ("fltk", "spdx:LGPL-2.0-or-later WITH FLTK-exception", ["LGPL-2.0-or-later"], "copyleft"),
    ("dragonbox", "spdx:Apache-2.0 WITH LLVM-exception OR BSL-1.0", ["Apache-2.0", "BSL-1.0"], "permissive"),
    # Constructed, to cover parentheses and a second component.
    ("grouped", "spdx:(MIT OR Apache-2.0) AND GPL-2.0-only", ["MIT", "Apache-2.0", "GPL-2.0-only"], "copyleft"),
    ("two components", "spdx:MIT  docs:spdx:CC0-1.0", ["MIT", "CC0-1.0"], "permissive"),
]


@pytest.mark.parametrize(("package", "field", "ids", "klass"), BUNDLED + OTHER)
def test_spdx_ids_of_a_real_msys2_field(package, field, ids, klass):
    assert spdx_ids(field) == ids


@pytest.mark.parametrize(("package", "field", "ids", "klass"), BUNDLED + OTHER)
def test_class_of_a_real_msys2_field(package, field, ids, klass):
    assert classify(field, package) == klass


@pytest.mark.parametrize(
    "field",
    [
        "",
        "   ",
        "spdx:Frobnicate-1.0",
        "spdx:MIT AND Frobnicate-1.0",
        "documentation:spdx:Frobnicate-1.0",
        "custom:BSD",
        "custom:SIL OFL1.1",
        "spdx-GPL-3.0-or-later",
        "unknown",
        "NONE",
        "spdx:MIT AND NONE",
        "spdx:GPL-2.0-only OR UNKNOWN",
        "spdx:MIT  docs:spdx:none",
    ],
)
def test_an_unknown_or_missing_licence_fails_the_build(field):
    with pytest.raises(Failure):
        classify(field, "pkg")


# The licence files each bundled package installs, as the MSYS2 ucrt64 database lists them (relative to the root).
LICENCE_FILES = {
    "dtc": ["dtc/GPL"],
    "gettext-runtime": [
        "gettext-runtime/COPYING",
        "gettext-runtime/intl/COPYING.LIB",
        "gettext-runtime/libasprintf/COPYING",
        "gettext-runtime/libasprintf/COPYING.LIB",
    ],
    "glib2": ["glib2/COPYING"],
    "libiconv": [
        "libiconv/COPYING",
        "libiconv/COPYING.LIB",
        "libiconv/README",
        "libiconv/libcharset/COPYING.LIB",
    ],
    "libslirp": ["libslirp/COPYRIGHT"],
    "pcre2": ["pcre2/COPYING", "pcre2/LICENCE.md"],
    "pixman": ["pixman/COPYING"],
    "winpthreads": ["winpthreads/COPYING"],
    "zlib": ["zlib/LICENSE"],
}


def pacman_ql(package: str, files: list[str]) -> str:
    """What `pacman -Ql` prints: every directory above each file too, one `<package> <absolute path>` per line."""
    paths = ["/ucrt64/", "/ucrt64/bin/", "/ucrt64/bin/tool.exe", "/ucrt64/share/", "/ucrt64/share/licenses/"]
    for file in files:
        parts = file.split("/")
        paths += [f"/ucrt64/share/licenses/{'/'.join(parts[:i])}/" for i in range(1, len(parts))]
        paths.append(f"/ucrt64/share/licenses/{file}")
    return "\n".join(f"mingw-w64-ucrt-x86_64-{package} {path}" for path in dict.fromkeys(paths)) + "\n"


@pytest.mark.parametrize("package", LICENCE_FILES)
def test_licence_files_of_a_bundled_package(package):
    files = LICENCE_FILES[package]
    found = licence_files(pacman_ql(package, files), "/ucrt64")
    # (path under the prefix, path under licenses/<package>/): the package's own directory level is dropped.
    assert found == [(f"share/licenses/{f}", Path(f).relative_to(package)) for f in files]


def test_a_package_without_licence_files_yields_none():
    assert licence_files("pkg /ucrt64/bin/\npkg /ucrt64/bin/x.dll\n", "/ucrt64") == []


@pytest.mark.msys2
def test_the_prefix_is_posix_even_when_the_environment_holds_a_windows_path(monkeypatch):
    # An MSYS2 shell hands a native Windows program (the UCRT64 python) MSYSTEM_PREFIX as `D:/a/_temp/msys64/ucrt64`,
    # while `pacman -Ql` prints `/ucrt64/...`. /usr exists in every MSYS2 and Git for Windows tree.
    windows = subprocess.run(["cygpath", "-m", "/usr"], capture_output=True, text=True, check=True).stdout.strip()
    assert windows != "/usr"
    monkeypatch.setenv("MSYSTEM_PREFIX", windows)
    posix, native = msys_prefix()
    assert posix == "/usr"
    assert os.path.samefile(native, windows)


# The release text and the mirrored file names -------------------------------------------------------------------------


def package(version: str, klass: str = "copyleft") -> Package:
    licence = "spdx:LGPL-2.1-or-later"
    return msys2.package("mingw-w64-ucrt-x86_64-foo", version, licence, klass, "mingw-w64-foo", ["foo.dll"])


def test_the_mirrored_name_replaces_characters_github_may_rewrite():
    # MSYS2 writes the epoch of "1:2.0-1" as "1~2.0-1"; GitHub rewrites "~" in asset names. The mirror name is
    # deterministic and uses only [A-Za-z0-9._-].
    assert package("1:2.0-1").origin_asset == "mingw-w64-foo-1~2.0-1.src.tar.zst"
    assert package("1:2.0-1").mirror_asset == "mingw-w64-foo-1_2.0-1.src.tar.zst"
    assert package("2.0+r3-1").mirror_asset == "mingw-w64-foo-2.0_r3-1.src.tar.zst"
    assert package("2.0-1").mirror_asset == package("2.0-1").origin_asset


def test_the_third_party_text_names_the_mirror_and_the_msys2_file_name_when_they_differ(tmp_path):
    write_third_party(tmp_path, [package("1:2.0-1")], "qemu-1.2.3-1", "o/r", ["  share/x: y"], TEXTS)
    text = (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8")
    assert "/releases/download/qemu-1.2.3-1/mingw-w64-foo-1_2.0-1.src.tar.zst" in text
    assert "MSYS2 file name: mingw-w64-foo-1~2.0-1.src.tar.zst" in text

    write_third_party(tmp_path, [package("2.0-1")], "qemu-1.2.3-1", "o/r", [], TEXTS)
    assert "MSYS2 file name" not in (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8")


def test_the_source_offer_lists_the_mirror_names(tmp_path):
    write_source_offer(tmp_path, [package("1:2.0-1")], "qemu-1.2.3-1", "o/r", TEXTS)
    assert "mingw-w64-foo-1_2.0-1.src.tar.zst" in (tmp_path / "SOURCE.txt").read_text(encoding="utf-8")


def test_the_source_offer_names_the_patches_applied_to_the_tarball(tmp_path):
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", TEXTS)
    assert "qemu/patches/*.patch" in (tmp_path / "SOURCE.txt").read_text(encoding="utf-8")


def test_the_released_texts_send_readers_to_the_patch_line_build_sh_writes(tmp_path):
    write_third_party(tmp_path, [], "qemu-1.2.3-1", "o/r", [], TEXTS)
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", TEXTS)
    build_sh = (Path(third_party.__file__).parent / "build.sh").read_text(encoding="utf-8")
    assert f'echo "{third_party.PATCHES_LABEL} ' in build_sh
    for name in ("THIRD-PARTY.txt", "SOURCE.txt"):
        assert third_party.PATCHES_LABEL in (tmp_path / name).read_text(encoding="utf-8")


def test_third_party_names_the_tarball_and_the_file_that_lists_its_patches(tmp_path):
    write_third_party(tmp_path, [], "qemu-1.2.3-1", "o/r", [], TEXTS)
    lines = (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8").splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith("  Source:"))
    line = " ".join(lines[start : start + 2])
    assert f"/releases/download/qemu-1.2.3-1/qemu-{third_party.QEMU_VERSION}.tar.xz" in line
    assert "BUILD-INFO.txt" in line
    assert "SOURCE.txt" not in line


def test_the_source_offer_describes_the_build_scripts_as_carrying_the_patches(tmp_path):
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", TEXTS)
    text = (tmp_path / "SOURCE.txt").read_text(encoding="utf-8")
    (bullet,) = [b for b in text.split("\n  - ") if b.startswith("qemu-1.2.3-1-build-scripts.tar.gz")]
    assert "the patches" in bullet


def test_qemu_is_gpl_2_as_a_whole_not_or_later(tmp_path):
    write_third_party(tmp_path, [], "qemu-1.2.3-1", "o/r", [], TEXTS)
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", TEXTS)
    for name in ("THIRD-PARTY.txt", "SOURCE.txt"):
        text = (tmp_path / name).read_text(encoding="utf-8")
        assert "GPL-2.0 as a whole" in text
        assert "GPL-2.0-or-later" not in text


# The firmware and ROM inventory ---------------------------------------------------------------------------------------


def tree(root: Path, *files: str) -> Path:
    for name in files:
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text("x")
    return root


def source_tree(root: Path, *prebuilt: str) -> Path:
    """A stand-in for the extracted QEMU tarball with the recipe files and source directories the inventory names."""
    tree(root, "roms/Makefile", "roms/edk2-build.config")
    for directory in ("seabios", "ipxe", "qboot", "vbootrom", "edk2"):
        tree(root, f"roms/{directory}/README")
    tree(root, "pc-bios/optionrom/kvmvapic.S", "pc-bios/optionrom/linuxboot_dma.c", "pc-bios/optionrom/multiboot_dma.S")
    tree(root, "pc-bios/optionrom/pvh.S")
    return tree(root, *prebuilt)


def test_every_blob_is_listed_with_its_prebuilt_file_and_source(tmp_path):
    share = tree(tmp_path / "share", "bios-256k.bin", "edk2-x86_64-code.fd", "kvmvapic.bin", "keymaps/en-us")
    src = source_tree(
        tmp_path / "src",
        "pc-bios/bios-256k.bin",
        "pc-bios/edk2-x86_64-code.fd.bz2",
        "pc-bios/kvmvapic.bin",
        "pc-bios/keymaps/en-us",
    )
    text = "\n".join(share_inventory(share, src))
    assert "share/bios-256k.bin: pc-bios/bios-256k.bin, source roms/seabios" in text
    assert "share/edk2-x86_64-code.fd: pc-bios/edk2-x86_64-code.fd.bz2, source roms/edk2" in text
    assert "share/kvmvapic.bin: pc-bios/kvmvapic.bin, source pc-bios/optionrom" in text
    assert "share/keymaps/: pc-bios/keymaps/, source pc-bios/keymaps" in text


def test_a_file_in_share_with_no_inventory_entry_fails(tmp_path):
    share = tree(tmp_path / "share", "mystery.bin")
    with pytest.raises(Failure, match=r"share/mystery\.bin"):
        share_inventory(share, source_tree(tmp_path / "src", "pc-bios/mystery.bin"))


def test_an_empty_directory_in_share_fails(tmp_path):
    share = tmp_path / "share"
    (share / "keymaps").mkdir(parents=True)
    with pytest.raises(Failure, match="holds no file"):
        share_inventory(share, source_tree(tmp_path / "src"))


def test_a_blob_missing_from_the_tarball_fails(tmp_path):
    share = tree(tmp_path / "share", "bios-256k.bin")
    with pytest.raises(Failure, match=r"pc-bios/bios-256k\.bin"):
        share_inventory(share, source_tree(tmp_path / "src"))


def test_a_source_directory_missing_from_the_tarball_fails(tmp_path):
    share = tree(tmp_path / "share", "bios-256k.bin")
    src = source_tree(tmp_path / "src", "pc-bios/bios-256k.bin")
    (src / "roms/seabios/README").unlink()
    (src / "roms/seabios").rmdir()
    with pytest.raises(Failure, match="roms/seabios"):
        share_inventory(share, src)


def test_a_source_directory_with_no_file_in_it_fails(tmp_path):
    # An unpopulated submodule directory exists but holds nothing to build from.
    share = tree(tmp_path / "share", "bios-256k.bin")
    src = source_tree(tmp_path / "src", "pc-bios/bios-256k.bin")
    (src / "roms/seabios/README").unlink()
    with pytest.raises(Failure, match="roms/seabios"):
        share_inventory(share, src)


def test_a_directory_whose_files_have_different_sources_fails(tmp_path, monkeypatch):
    monkeypatch.setattr(
        third_party, "BLOB_SOURCES", (("maps/*.a", "roms/seabios"), ("maps/*.b", "roms/ipxe"))
    )
    share = tree(tmp_path / "share", "maps/x.a", "maps/y.b")
    src = source_tree(tmp_path / "src", "pc-bios/maps/x.a", "pc-bios/maps/y.b")
    with pytest.raises(Failure, match=r"maps.*roms/seabios.*roms/ipxe|maps.*roms/ipxe.*roms/seabios"):
        share_inventory(share, src)


def test_a_star_in_a_blob_pattern_does_not_cross_a_directory_boundary(tmp_path):
    # keymaps/* is one directory deep: a nested file has no entry rather than inheriting keymaps' source.
    share = tree(tmp_path / "share", "keymaps/en-us", "keymaps/nested/de")
    src = source_tree(tmp_path / "src", "pc-bios/keymaps/en-us", "pc-bios/keymaps/nested/de")
    with pytest.raises(Failure, match=r"share/keymaps/nested/de"):
        share_inventory(share, src)


def test_the_third_party_text_says_each_source_directory_holds_its_own_recipe(tmp_path):
    write_third_party(tmp_path, [], "qemu-1.2.3-1", "o/r", [], TEXTS)
    text = (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8")
    assert "roms/Makefile" in text and "roms/edk2-build.config" in text
    assert "pc-bios/optionrom/Makefile" in text
    assert "its own build recipe" in text


# The licence texts of the firmware projects ---------------------------------------------------------------------------


def firmware_source(root: Path) -> Path:
    for project, (directory, names) in FIRMWARE_LICENCES.items():
        for name in names:
            tree(root, f"{directory}/{name}")
            (root / directory / name).write_text(f"{project}/{name}")
    return root


def test_the_firmware_licence_texts_are_copied_under_licenses_qemu_firmware(tmp_path):
    src = firmware_source(tmp_path / "src")
    stage = tmp_path / "stage"
    copy_firmware_licences(stage, src)
    assert (stage / "licenses/qemu-firmware/seabios/COPYING.LESSER").read_text() == "seabios/COPYING.LESSER"
    assert (stage / "licenses/qemu-firmware/ipxe/COPYING.UBDL").read_text() == "ipxe/COPYING.UBDL"
    assert (stage / "licenses/qemu-firmware/vbootrom/LICENSE").read_text() == "vbootrom/LICENSE"
    assert (stage / "licenses/qemu-firmware/qboot/LICENSE").read_text() == "qboot/LICENSE"


def test_a_missing_firmware_licence_file_fails_and_names_it(tmp_path):
    src = firmware_source(tmp_path / "src")
    (src / "roms/ipxe/COPYING.UBDL").unlink()
    with pytest.raises(Failure, match=r"roms/ipxe/COPYING\.UBDL"):
        copy_firmware_licences(tmp_path / "stage", src)


def test_the_third_party_text_names_the_firmware_licence_directory(tmp_path):
    write_third_party(tmp_path, [], "qemu-1.2.3-1", "o/r", [], TEXTS)
    text = (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8")
    assert "licenses/qemu-firmware/<project>/" in text
    for project in FIRMWARE_LICENCES:
        assert project in text


# Homebrew -------------------------------------------------------------------------------------------------------------

# (formula, licence as `brew info --json=v2` states it, class): the formulae the macOS bundle holds.
HOMEBREW = [
    ("glib", "LGPL-2.1-or-later", "copyleft"),
    ("gettext", "GPL-3.0-or-later AND LGPL-2.1-or-later", "copyleft"),
    ("pcre2", "BSD-3-Clause", "permissive"),
    ("pixman", "MIT", "permissive"),
    ("dtc", "GPL-2.0-or-later OR BSD-2-Clause", "copyleft"),
]


@pytest.mark.parametrize(("formula", "licence", "klass"), HOMEBREW)
def test_class_of_a_homebrew_licence(formula, licence, klass):
    assert classify(licence, formula) == klass


# Paths below the top directory of the upstream archives of HOMEBREW, and whether each is a licence text.
LICENCE_PATHS = [
    ("COPYING", True),  # glib, pixman
    ("LICENSES/LGPL-2.1-or-later.txt", True),  # glib
    ("subprojects/gvdb/LICENSES/LGPL-2.1-or-later.txt", True),
    ("gettext-runtime/intl/COPYING.LIB", True),  # gettext: libintl's own LGPL text
    ("LICENCE.md", True),  # pcre2
    ("COPYRIGHT", True),  # libslirp (built from source, its archive is read the same way)
    ("GPL", True),  # dtc
    ("BSD-2-Clause", True),  # dtc
    ("README.license", True),  # dtc
    ("Makefile", False),
    ("README.md", False),
    ("libfdt/fdt.c", False),
    ("tests/gpl-test.c", False),
    # Constructed: source files named like a licence, and licence texts with a family or version suffix.
    ("src/license.c", False),
    ("include/copyright.h", False),
    ("notice-tool.py", False),
    ("gpl-test.c", False),
    ("LICENSE-MIT", True),
    ("LICENSE_1_0.txt", True),
    ("COPYING.LESSER", True),
    ("LGPL-2.1", True),
    ("LICENSES/GPL-2.0-or-later", True),
    ("COPYING.GPLv2", True),
    ("COPYING.LGPLv3", True),
    ("LICENSE.APACHE2", True),
    ("LICENSE.BSD-3-Clause", True),
    ("COPYING.RUNTIME", True),
    ("COPYING.m4", False),
    ("src/license.rs", False),
    ("tools/copyright.py", False),
    ("license.go", False),
    ("web/license.js", False),
    ("scripts/copyright.sh", False),
    ("src/License.pm", False),
    ("COPYING.in", False),
    ("COPYING.am", False),
    # Translated texts: the extension is a language code.
    ("COPYING.de", True),
    ("COPYING.pl", True),
    ("LICENSE.cs", True),
]


@pytest.mark.parametrize(("path", "expected"), LICENCE_PATHS)
def test_a_licence_text_in_an_upstream_archive_is_found_by_its_name(path, expected):
    assert homebrew.is_licence_file(PurePosixPath(path)) is expected


def test_the_keg_version_carries_the_revision_when_there_is_one():
    assert homebrew.pkg_version({"versions": {"stable": "2.90.2"}, "revision": 0}) == "2.90.2"
    assert homebrew.pkg_version({"versions": {"stable": "2.90.2"}, "revision": 1}) == "2.90.2_1"


def homebrew_formula(patches: list[dict], resources: list[dict]) -> homebrew.Formula:
    package = Package("foo", "1.0", "LGPL-2.1-or-later", "copyleft", "", "homebrew-foo-1.0.src.tar.gz", "")
    return homebrew.Formula(package, "https://e.org/foo-1.0.tar.gz", "0" * 64, "abc123", "Formula/f/foo.rb",
                            patches, resources)  # fmt: skip


def test_mirrored_patches_and_resources_with_one_file_name_are_all_kept():
    formula = homebrew_formula(
        [{"kind": "external", "url": f"https://e.org/{d}/fix.patch", "sha256": "1" * 64} for d in ("a", "b")],
        [{"url": f"https://e.org/{d}/data.tar.gz", "sha256": "2" * 64} for d in ("a", "b")],
    )
    members = [str(part.member) for part in homebrew.parts(formula)]
    assert members == [
        "patches/0-fix.patch", "patches/1-fix.patch", "resources/0-data.tar.gz", "resources/1-data.tar.gz"
    ]  # fmt: skip


def test_a_local_patch_is_fetched_from_the_formula_commit_by_its_path_in_the_tap():
    patches = [{"kind": "inline"}, {"kind": "local", "file": "Patches/foo/a.diff"}]
    (part,) = homebrew.parts(homebrew_formula(patches, []))
    assert part.url == f"{homebrew.RAW_CORE}/abc123/Patches/foo/a.diff"
    assert str(part.member) == "patches/1-a.diff"
    assert part.in_core


@pytest.mark.parametrize("file", ["/opt/homebrew/Library/Taps/homebrew/homebrew-core/a.diff", "../../outside.diff"])
def test_a_local_patch_outside_the_tap_fails(file):
    with pytest.raises(Failure, match="outside"):
        homebrew.parts(homebrew_formula([{"kind": "local", "file": file}], []))


def test_the_homebrew_source_offer_names_lib_and_the_patches_and_no_windows_manifest(tmp_path):
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", homebrew.TEXTS)
    text = (tmp_path / "SOURCE.txt").read_text(encoding="utf-8")
    assert "qemu/patches/*.patch" in text
    assert third_party.PATCHES_LABEL in text
    assert "lib/" in text
    assert "devvm.manifest" not in text


# libslirp, built from source ------------------------------------------------------------------------------------------


def test_the_libslirp_pin_names_one_version_in_its_version_url_and_a_sha256():
    pin = third_party.PIN
    version = pin["LIBSLIRP_VERSION"]
    assert pin["LIBSLIRP_URL"].endswith(f"/v{version}/libslirp-v{version}.tar.gz")
    assert re.fullmatch(r"[0-9a-f]{64}", pin["LIBSLIRP_SHA256"])
    assert pin["LIBSLIRP_URL"].startswith("https://")


def test_libslirp_is_documented_as_built_from_the_pinned_source_not_as_a_homebrew_formula(tmp_path):
    package = homebrew.libslirp_package()
    assert (package.name, package.version) == ("libslirp", third_party.PIN["LIBSLIRP_VERSION"])
    assert (package.licenses, package.klass) == ("BSD-3-Clause", "permissive")
    assert package.files == ["libslirp.0.dylib"]

    write_third_party(tmp_path, [package], "qemu-1.2.3-1", "o/r", [], homebrew.TEXTS)
    text = (tmp_path / "THIRD-PARTY.txt").read_text(encoding="utf-8")
    assert third_party.PIN["LIBSLIRP_URL"] in text
    assert "qemu/libslirp-patches/*.patch" in text
    assert "homebrew" not in text.lower().split("libslirp 4.", 1)[1]


def test_the_homebrew_source_offer_names_the_libslirp_patches(tmp_path):
    write_source_offer(tmp_path, [], "qemu-1.2.3-1", "o/r", homebrew.TEXTS)
    assert "qemu/libslirp-patches/*.patch" in (tmp_path / "SOURCE.txt").read_text(encoding="utf-8")
