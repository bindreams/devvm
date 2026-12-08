"""Tests for assets.py.

Run: uv run --with pytest pytest qemu/test_assets.py
"""

import argparse
import contextlib
import functools
import http.server
import random
import shutil
import subprocess
import sys
import threading
import tomllib
import zipfile
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import assets  # noqa: E402
import third_party  # noqa: E402
import third_party_msys2 as msys2  # noqa: E402


def zipped_size(tmp_path: Path, level: int) -> int:
    rng = random.Random(0)
    source = tmp_path / "data"
    source.write_text(" ".join(str(rng.randrange(5000)) for _ in range(200_000)))
    out = tmp_path / f"level{level}.zip"
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=level) as archive:
        assets.add_file(archive, "data", source)
    return out.stat().st_size


def test_add_file_compresses_at_the_level_of_the_archive(tmp_path):
    assert zipped_size(tmp_path, 9) < zipped_size(tmp_path, 1)


def released(*zips: tuple[str, str]) -> dict[str, list[str]]:
    """Published releases holding a build zip per (tag, triple), as `published_qemu_releases` returns them."""
    releases: dict[str, list[str]] = {}
    for tag, triple in zips:
        releases.setdefault(tag, []).extend([f"{tag}-{triple}.zip", f"{tag}-qapi.zip"])
    return releases


def test_a_missing_manifest_passes_while_no_qemu_release_is_published(tmp_path):
    assert assets.check_manifest(tmp_path / "qemu-manifest.toml", {}) == 0


def test_a_missing_manifest_fails_once_a_qemu_release_is_published(tmp_path, capsys):
    releases = released(("qemu-11.1.2-1", "x86_64-pc-windows-msvc"))
    assert assets.check_manifest(tmp_path / "qemu-manifest.toml", releases) == 1
    assert "qemu-11.1.2-1" in capsys.readouterr().out


@contextlib.contextmanager
def served_manifest(tmp_path: Path, releases: tuple[tuple[str, str], ...]):
    """Serve a zip per (tag, triple) and write a manifest naming each; yields the manifest."""
    served = tmp_path / "served"
    tables = []
    for tag, triple in releases:
        (served / tag).mkdir(parents=True)
        (served / tag / f"{tag}-{triple}.zip").write_bytes(tag.encode())
        tables.append((tag, triple, assets.sha256_of(served / tag / f"{tag}-{triple}.zip")))

    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=served)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_address[1]}"
        manifest = tmp_path / "qemu-manifest.toml"
        manifest.write_text(
            "".join(
                f'[targets.{triple}]\nqemu_version = "11.1.2"\nurl = "{base}/{tag}/{tag}-{triple}.zip"\n'
                f'sha256 = "{digest}"\n'
                for tag, triple, digest in tables
            )
        )
        try:
            yield manifest
        finally:
            server.shutdown()


WINDOWS_4 = ("qemu-11.1.2-4", "x86_64-pc-windows-msvc")
DARWIN_5 = ("qemu-11.1.2-5", "aarch64-apple-darwin")


def test_a_manifest_whose_targets_name_different_releases_passes(tmp_path, capsys):
    with served_manifest(tmp_path, (WINDOWS_4, DARWIN_5)) as manifest:
        assert assets.check_manifest(manifest, released(WINDOWS_4, DARWIN_5)) == 0, capsys.readouterr().out


def test_a_manifest_without_the_table_of_a_released_target_fails(tmp_path, capsys):
    with served_manifest(tmp_path, (DARWIN_5,)) as manifest:
        assert assets.check_manifest(manifest, released(WINDOWS_4, DARWIN_5)) == 1
        assert "FAIL: x86_64-pc-windows-msvc: no table" in capsys.readouterr().out


def test_a_target_no_published_release_has_a_zip_for_needs_no_table(tmp_path, capsys):
    with served_manifest(tmp_path, (WINDOWS_4,)) as manifest:
        assert assets.check_manifest(manifest, released(WINDOWS_4)) == 0, capsys.readouterr().out


