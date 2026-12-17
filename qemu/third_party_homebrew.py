"""The libraries bundled with the macOS QEMU (`lib/*.dylib`): Homebrew's, with their formulae, licence texts and source
archives, and libslirp, which build-macos.sh builds from its pinned upstream archive. Runs after `macho_deps.py bundle`;
see third_party.py.

Homebrew installs no licence metadata to read the texts from, so they come from the formula's upstream source archive:
every file named like a licence (LICENCE_NAME), every file in a LICENSES directory, and every top-level file named for
a licence family (`GPL`, `BSD-2-Clause`). For a copyleft formula the release mirrors one archive holding what its
bottle was built from: the upstream source, the formula file at the homebrew-core commit Homebrew installed it from,
and the formula's patches and resources.
"""

import hashlib
import io
import json
import re
import subprocess
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

from third_party import COPYLEFT, PERMISSIVE, PIN, Failure, Package, Texts, asset_name, classify, fetch

CORE = "https://github.com/Homebrew/homebrew-core"
RAW_CORE = "https://raw.githubusercontent.com/Homebrew/homebrew-core"

TEXTS = Texts(
    libraries="Libraries (lib/*.dylib): Homebrew's, each built by the formula named below, and libslirp, built here.",
    recipe="Recipe",
    origin="upstream file name",
    qemu_changes="The build\n    applies qemu/patches/*.patch to this tarball in name order",
    archives="exactly the versions in lib/; each holds the\n"
    "    upstream source, the Homebrew formula that built it, and the formula's patches and resources",
    replace="The libraries are separate dylibs in lib/. lib/libslirp.0.dylib is built by qemu/build-macos.sh from the\n"
    "upstream archive named in THIRD-PARTY.txt with qemu/libslirp-patches/*.patch. A modified build of the same source\n"
    "can replace a dylib in lib/ once signed (an ad-hoc signature will do: codesign -s - -f <dylib>)",
)

# The bundled dylib that build-macos.sh builds from source, so no Homebrew keg holds it.
LIBSLIRP_DYLIB = "libslirp.0.dylib"
LIBSLIRP_LICENCES = "BSD-3-Clause"

LICENCE_NAME = re.compile(r"^(copying|licen[cs]e|copyright|notice|unlicense)([._-].*)?$|^readme\.licen[cs]e$", re.I)
# The extensions of source files, scripts and build inputs, which a file named like a licence (`license.c`) is not a
# text of. Any other extension may be a licence family or variant (`COPYING.GPLv2`, `LICENSE.BSD-3-Clause`).
CODE_EXTENSIONS = {
    "c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx", "m", "mm", "s", "asm", "rs", "go", "java", "cs",
    "py", "sh", "bash", "pl", "pm", "rb", "js", "ts", "lua", "tcl", "awk", "sed",
    "in", "am", "ac", "m4", "mk", "mak", "cmake", "build", "pc",
}  # fmt: skip
# Translated texts whose language code is also a code extension, by exact name: the bundled archives hold `.pl` and
# `.cs` code, so the extension alone cannot tell them apart.
TRANSLATED_LICENCES = {"COPYING.pl", "LICENSE.cs"}


# The formula's patches and resources, as Homebrew's own Ruby API states them. A patch kept inline in the formula file
# (DATA or a string) needs no file of its own: the formula file is mirrored. A local patch's file is passed on relative
# to the tap: Homebrew's API states it so, a tap clone may state it absolute. A formula with no tap passes it on as
# stated, and `formulae` refuses the formula.
PARTS_RB = """
require "json"
out = ARGV.map do |name|
  stable = Formula[name].stable
  patches = stable.patches.map do |p|
    if p.is_a?(LocalPatch)
      tap = Formula[name].tap&.path
      { kind: "local", file: tap ? Pathname(p.file).expand_path(tap).relative_path_from(tap).to_s : p.file.to_s }
    elsif p.is_a?(ExternalPatch) then { kind: "external", url: p.url, sha256: p.resource.checksum&.hexdigest }
    else { kind: "inline" }
    end
  end
  resources = stable.resources.values.map { |r| { url: r.url, sha256: r.checksum&.hexdigest } }
  { name: name, patches: patches, resources: resources }
end
puts JSON.generate(out)
"""


@dataclass
class Formula:
    """What a bundled formula's licence texts and source archive are made from."""

    package: Package
    url: str  # the upstream source archive
    sha256: str
    commit: str  # the homebrew-core commit of the formula file
    path: str  # the formula file in homebrew-core
    patches: list[dict]
    resources: list[dict]


