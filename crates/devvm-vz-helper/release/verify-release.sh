#!/usr/bin/env bash
# The vz-helper track's own checks on a release's downloaded assets (see reusable-verify-release.yaml): the tag is the
# helper's version at the tagged commit, and the manifest the release carries names its zip and the zip's sha256.
#
# Usage: verify-release.sh <assets dir>
# Input env: TAG  the release tag (vz-helper-<version>); GITHUB_REPOSITORY  owner/repo
# Run from the repository root at the tagged commit.
set -Eeuo pipefail
trap 'echo "verify-release.sh: failed at line ${LINENO} (exit $?)" >&2' ERR

main() {
    local assets="${1:?usage: verify-release.sh <assets dir>}"
    : "${TAG:?}" "${GITHUB_REPOSITORY:?}"

    local version
    version="$(sed -n 's/^version = "\(.*\)"$/\1/p' crates/devvm-vz-helper/Cargo.toml | head -n 1)"
    if [[ "$TAG" != "vz-helper-${version}" ]]; then
        echo "::error::the tag ${TAG} is not the helper's version at its commit: vz-helper-${version}"
        exit 1
    fi

    uv run --script qemu/assets.py check-release-manifest "$assets" --tag "$TAG" --repo "$GITHUB_REPOSITORY" \
        --track vz-helper
}

main "$@"
