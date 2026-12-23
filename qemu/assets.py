#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Release assets for the QEMU build: the zip, its checksum, and the files that go with it.

    assets.py zip    --track qemu|vz-helper --stage <dir> --triple <target triple> --out <zip>
    assets.py sha256 <file>
    assets.py qapi   --source <extracted qemu source> --out <zip>
    assets.py stanza --zip <zip>... --tag <tag> --repo <owner/repo> --targets <triple>[,<triple>...]
                     --manifest <committed manifest> --track qemu|vz-helper [--min-macos <major version>]
    assets.py notes  --tag <tag> --repo <owner/repo> --min-macos <version>
    assets.py check-urls --zip <zip> --tag <tag> --repo <owner/repo> --assets <name>...
    assets.py check-release <assets dir> --tag <tag> --repo <owner/repo>
    assets.py check-manifest <manifest> --repo <owner/repo> --track qemu|vz-helper
    assets.py check-release-manifest <assets dir> --tag <tag> --repo <owner/repo> --track vz-helper
"""

import argparse
import hashlib
import http.client
import json
import re
import stat
import subprocess
import sys
import tomllib
import urllib.request
import zipfile
from collections.abc import Callable
from dataclasses import dataclass
from contextlib import AbstractContextManager as ContextManager
from pathlib import Path
from typing import BinaryIO

@dataclass(frozen=True)
class Track:
    """A release track devvm downloads from by a manifest: a published release `<name>-...` holds a zip
    `<tag>-<triple>.zip` per target of `suffixes` (each with the suffix of its executables) holding `files` (`{exe}` is
    that suffix), and a manifest table names one with the version `tag` matches (its group 1) under `version_key`.
    `manifest` is the manifest's file name, in crates/devvm and as a release asset; `header` is the comment its tables
    follow."""

    name: str
    tag: re.Pattern[str]
    suffixes: dict[str, str]
    files: tuple[str, ...]
    version_key: str
    manifest: str
    header: str

    @property
    def triples(self) -> tuple[str, ...]:
        return tuple(self.suffixes)

    def required(self, triple: str) -> tuple[str, ...]:
        """What devvm reads out of the zip for `triple`, plus the files that make it redistributable."""
        return tuple(name.format(exe=self.suffixes[triple]) for name in self.files)

    def version(self, tag: str) -> str:
        match = self.tag.match(tag)
        if match is None:
            raise SystemExit(f"FAIL: {tag} is not a tag of the {self.name} track")
        return match.group(1)


QEMU = Track(
    "qemu",
    re.compile(r"^qemu-(\d+\.\d+\.\d+)-(\d+)$"),
    {"x86_64-pc-windows-msvc": ".exe", "aarch64-apple-darwin": ""},
    (
        "bin/qemu-system-x86_64{exe}",
        "bin/qemu-system-aarch64{exe}",
        "bin/qemu-img{exe}",
        "share/edk2-x86_64-code.fd",
        "share/edk2-i386-vars.fd",
        "share/edk2-aarch64-code.fd",
        "share/edk2-arm-vars.fd",
        "licenses/qemu/COPYING",
        "BUILD-INFO.txt",
        "THIRD-PARTY.txt",
        "SOURCE.txt",
    ),
    "qemu_version",
    "qemu-manifest.toml",
    "# One table per target, each copied from the qemu-manifest.toml asset of the release it names. A release moves\n"
    "# only the targets in its qemu/pin.env QEMU_MANIFEST_TARGETS; the other tables keep the release they name.",
)
VZ_HELPER = Track(
    "vz-helper",
    re.compile(r"^vz-helper-(\d+\.\d+\.\d+)$"),
    {"aarch64-apple-darwin": ""},
    ("bin/devvm-vz-helper{exe}", "LICENSE.md", "THIRD-PARTY.txt"),
    "version",
    "vz-helper-manifest.toml",
    "# Copied from the vz-helper-manifest.toml asset of the release it names.",
)
TRACKS = {track.name: track for track in (QEMU, VZ_HELPER)}

VERIFY = (
    "gh attestation verify <file> -R {repo}"
    " --signer-workflow {repo}/.github/workflows/reusable-draft-release.yaml"
)


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def release_url(repo: str, tag: str, asset: str) -> str:
    return f"https://github.com/{repo}/releases/download/{tag}/{asset}"


def zip_triple(zip_path: Path, tag: str) -> str:
    name = zip_path.name
    if not (name.startswith(f"{tag}-") and name.endswith(".zip")):
        raise SystemExit(f"FAIL: {name} is not named {tag}-<triple>.zip")
    return name.removeprefix(f"{tag}-").removesuffix(".zip")


def add_file(archive: zipfile.ZipFile, name: str, path: Path) -> None:
    # Fixed timestamp: the same input yields the same zip bytes. Unix permission bits, which devvm applies on extraction:
    # executable where the stage file is, else read-write.
    info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
    info.compress_type = zipfile.ZIP_DEFLATED
    info.create_system = 3
    executable = path.stat().st_mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    info.external_attr = (0o755 if executable else 0o644) << 16
    # writestr, not archive.open(info, "w"): open() ignores the archive's level for a ZipInfo.
    archive.writestr(info, path.read_bytes(), compresslevel=archive.compresslevel)


def cmd_zip(args: argparse.Namespace) -> int:
    track = TRACKS[args.track]
    if args.triple not in track.triples:
        print(f"FAIL: {args.triple} is not a target of {', '.join(track.triples)}")
        return 1
    missing = [name for name in track.required(args.triple) if not (args.stage / name).is_file()]
    if missing:
        print(f"FAIL: the stage lacks {', '.join(missing)}")
        return 1

    files = sorted(p for p in args.stage.rglob("*") if p.is_file())
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(args.out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for path in files:
            add_file(archive, path.relative_to(args.stage).as_posix(), path)
    print(f"{args.out} {args.out.stat().st_size} bytes, {len(files)} files, sha256 {sha256_of(args.out)}")
    return 0


def cmd_sha256(args: argparse.Namespace) -> int:
    digest = sha256_of(args.file)
    target = args.file.with_name(args.file.name + ".sha256")
    target.write_text(f"{digest} *{args.file.name}\n", newline="\n")
    print(digest)
    return 0


def cmd_qapi(args: argparse.Namespace) -> int:
    schemas = sorted((args.source / "qapi").glob("*.json"))
    if not any(p.name == "qapi-schema.json" for p in schemas):
        print(f"FAIL: no qapi/qapi-schema.json under {args.source}")
        return 1
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(args.out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for path in schemas:
            add_file(archive, f"qapi/{path.name}", path)
        add_file(archive, "COPYING", args.source / "COPYING")
    print(f"{args.out}: {len(schemas)} schema files")
    return 0


def manifest_targets(manifest: Path) -> dict[str, dict]:
    """The `[targets.*]` tables of `manifest`; none when it does not exist."""
    if not manifest.exists():
        return {}
    return tomllib.loads(manifest.read_text(encoding="utf-8")).get("targets", {})


def states_min_macos(track: Track, triple: str) -> bool:
    """Whether the manifest table of `triple` has `min_macos`, the major version of the lowest macOS its build runs on,
    which devvm compares the host with. Every other table must not have it."""
    return track is QEMU and triple.endswith("-apple-darwin")


def cmd_stanza(args: argparse.Namespace) -> int:
    """Print the manifest tables of `args.targets` (comma-separated), the targets this release of `args.track` moves
    devvm to. Every other target must keep a table of this release's version in the committed `args.manifest`. A table
    that `states_min_macos` takes it from `args.min_macos`, which a release that moves one must give."""
    track = TRACKS[args.track]
    targets = args.targets.split(",")
    unknown = [t for t in targets if t not in track.triples]
    if unknown:
        raise SystemExit(f"FAIL: {args.targets!r} names {unknown}, not targets of {', '.join(track.triples)}")
    zips = {zip_triple(z, args.tag): z for z in args.zip}
    missing = [t for t in targets if t not in zips]
    if missing:
        raise SystemExit(f"FAIL: no zip for {', '.join(missing)}")
    if args.min_macos is None and any(states_min_macos(track, t) for t in targets):
        raise SystemExit("FAIL: a macOS table needs --min-macos")
    version = track.version(args.tag)
    kept = manifest_targets(args.manifest)
    for triple in track.triples:
        if triple in targets:
            continue
        if triple not in kept:
            raise SystemExit(f"FAIL: {triple} is not moved by this release and has no table in {args.manifest}")
        if kept[triple].get(track.version_key) != version:
            raise SystemExit(
                f"FAIL: {triple} is not moved by this release and its table names {track.version_key} "
                f"{kept[triple].get(track.version_key)}, not {version}; add it to the targets the release moves"
            )
    print(track.header)
    for zip_path in sorted({zips[t] for t in targets}, key=lambda z: z.name):
        triple = zip_triple(zip_path, args.tag)
        print(f"[targets.{triple}]")
        print(f'{track.version_key} = "{version}"')
        print(f'url = "{release_url(args.repo, args.tag, zip_path.name)}"')
        print(f'sha256 = "{sha256_of(zip_path)}"')
        if states_min_macos(track, triple):
            print(f"min_macos = {args.min_macos}")
    return 0


def cmd_notes(args: argparse.Namespace) -> int:
    version = QEMU.version(args.tag)
    verify = VERIFY.format(repo=args.repo)
    triples = ", ".join(f"`{triple}`" for triple in QEMU.triples)
    print(f"""QEMU {version} for devvm, built in CI from the upstream release tarball plus `qemu/patches/`.

