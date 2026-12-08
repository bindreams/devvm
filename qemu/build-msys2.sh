# shellcheck shell=bash
# The Windows x64 part of build.sh, run in an MSYS2 UCRT64 shell. Sourced by build.sh; defines the functions that
# build-macos.sh defines for macOS.

EXE=".exe"
# WHPX is the accelerator on Windows. The prefix has a drive letter so MSYS2 argument conversion leaves it alone.
PLATFORM_CONFIGURE_ARGS=(--enable-whpx --prefix=C:/qemu)

posix_path() {
    cygpath -u "$1"
}

# A path for a native Windows program (make's DESTDIR).
native_path() {
    cygpath -m "$1"
}

sha256_hex() {
    local sum
    sum="$(sha256sum <"$1")"
    echo "${sum%% *}"
}

cpu_count() {
    nproc
}

extract_tarball() {
    # The tarball holds 72 symlinks, none read by this build, and an MSYS2 tar cannot create them as native links.
    # Skip exactly those (and only those, so a truncated extract still fails) and record them.
    python - "$WORK/$tarball" "$WORK/symlinks.txt" <<'PY'
import sys
import tarfile

tarball, out = sys.argv[1:]
skippable = ("roms/", "tests/", "rust/", "subprojects/libvduse/", "subprojects/libvhost-user/")
links = []
with tarfile.open(tarball) as archive:
    for member in archive:
        if member.issym() or member.islnk():
            if not member.name.split("/", 1)[1].startswith(skippable):
                sys.exit(f"link outside the paths this build can skip: {member.name}")
            links.append(member.name)
with open(out, "w", newline="\n") as f:
    f.write("\n".join(links) + "\n")
print(f"{len(links)} links to skip")
PY
    tar -xf "$WORK/$tarball" -C "$WORK/src" --anchored --no-wildcards --exclude-from="$WORK/symlinks.txt"
}

prepare_source() {
    stage "e: manifest"
    # version.rc is linked into every QEMU executable (meson.build: version_res), so one resource line covers them
    # all. 24 is RT_MANIFEST and 1 the id Windows reads for an executable. A silent no-op would give every executable
    # the ANSI code page again, so check the result.
    local line='1 24 "devvm.manifest"'
    cp "$here/devvm.manifest" "$src/devvm.manifest"
    printf '
%s
' "$line" >>"$src/version.rc"
    if ! grep -qxF "$line" "$src/version.rc"; then
        fail "version.rc lacks the manifest resource line"
    fi
    if ! cmp -s "$here/devvm.manifest" "$src/devvm.manifest"; then
        fail "devvm.manifest was not copied into the source root"
    fi
}

prepare_build_tools() {
    :
}

build_environment() {
    echo "Packages of the build environment (pacman -Q):"
    pacman -Q
}
