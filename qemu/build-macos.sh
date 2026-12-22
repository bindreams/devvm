# shellcheck shell=bash
# The aarch64 macOS part of build.sh, with build tools and libraries from Homebrew, except libslirp, which it builds
# itself (build_libslirp). Sourced by build.sh; defines the functions that build-msys2.sh defines for Windows. The
# libraries are bundled afterwards by macho_deps.py, which also signs the executables.

# macOS ships bash 3.2; build.sh needs mapfile -d, new in 4.4.
if ((BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4))); then
    echo "build.sh: needs bash 4.4 or newer (brew install bash), not ${BASH_VERSION}" >&2
    exit 1
fi

EXE=""
# An empty suffix puts the firmware and ROMs in share/, not share/qemu/, as on Windows. QEMU finds them relative to its
# executable either way.
PLATFORM_CONFIGURE_ARGS=(--enable-hvf --prefix=/qemu --with-suffix=)

posix_path() {
    echo "$1"
}

native_path() {
    echo "$1"
}

sha256_hex() {
    local sum
    sum="$(shasum -a 256 <"$1")"
    echo "${sum%% *}"
}

cpu_count() {
    sysctl -n hw.ncpu
}

extract_tarball() {
    : >"$WORK/symlinks.txt"
    tar -xf "$WORK/$tarball" -C "$WORK/src"
}

prepare_source() {
    :
}

# libslirp is built from the pinned upstream archive with qemu/libslirp-patches/ (see its README), not taken from
# Homebrew, and installed under $WORK for QEMU's configure to find through pkg-config. Needs the deployment target that
# prepare_build_tools exports; its glib is Homebrew's.
build_libslirp() {
    stage "e3b: libslirp"
    local archive="$WORK/libslirp-${LIBSLIRP_VERSION:?}.tar.gz" actual patches_before="${#applied_patches[@]}"
    local source_dir="$WORK/libslirp-src" prefix="$WORK/libslirp-prefix"
    curl -fsSL -o "$archive" "${LIBSLIRP_URL:?}"
    actual="$(sha256_hex "$archive")"
    if [[ "$actual" != "${LIBSLIRP_SHA256:?}" ]]; then
        fail "sha256 mismatch for ${LIBSLIRP_URL}: expected ${LIBSLIRP_SHA256}, got ${actual}"
    fi

    rm -rf "$source_dir" "$prefix" "$WORK/libslirp-build"
    mkdir -p "$source_dir"
    tar -xf "$archive" -C "$source_dir" --strip-components=1
    apply_patch_dir libslirp-patches "$source_dir"
    if ((${#applied_patches[@]} == patches_before)); then
        fail "no patch in qemu/libslirp-patches/ was applied"
    fi

    meson setup "$WORK/libslirp-build" "$source_dir" --prefix="$prefix" --libdir=lib --buildtype=release \
        --default-library=shared "-Dversion_suffix=${LIBSLIRP_VERSION_SUFFIX:?}"
    meson install -C "$WORK/libslirp-build"
    export PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
}

# configure's mkvenv needs setuptools and wheel, which Homebrew's python lacks; downloads are disabled for configure.
# QEMU finds libfdt by library name, not pkg-config, and Homebrew's lib directory is not on the compiler's path.
prepare_build_tools() {
    stage "e3: build tools"
    local dtc
    export MACOSX_DEPLOYMENT_TARGET="${DARWIN_MIN_MACOS:?}"
    rm -rf "$WORK/python"
    python3 -m venv "$WORK/python"
    "$WORK/python/bin/python" -m pip install --quiet setuptools wheel
    dtc="$(brew --prefix dtc)"
    PLATFORM_CONFIGURE_ARGS+=(
        --python="$WORK/python/bin/python"
        --extra-cflags="-I${dtc}/include" --extra-ldflags="-L${dtc}/lib"
    )
    build_libslirp
}

build_environment() {
    echo "Build environment:"
    sw_vers
    clang --version
    echo
    echo "Homebrew packages of the build environment (brew list --versions):"
    brew list --versions
    echo
    echo "libslirp, built from ${LIBSLIRP_URL} (sha256 ${LIBSLIRP_SHA256}), version string suffix ${LIBSLIRP_VERSION_SUFFIX}"
    echo
    echo "Python packages of configure's python (pip freeze --all):"
    "$WORK/python/bin/python" -m pip freeze --all
}