# check-urls -----------------------------------------------------------------------------------------------------------

VERSION = third_party.QEMU_VERSION
TAG, REPO = f"qemu-{VERSION}-1", "o/r"
MIRROR = "mingw-w64-foo-1_2.0-1.src.tar.zst"


def release_zip(tmp_path: Path, extra_source_text: str = "") -> Path:
    """A zip holding the THIRD-PARTY.txt and SOURCE.txt that the build writes."""
    stage = tmp_path / "stage"
    stage.mkdir()
    licence = "spdx:LGPL-2.1-or-later"
    foo = msys2.package("mingw-w64-ucrt-x86_64-foo", "1:2.0-1", licence, "copyleft", "mingw-w64-foo", [])
    third_party.write_third_party(stage, [foo], TAG, REPO, [], msys2.TEXTS)
    third_party.write_source_offer(stage, [foo], TAG, REPO, msys2.TEXTS)
    with (stage / "SOURCE.txt").open("a", encoding="utf-8", newline="\n") as f:
        f.write(extra_source_text)
    out = tmp_path / f"{TAG}-x86_64-pc-windows-msvc.zip"
    with zipfile.ZipFile(out, "w") as archive:
        for name in ("THIRD-PARTY.txt", "SOURCE.txt"):
            archive.write(stage / name, name)
    return out


def release_assets(zip_path: Path) -> list[str]:
    return [
        zip_path.name,
        f"{zip_path.name}.sha256",
        f"qemu-{VERSION}.tar.xz",
        f"qemu-{VERSION}.tar.xz.sig",
        f"{TAG}-qapi.zip",
        f"{TAG}-build-scripts.tar.gz",
        "qemu-manifest.toml",
        MIRROR,
    ]


def check_urls(zip_path: Path, names: list[str]) -> int:
    return assets.cmd_check_urls(argparse.Namespace(zip=zip_path, tag=TAG, repo=REPO, assets=names))


def test_the_urls_a_build_writes_into_the_zip_are_all_accepted(tmp_path, capsys):
    zip_path = release_zip(tmp_path)
    assert check_urls(zip_path, release_assets(zip_path)) == 0, capsys.readouterr().out
    # SOURCE.txt names the release page itself, not an asset.
    assert f"https://github.com/{REPO}/releases/tag/{TAG}" in capsys.readouterr().out


def test_a_url_naming_an_asset_the_release_lacks_is_rejected(tmp_path, capsys):
    zip_path = release_zip(tmp_path)
    names = [name for name in release_assets(zip_path) if name != MIRROR]
    assert check_urls(zip_path, names) == 1
    assert MIRROR in capsys.readouterr().out


def test_a_release_page_of_another_tag_is_rejected(tmp_path, capsys):
    other = f"https://github.com/{REPO}/releases/tag/qemu-9.9.9-9"
    zip_path = release_zip(tmp_path, f"\nSee also {other}\n")
    assert check_urls(zip_path, release_assets(zip_path)) == 1
    assert other in capsys.readouterr().out


# notes ----------------------------------------------------------------------------------------------------------------


def release_notes(capsys) -> str:
    assets.cmd_notes(argparse.Namespace(tag=TAG, repo=REPO, min_macos="26"))
    return capsys.readouterr().out


def notes_bullet(notes: str, start: str) -> str:
    """The bullet of the release notes that begins with `start`, continuation lines included."""
    (bullet,) = [b for b in notes.split("\n- ") if b.startswith(start)]
    return bullet


def test_the_notes_call_the_tarball_unpatched_and_the_build_scripts_the_home_of_the_patches(capsys):
    notes = release_notes(capsys)
    assert "qemu/patches" in notes.splitlines()[0]
    assert "unpatched" in notes_bullet(notes, f"`qemu-{third_party.QEMU_VERSION}.tar.xz`")
    assert "qemu/patches/" in notes_bullet(notes, "`" + TAG + "-build-scripts.tar.gz`")
    assert "exact upstream source the build was made from" not in notes


