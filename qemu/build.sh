#!/usr/bin/env bash
# Build the pinned QEMU (qemu/pin.env) for Windows x64 in an MSYS2 UCRT64 shell (build-msys2.sh), or for aarch64
# macOS with Homebrew's build tools and libraries (build-macos.sh).
#
# Input env:  STAGE  output directory (receives bin/, share/, licenses/qemu/, BUILD-INFO.txt)
#             WORK   scratch directory (receives the verified tarball, signature and source tree)
# Libraries are bundled afterwards by pe_deps.py (Windows) or macho_deps.py (macOS); THIRD-PARTY.txt and SOURCE.txt by
# third_party.py.
# qemu/patches/*.patch are applied to the source in name order: unmerged upstream fixes and devvm's own changes.
# Delete a patch once the pinned QEMU contains it. build-macos.sh applies qemu/libslirp-patches/ to libslirp the same way.
set -Eeuxo pipefail
exec 2>&1

stage_name="start"
applied_patches=()
trap 'echo "build.sh: stage \"${stage_name}\" failed at line ${LINENO} (exit $?)" >&2' ERR

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

case "$(uname -s)" in
    MINGW* | MSYS*)
        # shellcheck source=build-msys2.sh
        source "$here/build-msys2.sh"
        ;;
    Darwin)
        # shellcheck source=build-macos.sh
        source "$here/build-macos.sh"
        ;;
    *)
        echo "build.sh: no build for $(uname -s)" >&2
        exit 1
        ;;
esac

stage() {
    stage_name="$1"
    echo "=== stage ${stage_name} ==="
}

fail() {
    echo "build.sh: stage \"${stage_name}\": $*" >&2
    exit 1
}

load_pin() {
    # shellcheck source=pin.env
    source "$here/pin.env"
    : "${QEMU_VERSION:?}" "${QEMU_REVISION:?}" "${QEMU_SHA256:?}" "${QEMU_SIGNING_KEY:?}"
    : "${STAGE:?STAGE must name the output directory}" "${WORK:?WORK must name a scratch directory}"
    STAGE="$(posix_path "$STAGE")"
    WORK="$(posix_path "$WORK")"
    tarball="qemu-${QEMU_VERSION}.tar.xz"
    tarball_url="https://download.qemu.org/${tarball}"
    src="$WORK/src/qemu-${QEMU_VERSION}"
    mkdir -p "$WORK"
}

download() {
    stage "a: download"
    curl -fsSL -o "$WORK/$tarball" "$tarball_url"
    curl -fsSL -o "$WORK/$tarball.sig" "$tarball_url.sig"
}

verify_sha256() {
    stage "b: sha256"
    local actual
    actual="$(sha256_hex "$WORK/$tarball")"
    if [[ "$actual" != "$QEMU_SHA256" ]]; then
        fail "sha256 mismatch for ${tarball_url}: expected ${QEMU_SHA256}, got ${actual}"
    fi
}

verify_signature() {
    stage "c: gpg"
    local gnupg_home="$WORK/gnupg" status valid primary
    rm -rf "$gnupg_home"
    mkdir -p "$gnupg_home"
    chmod 700 "$gnupg_home"

    curl -fsSL -o "$WORK/signer.asc" "https://keys.openpgp.org/vks/v1/by-fingerprint/${QEMU_SIGNING_KEY}"
    gpg --homedir "$gnupg_home" --batch --import "$WORK/signer.asc"

    if ! status="$(gpg --homedir "$gnupg_home" --batch --status-fd 1 --verify "$WORK/$tarball.sig" "$WORK/$tarball" 2>"$WORK/gpg-verify.err")"; then
        cat "$WORK/gpg-verify.err"
        fail "gpg --verify failed for ${tarball}"
    fi

    # An expired or revoked key still reports a signature as valid on stderr; the status lines say which it is.
    if grep -Eq '^\[GNUPG:\] (BADSIG|EXPKEYSIG|REVKEYSIG|EXPSIG|ERRSIG) ' <<<"$status"; then
        fail "bad, expired or revoked signature: $(grep -E '^\[GNUPG:\] (BADSIG|EXPKEYSIG|REVKEYSIG|EXPSIG|ERRSIG) ' <<<"$status")"
    fi
    if ! grep -q '^\[GNUPG:\] GOODSIG ' <<<"$status"; then
        fail "no GOODSIG line in: ${status}"
    fi

    # VALIDSIG <fpr> <date> <ts> <expire> <version> <reserved> <pk-algo> <hash-algo> <class> <primary-key-fpr>
    valid="$(grep '^\[GNUPG:\] VALIDSIG ' <<<"$status" || true)"
    primary="${valid##* }"
    if [[ -z "$valid" || "$primary" != "$QEMU_SIGNING_KEY" ]]; then
        fail "signature is not from ${QEMU_SIGNING_KEY} (VALIDSIG: ${valid:-none})"
    fi
}

