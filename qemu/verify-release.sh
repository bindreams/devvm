#!/usr/bin/env bash
# The QEMU track's own checks on a release's downloaded assets (see reusable-verify-release.yaml).
#
# Usage: verify-release.sh <assets dir>
# Input env: TAG  the release tag (qemu-<version>-<revision>)
#            GITHUB_REPOSITORY  owner/repo
# Run from the repository root at the tagged commit.
set -Eeuo pipefail
shopt -s nullglob

trap 'echo "verify-release.sh: failed at line ${LINENO} (exit $?)" >&2' ERR

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

main() {
    local assets="${1:?usage: verify-release.sh <assets dir>}"
    : "${TAG:?}" "${GITHUB_REPOSITORY:?}"

    # shellcheck source=pin.env
    source "$here/pin.env"

    # The tag must match the pin at its commit.
    if [[ "$TAG" != "qemu-${QEMU_VERSION}-${QEMU_REVISION}" ]]; then
        echo "::error::the tag ${TAG} is not the pin at its commit: qemu-${QEMU_VERSION}-${QEMU_REVISION}"
        exit 1
    fi

    check_tarball "$assets"
    check_urls "$assets"
}

check_tarball() {
    local assets="$1" actual tarball="${1}/qemu-${QEMU_VERSION}.tar.xz"
    if [[ ! -f "$tarball" ]]; then
        echo "::error::the release has no ${tarball##*/}"
        exit 1
    fi
    actual="$(sha256sum < "$tarball")"
    actual="${actual%% *}"
    if [[ "$actual" != "$QEMU_SHA256" ]]; then
        echo "::error::the published QEMU tarball is not the pinned one: ${actual} != ${QEMU_SHA256}"
        exit 1
    fi
}

# One build zip per target, each passing assets.py check-urls.
check_urls() {
    uv run --script "$here/assets.py" check-release "$1" --tag "$TAG" --repo "$GITHUB_REPOSITORY"
}

main "$@"