def test_the_notes_state_the_lowest_macos_the_build_runs_on(capsys):
    assert "macOS 26 or newer" in release_notes(capsys)


# stanza ---------------------------------------------------------------------------------------------------------------


def built_zips(tmp_path: Path) -> list[Path]:
    zips = [tmp_path / f"{TAG}-{triple}.zip" for triple in assets.TRIPLES]
    for path in zips:
        path.write_bytes(path.name.encode())
    return zips


def committed(tmp_path: Path, tables: dict[str, str]) -> Path:
    """A committed manifest with a table per target, each naming its QEMU version."""
    path = tmp_path / "committed.toml"
    path.write_text(
        "".join(
            f'[targets.{triple}]\nqemu_version = "{version}"\nurl = "https://e.org/{triple}.zip"\nsha256 = "0"\n'
            for triple, version in tables.items()
        )
    )
    return path


def stanza(zips: list[Path], targets: str, manifest: Path) -> int:
    return assets.cmd_stanza(argparse.Namespace(zip=zips, tag=TAG, repo=REPO, targets=targets, manifest=manifest))


def test_the_stanza_holds_only_the_targets_the_release_moves(tmp_path, capsys):
    manifest = committed(tmp_path, {"x86_64-pc-windows-msvc": VERSION})
    assert stanza(built_zips(tmp_path), "aarch64-apple-darwin", manifest) == 0
    tables = tomllib.loads(capsys.readouterr().out)["targets"]
    assert list(tables) == ["aarch64-apple-darwin"]
    assert tables["aarch64-apple-darwin"]["url"].endswith(f"/{TAG}/{TAG}-aarch64-apple-darwin.zip")


def test_the_stanza_holds_every_target_the_release_moves(tmp_path, capsys):
    assert stanza(built_zips(tmp_path), "x86_64-pc-windows-msvc,aarch64-apple-darwin", tmp_path / "absent.toml") == 0
    assert sorted(tomllib.loads(capsys.readouterr().out)["targets"]) == sorted(assets.TRIPLES)


@pytest.mark.parametrize("targets", ["riscv64-unknown-none", "aarch64-apple-darwin,", ""])
def test_a_stanza_target_that_is_not_a_built_target_fails(tmp_path, targets):
    manifest = committed(tmp_path, {"x86_64-pc-windows-msvc": VERSION})
    with pytest.raises(SystemExit, match="FAIL"):
        stanza(built_zips(tmp_path), targets, manifest)


def test_a_stanza_target_without_a_zip_fails(tmp_path):
    windows = [z for z in built_zips(tmp_path) if "windows" in z.name]
    manifest = committed(tmp_path, {"x86_64-pc-windows-msvc": VERSION})
    with pytest.raises(SystemExit, match="aarch64-apple-darwin"):
        stanza(windows, "aarch64-apple-darwin", manifest)


def test_a_stanza_that_leaves_a_table_of_another_qemu_version_fails(tmp_path):
    manifest = committed(tmp_path, {"x86_64-pc-windows-msvc": "11.0.0"})
    with pytest.raises(SystemExit, match="x86_64-pc-windows-msvc.*11.0.0"):
        stanza(built_zips(tmp_path), "aarch64-apple-darwin", manifest)


def test_a_stanza_that_leaves_a_target_without_a_table_fails(tmp_path):
    with pytest.raises(SystemExit, match="x86_64-pc-windows-msvc"):
        stanza(built_zips(tmp_path), "aarch64-apple-darwin", tmp_path / "absent.toml")


# The darwin archive ---------------------------------------------------------------------------------------------------

HERE = Path(__file__).resolve().parent
DARWIN = "aarch64-apple-darwin"
FIRMWARE = ("edk2-x86_64-code.fd", "edk2-i386-vars.fd", "edk2-aarch64-code.fd", "edk2-arm-vars.fd")
TOOLS = ("qemu-img", "qemu-system-x86_64", "qemu-system-aarch64")


