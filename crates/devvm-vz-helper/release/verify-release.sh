#!/usr/bin/env bash
# The vz-helper track's own checks on a release's downloaded assets (see reusable-verify-release.yaml): the tag is the
# helper's version at the tagged commit, and the manifest table the release carries names its zip and the zip's sha256.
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

    local zip="devvm-vz-helper-${version}-aarch64-apple-darwin.zip"
    local manifest="${assets}/vz-helper-manifest.toml"
    if [[ ! -f "${assets}/${zip}" || ! -f "$manifest" ]]; then
        echo "::error::the release lacks ${zip} or vz-helper-manifest.toml"
        exit 1
    fi

    local actual expected_url
    actual="$(sha256sum < "${assets}/${zip}")"
    expected_url="https://github.com/${GITHUB_REPOSITORY}/releases/download/${TAG}/${zip}"
    if ! grep -qx "sha256 = \"${actual%% *}\"" "$manifest" || ! grep -qx "url = \"${expected_url}\"" "$manifest"; then
        echo "::error::vz-helper-manifest.toml does not name ${expected_url} with sha256 ${actual%% *}"
        cat "$manifest"
        exit 1
    fi
}

main "$@"