def is_licence_file(member: PurePosixPath) -> bool:
    """Whether `member`, a path inside a source archive below its top directory, is a licence text: any file in a
    LICENSES directory, or a file named like one that is not code."""
    if len(member.parts) > 1 and member.parts[-2].upper() == "LICENSES":
        return True
    name = member.name
    named = LICENCE_NAME.match(name) or (len(member.parts) == 1 and name.upper().startswith(COPYLEFT + PERMISSIVE))
    code = member.suffix.removeprefix(".").lower() in CODE_EXTENSIONS and name not in TRANSLATED_LICENCES
    return bool(named) and not code


@dataclass
class Part:
    """A patch or resource of a formula, as its mirrored source archive holds it."""

    member: PurePosixPath  # below the archive's top directory
    url: str
    sha256: str | None  # as the formula states it; downloading checks it
    in_core: bool = False  # a file of homebrew-core, fetched at the formula's commit like the formula file


def parts(formula: Formula) -> list[Part]:
    """The formula's patches and resources, each under a member name of its own: its index, then its file name."""
    found = []
    for index, patch in enumerate(formula.patches):
        if patch["kind"] == "local":
            file = PurePosixPath(patch["file"])
            if file.is_absolute() or ".." in file.parts:
                raise Failure(f"{formula.package.name}: local patch {file} is outside homebrew-core")
            url, sha256, in_core = f"{RAW_CORE}/{formula.commit}/{file}", None, True
        elif patch["kind"] == "external":
            url, sha256, in_core = patch["url"], patch["sha256"], False
        else:
            continue
        found.append(Part(PurePosixPath("patches", f"{index}-{PurePosixPath(url).name}"), url, sha256, in_core))
    for index, resource in enumerate(formula.resources):
        member = PurePosixPath("resources", f"{index}-{PurePosixPath(resource['url']).name}")
        found.append(Part(member, resource["url"], resource["sha256"]))
    return found


def pkg_version(info: dict) -> str:
    """The keg version of a `brew info --json=v2` formula: the stable version, and `_<revision>` when not 0."""
    version = info["versions"]["stable"]
    return f"{version}_{info['revision']}" if info["revision"] else version


def libslirp_package() -> Package:
    """libslirp as build-macos.sh builds it: the pinned upstream archive plus qemu/libslirp-patches/. Its licence is
    permissive, so no source archive is mirrored; the recipe names where the source is."""
    return Package(
        name="libslirp",
        version=PIN["LIBSLIRP_VERSION"],
        licenses=LIBSLIRP_LICENCES,
        klass=classify(LIBSLIRP_LICENCES, "libslirp"),
        recipe=f"qemu/build-macos.sh builds {PIN['LIBSLIRP_URL']} (sha256 {PIN['LIBSLIRP_SHA256']}) with "
        "qemu/libslirp-patches/*.patch",
        mirror_asset="",
        origin_asset="",
        files=[LIBSLIRP_DYLIB],
    )


# Everything that touches the system is below --------------------------------------------------------------------------


def run(*argv: str) -> str:
    done = subprocess.run(list(argv), capture_output=True, text=True)
    if done.returncode != 0:
        raise Failure(f"{' '.join(argv)} failed: {done.stderr.strip()}")
    return done.stdout


def owners(stage: Path) -> dict[str, list[str]]:
    """The formula and keg version owning each `<stage>/lib/*.dylib`, found by name in Homebrew's `opt` links."""
    prefix = Path(run("brew", "--prefix").strip())
    cellar = Path(run("brew", "--cellar").strip())
    owned: dict[str, list[str]] = {}
    for dylib in sorted((stage / "lib").glob("*.dylib")):
        if dylib.name == LIBSLIRP_DYLIB:
            continue
        real = {path.resolve() for path in prefix.glob(f"opt/*/lib/{dylib.name}")}
        if len(real) != 1:
            raise Failure(f"{dylib.name} is in {len(real)} Homebrew kegs, not one: {sorted(map(str, real))}")
        (path,) = real
        formula, version = path.relative_to(cellar).parts[:2]
        owned.setdefault(f"{formula} {version}", []).append(dylib.name)
    return owned