def run(*argv) -> str:
    done = subprocess.run([str(a) for a in argv], capture_output=True, text=True)
    assert done.returncode == 0, f"{argv} exited {done.returncode}: {done.stdout}{done.stderr}"
    return done.stdout


MIN_MACOS = third_party.PIN["DARWIN_MIN_MACOS"]


def darwin_stage(tmp_path: Path) -> Path:
    """A stage whose tools load a library from outside it, the way a Homebrew build's do, through another library. Built
    for the pinned lowest macOS, as build-macos.sh builds."""
    outside = tmp_path / "homebrew" / "lib"
    outside.mkdir(parents=True)
    (tmp_path / "base.c").write_text("int base(void) { return 40; }\n")
    (tmp_path / "top.c").write_text("int base(void);\nint top(void) { return base() + 2; }\n")
    (tmp_path / "tool.c").write_text("int top(void);\nint main(void) { return top(); }\n")
    clang = ("clang", f"-mmacosx-version-min={MIN_MACOS}")
    run(*clang, "-dynamiclib", "-o", outside / "libbase.dylib", "-install_name", outside / "libbase.dylib",
        tmp_path / "base.c")  # fmt: skip
    run(*clang, "-dynamiclib", "-o", outside / "libtop.dylib", "-install_name", outside / "libtop.dylib",
        tmp_path / "top.c", outside / "libbase.dylib")  # fmt: skip

    stage = tmp_path / "stage"
    (stage / "bin").mkdir(parents=True)
    for tool in TOOLS:
        run(*clang, "-o", stage / "bin" / tool, tmp_path / "tool.c", outside / "libtop.dylib")
    texts = ("licenses/qemu/COPYING", "BUILD-INFO.txt", "THIRD-PARTY.txt", "SOURCE.txt")
    for name in (*(f"share/{f}" for f in FIRMWARE), *texts):
        (stage / name).parent.mkdir(parents=True, exist_ok=True)
        (stage / name).write_text(name)
    return stage


@pytest.mark.macos
def test_darwin_archive_holds_the_tools_and_firmware(tmp_path):
    stage = darwin_stage(tmp_path)
    uv = ["uv", "run", "--script"]
    run(*uv, HERE / "macho_deps.py", "bundle", "--stage", stage, "--entitlements", HERE / "hypervisor.entitlements")
    archive = tmp_path / f"qemu-{VERSION}-1-{DARWIN}.zip"
    run(*uv, HERE / "assets.py", "zip", "--stage", stage, "--triple", DARWIN, "--out", archive)
    shutil.rmtree(tmp_path / "homebrew")

    root = tmp_path / "extracted"
    with zipfile.ZipFile(archive) as z:
        modes = {info.filename: info.external_attr >> 16 for info in z.infolist()}
        z.extractall(root)
    for name, mode in modes.items():
        (root / name).chmod(mode)
    for tool in TOOLS:
        assert modes[f"bin/{tool}"] == 0o755, modes
    assert all(f"share/{f}" in modes for f in FIRMWARE), modes
    assert sorted(n for n in modes if n.startswith("lib/")) == ["lib/libbase.dylib", "lib/libtop.dylib"]

    allowed = ("@rpath/", "@loader_path/", "/usr/lib/", "/System/")
    for name in modes:
        if name.startswith(("bin/", "lib/")):
            linked = run("otool", "-L", root / name).splitlines()[1:]
            assert all(line.strip().startswith(allowed) for line in linked), f"{name}: {linked}"
    assert subprocess.run([root / "bin" / "qemu-img"]).returncode == 42, "the tool did not load the bundled libraries"
    for system in ("qemu-system-x86_64", "qemu-system-aarch64"):
        shown = run("codesign", "-d", "--entitlements", "-", "--xml", root / "bin" / system)
        assert "com.apple.security.hypervisor" in shown
    run(*uv, HERE / "macho_deps.py", "check", root, "--min-macos", MIN_MACOS)
