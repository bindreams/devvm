"""Tests for assets.py.

Run: uv run --with pytest pytest qemu/test_assets.py
"""

import argparse
import hashlib
import io
import random
import shutil
import subprocess
import sys
import tomllib
import zipfile
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import accept_macos  # noqa: E402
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


VERSION = third_party.QEMU_VERSION
TAG, REPO = f"qemu-{VERSION}-1", "o/r"
WINDOWS, DARWIN = "x86_64-pc-windows-msvc", "aarch64-apple-darwin"
WINDOWS_4 = (f"qemu-{VERSION}-4", WINDOWS)
DARWIN_5 = (f"qemu-{VERSION}-5", DARWIN)


def zip_bytes(tag: str, triple: str) -> bytes:
    return f"{tag}-{triple}".encode()


def released(*zips: tuple[str, str]) -> dict[str, list[str]]:
    """Published releases holding a build zip per (tag, triple), as `published_releases` returns them."""
    releases: dict[str, list[str]] = {}
    for tag, triple in zips:
        releases.setdefault(tag, []).extend([f"{tag}-{triple}.zip", f"{tag}-qapi.zip"])
    return releases


def served(*zips: tuple[str, str]):
    """Opens the release url of REPO's build zip of each (tag, triple), as urllib.request.urlopen does."""
    bodies = {assets.release_url(REPO, tag, f"{tag}-{triple}.zip"): zip_bytes(tag, triple) for tag, triple in zips}
    return lambda url: io.BytesIO(bodies[url])


def write_manifest(
    path: Path,
    tables: dict[str, tuple[str, str]],
    versions: dict[str, str] | None = None,
    track: assets.Track = assets.TRACKS["qemu"],
    min_macos: dict[str, str] | None = None,
) -> Path:
    """A manifest of `track` with a `[targets.<key>]` table per key of `tables`, naming REPO's build zip of (tag, triple)
    with its sha256, and the tag's version unless `versions` names another for the key. `min_macos` holds that key's
    TOML value per table that has it: by default the darwin table of a qemu manifest."""
    if min_macos is None:
        min_macos = {DARWIN: "26"} if track is assets.TRACKS["qemu"] else {}
    path.write_text(
        "".join(
            f"[targets.{key}]\n"
            f'{track.version_key} = "{(versions or {}).get(key) or track.tag.match(tag).group(1)}"\n'
            f'url = "{assets.release_url(REPO, tag, f"{tag}-{triple}.zip")}"\n'
            f'sha256 = "{hashlib.sha256(zip_bytes(tag, triple)).hexdigest()}"\n'
            + (f"min_macos = {min_macos[key]}\n" if key in min_macos else "")
            for key, (tag, triple) in tables.items()
        )
    )
    return path


def check_manifest(
    manifest: Path, releases: dict[str, list[str]], *zips: tuple[str, str], track: str = "qemu"
) -> int:
    return assets.check_manifest(manifest, REPO, releases, served(*zips), track=assets.TRACKS[track])


def test_a_missing_manifest_passes_while_no_qemu_release_is_published(tmp_path):
    assert check_manifest(tmp_path / "qemu-manifest.toml", {}) == 0


def test_a_missing_manifest_fails_once_a_qemu_release_is_published(tmp_path, capsys):
    assert check_manifest(tmp_path / "qemu-manifest.toml", released(WINDOWS_4)) == 1
    assert WINDOWS_4[0] in capsys.readouterr().out


def test_a_manifest_whose_targets_name_different_releases_passes(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4, DARWIN: DARWIN_5})
    assert check_manifest(manifest, released(WINDOWS_4, DARWIN_5), WINDOWS_4, DARWIN_5) == 0, capsys.readouterr().out


def test_a_manifest_without_the_table_of_a_released_target_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: DARWIN_5})
    assert check_manifest(manifest, released(WINDOWS_4, DARWIN_5), WINDOWS_4, DARWIN_5) == 1
    assert f"FAIL: {WINDOWS}: no table" in capsys.readouterr().out


def test_a_target_no_published_release_has_a_zip_for_needs_no_table(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4})
    assert check_manifest(manifest, released(WINDOWS_4), WINDOWS_4) == 0, capsys.readouterr().out


def test_a_manifest_without_target_tables_fails(tmp_path, capsys):
    manifest = tmp_path / "m.toml"
    manifest.write_text(assets.TRACKS["qemu"].header + "\n")
    assert check_manifest(manifest, {}) == 1
    assert "no [targets.*] table" in capsys.readouterr().out


def test_a_table_of_a_target_that_is_not_built_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4, "riscv64-unknown-none": WINDOWS_4})
    assert check_manifest(manifest, released(WINDOWS_4), WINDOWS_4) == 1
    assert "FAIL: riscv64-unknown-none: not a target" in capsys.readouterr().out