extract() {
    stage "d: extract"
    rm -rf "$WORK/src"
    mkdir -p "$WORK/src"
    extract_tarball
    if [[ ! -f "$src/configure" ]]; then
        fail "no configure script in ${src}"
    fi
}

apply_patches() {
    stage "e2: patches"
    apply_patch_dir patches "$src"
}

# Apply qemu/<directory>/*.patch to the source tree <tree>, in name order, and record each for BUILD-INFO.txt.
# --forward: a patch the source already contains fails instead of being applied reversed. --fuzz=0: a hunk whose context
# moved fails instead of landing in the wrong place.
apply_patch_dir() {
    local directory="$1" tree="$2" patch_file patch_sha
    for patch_file in "$here/$directory"/*.patch; do
        [[ -e "$patch_file" ]] || continue
        patch -p1 --forward --batch --fuzz=0 --no-backup-if-mismatch -d "$tree" -i "$patch_file"
        patch_sha="$(sha256_hex "$patch_file")"
        applied_patches+=("$directory/$(basename "$patch_file") sha256:${patch_sha}")
    done
}

configure() {
    stage "f: configure"
    # Everything off, then only what devvm needs; each --enable-* fails configure when its dependency is missing.
    # pixman: the VGA and virtio-gpu devices need it. --disable-debug-info: size. The platform adds its accelerator and
    # the prefix; the install is relocated into $STAGE afterwards.
    configure_args=(
        --without-default-features
        --enable-system --enable-tcg --enable-slirp --enable-tools --enable-pixman
        --enable-fdt=system --enable-install-blobs
        --disable-docs --disable-guest-agent --disable-rust --disable-download --disable-debug-info
        --target-list=x86_64-softmmu,aarch64-softmmu
        "${PLATFORM_CONFIGURE_ARGS[@]}" --bindir=bin --datadir=share
    )
    rm -rf "$WORK/build"
    mkdir -p "$WORK/build"
    (cd "$WORK/build" && "$src/configure" "${configure_args[@]}")
}

compile() {
    stage "g: make"
    (cd "$WORK/build" && make -j"$(cpu_count)")
}

install_to_destdir() {
    stage "h: install"
    rm -rf "$WORK/destdir"
    (cd "$WORK/build" && make DESTDIR="$(native_path "$WORK/destdir")" install)
}

lay_out_stage() {
    stage "i: layout"
    local -a hits
    local root path
    mapfile -d '' -t hits < <(find "$WORK/destdir" -type f -name "qemu-system-x86_64${EXE}" -path '*/bin/*' -print0)
    if [[ "${#hits[@]}" -ne 1 ]]; then
        fail "expected one bin/qemu-system-x86_64${EXE} under ${WORK}/destdir, found ${#hits[@]}"
    fi
    root="$(dirname "$(dirname "${hits[0]}")")"
    if [[ ! -d "$root/share" ]]; then
        fail "no share beside ${hits[0]}"
    fi

    rm -rf "$STAGE"
    mkdir -p "$STAGE"
    mv "$root/bin" "$root/share" "$STAGE/"

    for path in "bin/qemu-img${EXE}" "bin/qemu-system-aarch64${EXE}" "bin/qemu-system-x86_64${EXE}" \
        share/edk2-x86_64-code.fd share/edk2-i386-vars.fd \
        share/edk2-aarch64-code.fd share/edk2-arm-vars.fd \
        share/vgabios-stdvga.bin share/efi-e1000e.rom share/efi-virtio.rom share/keymaps/en-us; do
        if [[ ! -f "$STAGE/$path" ]]; then
            fail "installed tree lacks ${path}"
        fi
    done
}

# Entries of share/ that stay (globs). x86_64: edk2 UEFI, SeaBIOS, VGA BIOSes, NIC option ROMs (iPXE), qboot, KVM APIC,
# direct-boot option ROMs. aarch64: edk2 aarch64/arm and the arm BMC boot ROMs.
keep_in_share=(
    edk2-x86_64-code.fd edk2-x86_64-secure-code.fd edk2-i386-code.fd edk2-i386-secure-code.fd edk2-i386-vars.fd
    edk2-aarch64-code.fd edk2-arm-code.fd edk2-arm-vars.fd
    bios.bin bios-256k.bin bios-microvm.bin qboot.rom 'vgabios*.bin' 'pxe-*.rom' 'efi-*.rom'
    kvmvapic.bin linuxboot_dma.bin multiboot_dma.bin pvh.bin
    ast27x0_bootrom.bin npcm7xx_bootrom.bin npcm8xx_bootrom.bin
    keymaps
)

prune() {
    stage "j: prune"
    local tool found entry name pattern kept
    local expected="qemu-img${EXE} qemu-system-aarch64${EXE} qemu-system-x86_64${EXE}"
    local -a removed=()
    # Only what qemu-system-x86_64 or qemu-system-aarch64 can load stays in share/: the prebuilt blobs of the other
    # targets (ppc, s390, hppa, riscv, ...) cost size and licence surface and no shipped emulator reads them. The
    # firmware descriptors (share/firmware) hold install-time absolute paths and devvm passes explicit pflash paths.
    # Each pattern must match: an upstream rename fails here, not as a missing ROM in a guest.
    for pattern in "${keep_in_share[@]}"; do
        if ! compgen -G "$STAGE/share/$pattern" >/dev/null; then
            fail "nothing in share/ matches '${pattern}'"
        fi
    done
    for entry in "$STAGE"/share/*; do
        name="${entry##*/}"
        kept=no
        for pattern in "${keep_in_share[@]}"; do
            if [[ "$name" == $pattern ]]; then
                kept=yes
            fi
        done
        if [[ "$kept" == no ]]; then
            removed+=("$name")
            rm -rf "$entry"
        fi
    done
    printf '%s\n' "${removed[@]}" >"$WORK/pruned.txt"
    # --enable-tools builds these together with qemu-img; devvm uses none of them.
    for tool in qemu-io qemu-nbd qemu-storage-daemon qemu-edid; do
        rm -f "$STAGE/bin/${tool}${EXE}"
    done

    found="$(cd "$STAGE/bin" && ls -1 -- *"${EXE}" | tr '\n' ' ')"
    found="${found% }"
    if [[ "$found" != "$expected" ]]; then
        fail "executables in bin/ are '${found}', expected '${expected}'"
    fi
}