**Assets**

- `{args.tag}-<target triple>.zip` and `.sha256`: the builds ({triples}). Self-contained: QEMU, every
  non-system library, the edk2 UEFI firmware, licences, `BUILD-INFO.txt`, `THIRD-PARTY.txt`, `SOURCE.txt`. The macOS
  build runs on macOS {args.min_macos} or newer; its executables are signed ad hoc, `qemu-system-*` with the hypervisor
  entitlement.
- `qemu-{version}.tar.xz` and `.sig`: the upstream source the build started from, unpatched. QEMU is GPL-2.0 as a
  whole; individual files carry their own terms (`licenses/qemu/LICENSE` in the zip).
- `{args.tag}-build-scripts.tar.gz`: the build scripts, the patches (`qemu/patches/`) applied to the
  tarball, and the workflow at the build commit.
- `{args.tag}-qapi.zip`: QEMU's QAPI schema (`qapi/*.json`).
- `*.src.tar.zst` and `homebrew-*.src.tar.gz`: the source archives of the bundled LGPL/GPL libraries (MSYS2 for
  Windows, Homebrew for macOS), exactly the versions in the zips.
- `qemu-manifest.toml`: the devvm manifest tables of the targets this release moves devvm to.

**Verify**

```
{verify}
```

**Firmware.** `share/` holds the prebuilt firmware, ROMs and keymaps that ship inside the QEMU tarball, not rebuilt
here, and only those the two emulators can load. `THIRD-PARTY.txt` lists each with its place and source in the
attached tarball.