@pytest.mark.parametrize(
    ("darwin", "releases"),
    [
        pytest.param(WINDOWS_4, released(WINDOWS_4, DARWIN_5), id="the-windows-zip"),
        pytest.param((f"qemu-{VERSION}-6", DARWIN), released(WINDOWS_4, DARWIN_5), id="an-unpublished-release"),
        pytest.param((WINDOWS_4[0], DARWIN), released(WINDOWS_4, DARWIN_5), id="a-release-without-the-zip"),
    ],
)
def test_a_table_whose_url_is_not_a_published_zip_of_its_target_fails(tmp_path, capsys, darwin, releases):
    """The url serves the bytes the table's sha256 names; only where it points is wrong."""
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4, DARWIN: darwin})
    assert check_manifest(manifest, releases, WINDOWS_4, DARWIN_5, darwin) == 1
    out = capsys.readouterr().out
    assert f"FAIL: {DARWIN}: url" in out, out
    assert f"ok: {WINDOWS}" in out, out


def test_a_table_whose_qemu_version_is_not_its_releases_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4}, versions={WINDOWS: "11.0.0"})
    assert check_manifest(manifest, released(WINDOWS_4), WINDOWS_4) == 1
    assert f"FAIL: {WINDOWS}: qemu_version 11.0.0" in capsys.readouterr().out



def test_a_table_whose_url_serves_other_bytes_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4})
    other = lambda url: io.BytesIO(b"other")  # noqa: E731
    assert assets.check_manifest(manifest, REPO, released(WINDOWS_4), other, track=assets.TRACKS["qemu"]) == 1
    out = capsys.readouterr().out
    assert f"FAIL: {WINDOWS}: " in out and f"has sha256 {hashlib.sha256(b'other').hexdigest()}" in out, out


def test_a_table_whose_url_cannot_be_downloaded_fails(tmp_path, capsys):
    def unreachable(url):
        raise OSError("connection refused")

    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4})
    assert assets.check_manifest(manifest, REPO, released(WINDOWS_4), unreachable, track=assets.TRACKS["qemu"]) == 1
    assert f"FAIL: {WINDOWS}: cannot download" in capsys.readouterr().out


def test_a_table_without_sha256_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4})
    manifest.write_text("".join(line for line in manifest.read_text().splitlines(keepends=True) if "sha256" not in line))
    assert check_manifest(manifest, released(WINDOWS_4), WINDOWS_4) == 1
    assert f"FAIL: {WINDOWS}: missing sha256" in capsys.readouterr().out


@pytest.mark.parametrize(
    ("min_macos", "failure"),
    [
        pytest.param({}, f"{DARWIN}: missing min_macos", id="darwin-without-it"),
        pytest.param({DARWIN: '"26"'}, f"{DARWIN}: min_macos '26' is not an integer", id="a-string"),
        pytest.param({DARWIN: "26.1"}, f"{DARWIN}: min_macos 26.1 is not an integer", id="a-float"),
        pytest.param({DARWIN: "true"}, f"{DARWIN}: min_macos True is not an integer", id="a-boolean"),
        pytest.param({DARWIN: "26", WINDOWS: "26"}, f"{WINDOWS}: min_macos in a table", id="windows-with-it"),
    ],
)
def test_the_lowest_macos_is_an_integer_in_the_darwin_table_and_in_no_other(tmp_path, capsys, min_macos, failure):
    manifest = write_manifest(tmp_path / "m.toml", {WINDOWS: WINDOWS_4, DARWIN: DARWIN_5}, min_macos=min_macos)
    assert check_manifest(manifest, released(WINDOWS_4, DARWIN_5), WINDOWS_4, DARWIN_5) == 1
    assert f"FAIL: {failure}" in capsys.readouterr().out


# check-manifest, vz-helper track --------------------------------------------------------------------------------------

VZ = assets.TRACKS["vz-helper"]
VZ_1 = ("vz-helper-0.1.0", DARWIN)
VZ_2 = ("vz-helper-0.2.0", DARWIN)


def test_a_vz_helper_manifest_naming_its_published_zip_passes(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: VZ_2}, track=VZ)
    assert check_manifest(manifest, released(VZ_1, VZ_2), VZ_1, VZ_2, track="vz-helper") == 0, capsys.readouterr().out


def test_a_missing_vz_helper_manifest_fails_once_a_vz_helper_release_is_published(tmp_path, capsys):
    assert check_manifest(tmp_path / "vz-helper-manifest.toml", released(VZ_1), track="vz-helper") == 1
    assert VZ_1[0] in capsys.readouterr().out