copy_licenses() {
    stage "k: licenses"
    mkdir -p "$STAGE/licenses/qemu"
    cp "$src/COPYING" "$src/COPYING.LIB" "$src/LICENSE" "$src/pc-bios/edk2-licenses.txt" "$STAGE/licenses/qemu/"
    cp "$src/pc-bios/README" "$STAGE/licenses/qemu/pc-bios-README"
}

write_build_info() {
    stage "l: build info"
    {
        echo "QEMU version: ${QEMU_VERSION}"
        echo "Release revision: ${QEMU_REVISION}"
        echo "Source tarball: ${tarball_url}"
        echo "Source sha256: ${QEMU_SHA256}"
        echo "Signing key: ${QEMU_SIGNING_KEY}"
        echo "Build scripts commit: ${GITHUB_SHA:-unknown}"
        echo "Configure: ${configure_args[*]}"
        echo "Patches applied: ${applied_patches[*]:-none}"
        echo
        echo "Symlinks of the tarball not extracted (not read by this build):"
        cat "$WORK/symlinks.txt"
        echo
        echo "Entries of share/ removed (no shipped emulator loads them):"
        cat "$WORK/pruned.txt"
        echo
        build_environment
    } >"$STAGE/BUILD-INFO.txt"
}

main() {
    load_pin
    download
    verify_sha256
    verify_signature
    extract
    prepare_source
    apply_patches
    prepare_build_tools
    configure
    compile
    install_to_destdir
    lay_out_stage
    prune
    copy_licenses
    write_build_info
    stage "done"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main
fi