def formulae(owned: dict[str, list[str]]) -> list[Formula]:
    names = [key.split(" ")[0] for key in owned]
    infos = {info["name"]: info for info in json.loads(run("brew", "info", "--json=v2", *names))["formulae"]}
    with tempfile.NamedTemporaryFile("w", suffix=".rb", delete=False) as script:
        script.write(PARTS_RB)
    parts = {part["name"]: part for part in json.loads(run("brew", "ruby", script.name, *names))}
    Path(script.name).unlink()

    found = []
    for key, files in owned.items():
        name, version = key.split(" ")
        info = infos[name]
        if pkg_version(info) != version:
            raise Failure(f"{name}: the installed keg is {version}, but Homebrew's formula is {pkg_version(info)}")
        if not info.get("tap_git_head") or info.get("tap") != "homebrew/core":
            raise Failure(f"{name}: not from a known homebrew/core commit (tap {info.get('tap')})")
        stable = info["urls"]["stable"]
        if stable.get("using") or not stable.get("checksum"):
            raise Failure(f"{name}: the source is not a checksummed archive download ({stable})")
        licenses = info.get("license") or ""
        mirror = asset_name(f"homebrew-{name}-{version}.src.tar.gz")
        package = Package(
            name=name,
            version=version,
            licenses=licenses,
            klass=classify(licenses, name),
            recipe=f"{CORE}/blob/{info['tap_git_head']}/{info['ruby_source_path']}",
            mirror_asset=mirror,
            origin_asset=mirror,
            files=files,
        )
        found.append(
            Formula(
                package, stable["url"], stable["checksum"], info["tap_git_head"], info["ruby_source_path"],
                parts[name]["patches"], parts[name]["resources"],
            )  # fmt: skip
        )
    return found


def download(url: str, sha256: str | None, dest: Path) -> Path:
    if not sha256:
        raise Failure(f"{url} has no checksum in its formula")
    fetch(url, dest)
    actual = hashlib.sha256(dest.read_bytes()).hexdigest()
    if actual != sha256:
        raise Failure(f"{url} has sha256 {actual}, its formula says {sha256}")
    return dest


def copy_licences(stage: Path, package: Package, url: str, archive: Path) -> None:
    target = stage / "licenses" / package.name
    copied = 0
    with tarfile.open(archive) as source:
        for member in source:
            inner = PurePosixPath(*PurePosixPath(member.name).parts[1:])
            if member.isfile() and inner.parts and is_licence_file(inner):
                path = target.joinpath(*inner.parts)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(source.extractfile(member).read())
                copied += 1
    if copied == 0:
        raise Failure(f"{package.name}: {url} holds no licence file")


def mirror(sources: Path, formula: Formula, archive: Path, work: Path) -> None:
    """Write the formula's source archive: upstream source, formula file, patches and resources."""
    root = PurePosixPath(formula.package.mirror_asset.removesuffix(".src.tar.gz"))
    members = {root / PurePosixPath(formula.url).name: archive}

    recipe = work / "formula.rb"
    fetch(f"{RAW_CORE}/{formula.commit}/{formula.path}", recipe)
    text = recipe.read_text(encoding="utf-8")
    if formula.url not in text or formula.sha256 not in text:
        raise Failure(f"{formula.path} at {formula.commit} does not name {formula.url} with sha256 {formula.sha256}")
    members[root / PurePosixPath(formula.path).name] = recipe

    for number, part in enumerate(parts(formula)):
        local = work / f"part-{number}"
        if part.in_core:
            fetch(part.url, local)
        else:
            download(part.url, part.sha256, local)
        members[root / part.member] = local

    sources.mkdir(parents=True, exist_ok=True)
    with tarfile.open(sources / formula.package.mirror_asset, "w:gz") as bundle:
        for name, path in sorted(members.items()):
            info = tarfile.TarInfo(name.as_posix())
            data = path.read_bytes()
            info.size = len(data)
            info.mode = 0o644
            bundle.addfile(info, io.BytesIO(data))


def document(stage: Path, sources: Path) -> list[Package]:
    found = formulae(owners(stage))
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        for formula in found:
            archive = download(formula.url, formula.sha256, work / f"{formula.package.name}-source")
            copy_licences(stage, formula.package, formula.url, archive)
            if formula.package.klass == "copyleft":
                mirror(sources, formula, archive, work)
        if not (stage / "lib" / LIBSLIRP_DYLIB).is_file():
            raise Failure(f"{LIBSLIRP_DYLIB} is not in lib/")
        libslirp = libslirp_package()
        archive = download(PIN["LIBSLIRP_URL"], PIN["LIBSLIRP_SHA256"], work / "libslirp-source")
        copy_licences(stage, libslirp, PIN["LIBSLIRP_URL"], archive)
    return [*(formula.package for formula in found), libslirp]