def test_a_vz_helper_table_of_a_target_the_helper_is_not_built_for_fails(tmp_path, capsys):
    vz_windows = (VZ_1[0], WINDOWS)
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: VZ_1, WINDOWS: vz_windows}, track=VZ)
    assert check_manifest(manifest, released(VZ_1, vz_windows), VZ_1, vz_windows, track="vz-helper") == 1
    assert f"FAIL: {WINDOWS}: not a target" in capsys.readouterr().out


def test_a_vz_helper_table_whose_version_is_not_its_releases_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: VZ_1}, {DARWIN: "0.2.0"}, track=VZ)
    assert check_manifest(manifest, released(VZ_1), VZ_1, track="vz-helper") == 1
    assert f"FAIL: {DARWIN}: version 0.2.0" in capsys.readouterr().out


def test_a_vz_helper_table_that_states_the_lowest_macos_fails(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: VZ_1}, track=VZ, min_macos={DARWIN: "27"})
    assert check_manifest(manifest, released(VZ_1), VZ_1, track="vz-helper") == 1
    assert f"FAIL: {DARWIN}: min_macos in a table" in capsys.readouterr().out


def test_a_vz_helper_table_naming_a_qemu_zip_fails(tmp_path, capsys):
    """The qemu zip is published and its bytes match; it is not a release of the helper."""
    manifest = write_manifest(tmp_path / "m.toml", {DARWIN: DARWIN_5}, {DARWIN: "0.1.0"}, track=VZ)
    assert check_manifest(manifest, released(VZ_1, DARWIN_5), VZ_1, DARWIN_5, track="vz-helper") == 1
    assert f"FAIL: {DARWIN}: url" in capsys.readouterr().out


# check-urls -----------------------------------------------------------------------------------------------------------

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
    zips = [tmp_path / f"{TAG}-{triple}.zip" for triple in assets.QEMU.triples]
    for path in zips:
        path.write_bytes(path.name.encode())
    return zips


def stanza(
    zips: list[Path],
    targets: str,
    manifest: Path,
    track: str = "qemu",
    tag: str = TAG,
    min_macos: int | None = 26,
) -> int:
    args = argparse.Namespace(
        zip=zips, tag=tag, repo=REPO, targets=targets, manifest=manifest, track=track, min_macos=min_macos
    )
    return assets.cmd_stanza(args)


def test_the_stanza_holds_only_the_targets_the_release_moves(tmp_path, capsys):
    manifest = write_manifest(tmp_path / "committed.toml", {WINDOWS: WINDOWS_4})
    assert stanza(built_zips(tmp_path), "aarch64-apple-darwin", manifest) == 0
    tables = tomllib.loads(capsys.readouterr().out)["targets"]
    assert list(tables) == ["aarch64-apple-darwin"]
    assert tables["aarch64-apple-darwin"]["url"].endswith(f"/{TAG}/{TAG}-aarch64-apple-darwin.zip")


def test_the_stanza_holds_every_target_the_release_moves(tmp_path, capsys):
    assert stanza(built_zips(tmp_path), "x86_64-pc-windows-msvc,aarch64-apple-darwin", tmp_path / "absent.toml") == 0
    assert sorted(tomllib.loads(capsys.readouterr().out)["targets"]) == sorted(assets.QEMU.triples)


def test_only_the_darwin_table_states_the_lowest_macos(tmp_path, capsys):
    assert stanza(built_zips(tmp_path), f"{WINDOWS},{DARWIN}", tmp_path / "absent.toml") == 0
    tables = tomllib.loads(capsys.readouterr().out)["targets"]
    assert tables[DARWIN]["min_macos"] == 26
    assert "min_macos" not in tables[WINDOWS]


def test_a_qemu_stanza_that_moves_darwin_without_the_lowest_macos_fails(tmp_path):
    manifest = write_manifest(tmp_path / "committed.toml", {WINDOWS: WINDOWS_4})
    with pytest.raises(SystemExit, match="--min-macos"):
        stanza(built_zips(tmp_path), DARWIN, manifest, min_macos=None)


@pytest.mark.parametrize("targets", ["riscv64-unknown-none", "aarch64-apple-darwin,", ""])
def test_a_stanza_target_that_is_not_a_built_target_fails(tmp_path, targets):
    manifest = write_manifest(tmp_path / "committed.toml", {WINDOWS: WINDOWS_4})
    with pytest.raises(SystemExit, match="FAIL"):
        stanza(built_zips(tmp_path), targets, manifest)


def test_a_stanza_target_without_a_zip_fails(tmp_path):
    windows = [z for z in built_zips(tmp_path) if "windows" in z.name]
    manifest = write_manifest(tmp_path / "committed.toml", {WINDOWS: WINDOWS_4})
    with pytest.raises(SystemExit, match="aarch64-apple-darwin"):
        stanza(windows, "aarch64-apple-darwin", manifest)