**Source offer.** The complete corresponding source of everything in the zip is attached to this release (see
`SOURCE.txt` in the zip). The bundled libraries are separate DLLs or dylibs that can be replaced by a modified build of
the attached source (LGPL section 6). Should an asset become unavailable, request the source in the issue tracker of
{args.repo}; it will be provided for three years from the release date.""")
    return 0


def zip_urls(zip_path: Path, tag: str, repo: str) -> list[str]:
    """Every release URL a published release must serve: those named in the zip's THIRD-PARTY.txt and SOURCE.txt (URLs,
    and the bare names of the mirrored source archives) plus the fixed assets of the release."""
    version = QEMU.version(tag)
    urls = {
        release_url(repo, tag, name)
        for name in (
            zip_path.name,
            f"{zip_path.name}.sha256",
            f"qemu-{version}.tar.xz",
            f"qemu-{version}.tar.xz.sig",
            f"{tag}-qapi.zip",
            f"{tag}-build-scripts.tar.gz",
            "qemu-manifest.toml",
        )
    }
    with zipfile.ZipFile(zip_path) as archive:
        texts = [archive.read(name).decode("utf-8") for name in ("THIRD-PARTY.txt", "SOURCE.txt")]
    for text in texts:
        urls.update(u.rstrip(".") for u in re.findall(rf"https://github\.com/{re.escape(repo)}/releases/[^\s,]+", text))
        mirrored = re.findall(r"^\s+(\S+\.src\.tar\.(?:zst|gz))$", text, re.MULTILINE)
        urls.update(release_url(repo, tag, name) for name in mirrored)
    return sorted(urls)


def cmd_check_urls(args: argparse.Namespace) -> int:
    """Fail unless every URL from `zip_urls` is a download URL of an asset in `args.assets` or the release page itself (SOURCE.txt names it)."""
    prefix = release_url(args.repo, args.tag, "")
    page = f"https://github.com/{args.repo}/releases/tag/{args.tag}"
    assets = set(args.assets)
    failed = False
    for url in zip_urls(args.zip, args.tag, args.repo):
        if url == page or (url.startswith(prefix) and url.removeprefix(prefix) in assets):
            print(f"ok: {url}")
        else:
            print(f"FAIL: {url} is not an asset of the release {args.tag}")
            failed = True
    return 1 if failed else 0


def cmd_check_release(args: argparse.Namespace) -> int:
    """Fail unless the release in `args.dir` has one QEMU build zip per target, each passing check-urls."""
    names = sorted(p.name for p in args.dir.iterdir() if p.is_file())
    zips = [n for n in names if n.startswith(f"{args.tag}-") and n.endswith(".zip") and n != f"{args.tag}-qapi.zip"]
    triples = sorted(zip_triple(Path(n), args.tag) for n in zips)
    if triples != sorted(QEMU.triples):
        expected = ", ".join(sorted(QEMU.triples))
        print(f"FAIL: the build zips are for {', '.join(triples) or 'nothing'}, expected {expected}")
        return 1
    failed = 0
    for name in zips:
        failed |= cmd_check_urls(argparse.Namespace(zip=args.dir / name, tag=args.tag, repo=args.repo, assets=names))
    return failed


def published_releases(repo: str, track: Track) -> dict[str, list[str]]:
    """The published (not draft) releases of `track` in `repo`: each tag with its asset names."""
    prefix = json.dumps(f"{track.name}-")
    jq = f".[] | select((.draft | not) and (.tag_name | startswith({prefix}))) | [.tag_name, [.assets[].name]] | tojson"
    argv = ["gh", "api", "-X", "GET", "--paginate", f"repos/{repo}/releases", "--jq", jq]
    done = subprocess.run(argv, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        raise SystemExit(f"FAIL: cannot list the releases of {repo}: {done.stderr.strip()}")
    return dict(json.loads(line) for line in done.stdout.splitlines() if line)


def cmd_check_manifest(args: argparse.Namespace) -> int:
    track = TRACKS[args.track]
    releases = published_releases(args.repo, track)
    return check_manifest(args.manifest, args.repo, releases, urllib.request.urlopen, track=track)


def cmd_check_release_manifest(args: argparse.Namespace) -> int:
    """Fail unless the downloaded assets of the release `args.tag` in `args.dir` hold its track's manifest, and it
    passes `check_manifest` with this release as the only one published and its assets as what the urls serve."""
    track = TRACKS[args.track]
    names = sorted(p.name for p in args.dir.iterdir() if p.is_file())
    prefix = release_url(args.repo, args.tag, "")

    def open_asset(url: str) -> BinaryIO:
        assert url.startswith(prefix), url
        return (args.dir / url.removeprefix(prefix)).open("rb")

    return check_manifest(args.dir / track.manifest, args.repo, {args.tag: names}, open_asset, track=track)


def check_manifest(
    manifest: Path,
    repo: str,
    releases: dict[str, list[str]],
    open_url: Callable[[str], ContextManager[BinaryIO]],
    *,
    track: Track,
) -> int:
    """Fail unless `manifest` has a table for every target of `track` with a build zip in one of the published
    `releases` of `repo`, and for no other target, and each table names its target's zip in one of those releases of
    `track`: its release url, the release's version, and the sha256 `open_url` downloads. `min_macos` must be an integer
    in the tables that state it (`states_min_macos`), and in no other."""
    if not manifest.exists():
        if releases:
            print(f"FAIL: {manifest} does not exist, but {', '.join(releases)} is published; commit the manifest")
            return 1
        print(f"notice: {manifest} does not exist yet and no {track.name} release is published; nothing to check")
        return 0
    targets = manifest_targets(manifest)
    if not targets:
        print(f"FAIL: {manifest} has no [targets.*] table")
        return 1
    failed = False
    for triple in track.triples:
        if triple not in targets and any(f"{tag}-{triple}.zip" in names for tag, names in releases.items()):
            print(f"FAIL: {triple}: no table in {manifest}, though a published release has its zip")
            failed = True
    for triple, entry in targets.items():
        if triple not in track.triples:
            print(f"FAIL: {triple}: not a target of {', '.join(track.triples)}")
            failed = True
            continue
        min_macos = ("min_macos",) if states_min_macos(track, triple) else ()
        missing = [key for key in ("url", track.version_key, "sha256", *min_macos) if key not in entry]
        if missing:
            print(f"FAIL: {triple}: missing {', '.join(missing)}")
            failed = True
            continue
        if min_macos and type(entry["min_macos"]) is not int:  # a TOML boolean is an int to isinstance
            print(f"FAIL: {triple}: min_macos {entry['min_macos']!r} is not an integer")
            failed = True
            continue
        if not min_macos and "min_macos" in entry:
            print(f"FAIL: {triple}: min_macos in a table that must not have it")
            failed = True
            continue
        url = entry["url"]
        tags = [
            tag
            for tag, names in releases.items()
            if track.tag.match(tag)
            and f"{tag}-{triple}.zip" in names
            and url == release_url(repo, tag, f"{tag}-{triple}.zip")
        ]
        if not tags:
            print(f"FAIL: {triple}: url {url} is not the {triple} zip of a published {track.name} release of {repo}")
            failed = True
            continue
        (tag,) = tags
        version = entry[track.version_key]
        if track.tag.match(tag).group(1) != version:
            print(f"FAIL: {triple}: {track.version_key} {version}, but the url is a zip of the release {tag}")
            failed = True
            continue
        digest = hashlib.sha256()
        try:
            with open_url(url) as response:
                for block in iter(lambda: response.read(1 << 20), b""):
                    digest.update(block)
        except (OSError, http.client.HTTPException) as error:  # URLError is an OSError
            print(f"FAIL: {triple}: cannot download {url}: {error}")
            failed = True
            continue
        if digest.hexdigest() != entry["sha256"]:
            print(f"FAIL: {triple}: {url} has sha256 {digest.hexdigest()}, the manifest says {entry['sha256']}")
            failed = True
        else:
            print(f"ok: {triple}: {url}")
    return 1 if failed else 0


def main() -> int:
    # The build job runs on Windows, where print() would write CRLF into the notes and the manifest stanza.
    sys.stdout.reconfigure(newline="\n")
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    zip_ = sub.add_parser("zip", help="zip a stage directory")
    zip_.add_argument("--track", choices=TRACKS, required=True, help="the track whose files the zip must hold")
    zip_.add_argument("--stage", type=Path, required=True)
    zip_.add_argument("--triple", choices=sorted({t for track in TRACKS.values() for t in track.triples}), required=True)
    zip_.add_argument("--out", type=Path, required=True)
    zip_.set_defaults(func=cmd_zip)

    digest = sub.add_parser("sha256", help="write <file>.sha256 in sha256sum format and print the hash")
    digest.add_argument("file", type=Path)
    digest.set_defaults(func=cmd_sha256)

    qapi = sub.add_parser("qapi", help="zip QEMU's qapi/*.json")
    qapi.add_argument("--source", type=Path, required=True)
    qapi.add_argument("--out", type=Path, required=True)
    qapi.set_defaults(func=cmd_qapi)

    stanza = sub.add_parser("stanza", help="print the manifest tables of the targets a release moves")
    stanza.add_argument("--zip", type=Path, nargs="+", required=True)
    stanza.add_argument("--tag", required=True)
    stanza.add_argument("--repo", required=True)
    stanza.add_argument("--targets", required=True, help="comma-separated triples (qemu: pin.env QEMU_MANIFEST_TARGETS)")
    stanza.add_argument("--manifest", type=Path, required=True, help="the committed manifest")
    stanza.add_argument("--track", choices=TRACKS, required=True, help="the release's track: its tag shape, targets and version key")
    stanza.add_argument("--min-macos", type=int, help="the major version of the lowest macOS the macOS build runs on (pin.env)")
    stanza.set_defaults(func=cmd_stanza)

    notes = sub.add_parser("notes", help="print the release notes")
    notes.add_argument("--tag", required=True)
    notes.add_argument("--repo", required=True)
    notes.add_argument("--min-macos", required=True, help="the lowest macOS the macOS build runs on (pin.env)")
    notes.set_defaults(func=cmd_notes)

    check_urls = sub.add_parser("check-urls", help="check that every release URL the zip names is served by the release")
    check_urls.add_argument("--zip", type=Path, required=True)
    check_urls.add_argument("--tag", required=True)
    check_urls.add_argument("--repo", required=True)
    check_urls.add_argument("--assets", nargs="+", required=True, help="the asset names of the release")
    check_urls.set_defaults(func=cmd_check_urls)

    release = sub.add_parser("check-release", help="check-urls for every target's zip in a release's assets")
    release.add_argument("dir", type=Path)
    release.add_argument("--tag", required=True)
    release.add_argument("--repo", required=True)
    release.set_defaults(func=cmd_check_release)

    manifest = sub.add_parser("check-manifest", help="download each url in the manifest and compare sha256")
    manifest.add_argument("manifest", type=Path)
    manifest.add_argument("--repo", required=True)
    manifest.add_argument("--track", choices=TRACKS, required=True, help="the release track the manifest points into")
    manifest.set_defaults(func=cmd_check_manifest)

    release_manifest = sub.add_parser(
        "check-release-manifest", help="check-manifest on a release's own manifest, against its downloaded assets"
    )
    release_manifest.add_argument("dir", type=Path)
    release_manifest.add_argument("--tag", required=True)
    release_manifest.add_argument("--repo", required=True)
    # A QEMU release's manifest holds only the targets it moves (pin.env QEMU_MANIFEST_TARGETS), not one per zip.
    release_manifest.add_argument(
        "--track", choices=[VZ_HELPER.name], required=True, help="a track whose release manifest covers every target"
    )
    release_manifest.set_defaults(func=cmd_check_release_manifest)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