def test_a_stanza_that_leaves_a_table_of_another_qemu_version_fails(tmp_path):
    manifest = write_manifest(tmp_path / "committed.toml", {WINDOWS: ("qemu-11.0.0-1", WINDOWS)})
    with pytest.raises(SystemExit, match="x86_64-pc-windows-msvc.*11.0.0"):
        stanza(built_zips(tmp_path), "aarch64-apple-darwin", manifest)


def test_a_stanza_that_leaves_a_target_without_a_table_fails(tmp_path):
    with pytest.raises(SystemExit, match="x86_64-pc-windows-msvc"):
        stanza(built_zips(tmp_path), "aarch64-apple-darwin", tmp_path / "absent.toml")


def test_a_vz_helper_stanza_names_its_zip_with_the_helpers_version(tmp_path, capsys):
    zip_path = tmp_path / f"{VZ_1[0]}-{DARWIN}.zip"
    zip_path.write_bytes(b"helper")
    assert stanza([zip_path], DARWIN, tmp_path / "absent.toml", track="vz-helper", tag=VZ_1[0], min_macos=None) == 0
    assert tomllib.loads(capsys.readouterr().out) == {
        "targets": {
            DARWIN: {
                "version": "0.1.0",
                "url": assets.release_url(REPO, VZ_1[0], zip_path.name),
                "sha256": hashlib.sha256(b"helper").hexdigest(),
            }
        }
    }


# check-release-manifest -----------------------------------------------------------------------------------------------


def vz_release(tmp_path: Path, zip_body: bytes, tables: dict[str, tuple[str, str]] | None) -> Path:
    """The downloaded assets of the release VZ_1: its zip holding `zip_body`, and its manifest with `tables`."""
    folder = tmp_path / "assets"
    folder.mkdir()
    (folder / f"{VZ_1[0]}-{DARWIN}.zip").write_bytes(zip_body)
    if tables is not None:
        write_manifest(folder / "vz-helper-manifest.toml", tables, track=VZ)
    return folder


def check_release_manifest(folder: Path) -> int:
    args = argparse.Namespace(dir=folder, tag=VZ_1[0], repo=REPO, track="vz-helper")
    return assets.cmd_check_release_manifest(args)


def test_a_release_whose_manifest_names_its_zip_passes(tmp_path, capsys):
    folder = vz_release(tmp_path, zip_bytes(*VZ_1), {DARWIN: VZ_1})
    assert check_release_manifest(folder) == 0, capsys.readouterr().out


def test_a_release_without_its_manifest_fails(tmp_path):
    assert check_release_manifest(vz_release(tmp_path, zip_bytes(*VZ_1), None)) == 1


def test_a_release_whose_manifest_has_another_hash_fails(tmp_path, capsys):
    assert check_release_manifest(vz_release(tmp_path, b"other bytes", {DARWIN: VZ_1})) == 1
    assert f"FAIL: {DARWIN}:" in capsys.readouterr().out


def test_a_release_whose_manifest_names_another_release_fails(tmp_path, capsys):
    assert check_release_manifest(vz_release(tmp_path, zip_bytes(*VZ_1), {DARWIN: VZ_2})) == 1
    assert f"FAIL: {DARWIN}: url" in capsys.readouterr().out


# The darwin archive ---------------------------------------------------------------------------------------------------

HERE = Path(__file__).resolve().parent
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
    run(*uv, HERE / "assets.py", "zip", "--track", "qemu", "--stage", stage, "--triple", DARWIN, "--out", archive)
    shutil.rmtree(tmp_path / "homebrew")

    root = tmp_path / "extracted"
    with zipfile.ZipFile(archive) as z:
        names = z.namelist()
        z.extractall(root)
        accept_macos.apply_modes(z, root)
    for tool in TOOLS:
        assert (root / "bin" / tool).stat().st_mode & 0o777 == 0o755
    assert all(f"share/{f}" in names for f in FIRMWARE), names
    assert sorted(n for n in names if n.startswith("lib/")) == ["lib/libbase.dylib", "lib/libtop.dylib"]

    allowed = ("@rpath/", "@loader_path/", "/usr/lib/", "/System/")
    for name in names:
        if name.startswith(("bin/", "lib/")):
            linked = run("otool", "-L", root / name).splitlines()[1:]
            assert all(line.strip().startswith(allowed) for line in linked), f"{name}: {linked}"
    assert subprocess.run([root / "bin" / "qemu-img"]).returncode == 42, "the tool did not load the bundled libraries"
    for system in ("qemu-system-x86_64", "qemu-system-aarch64"):
        shown = run("codesign", "-d", "--entitlements", "-", "--xml", root / "bin" / system)
        assert "com.apple.security.hypervisor" in shown
    run(*uv, HERE / "macho_deps.py", "check", root, "--min-macos", MIN_MACOS)
