#!/usr/bin/env bash
# The committed vz-helper-manifest.toml against the releases: each table's url serves a file whose sha256 is the
# table's. The manifest may be absent only while no vz-helper release is published.
#
# Usage: check-manifest.sh <manifest>
# Input env: REPO  owner/repo; GH_TOKEN  for the release listing
set -Eeuo pipefail
trap 'echo "check-manifest.sh: failed at line ${LINENO} (exit $?)" >&2' ERR

main() {
    local manifest="${1:?usage: check-manifest.sh <manifest>}"
    : "${REPO:?}"

    if [[ ! -f "$manifest" ]]; then
        local published
        published="$(gh api -X GET --paginate "repos/${REPO}/releases" \
            --jq '.[] | select(.draft == false and (.tag_name | startswith("vz-helper-"))) | .tag_name')"
        if [[ -n "$published" ]]; then
            echo "::error::${manifest} is missing, and vz-helper releases are published: ${published//$'\n'/ }"
            exit 1
        fi
        echo "no ${manifest}, and no vz-helper release is published"
        return
    fi

    local urls sums
    mapfile -t urls < <(sed -n 's/^url = "\(.*\)"$/\1/p' "$manifest")
    mapfile -t sums < <(sed -n 's/^sha256 = "\(.*\)"$/\1/p' "$manifest")
    if [[ "${#urls[@]}" -eq 0 || "${#urls[@]}" -ne "${#sums[@]}" ]]; then
        echo "::error::${manifest} does not have one url and one sha256 per table"
        exit 1
    fi
    local i actual
    for i in "${!urls[@]}"; do
        actual="$(curl -X GET -fsSL "${urls[$i]}" | sha256sum)"
        if [[ "${actual%% *}" != "${sums[$i]}" ]]; then
            echo "::error::${urls[$i]} has sha256 ${actual%% *}, not the manifest's ${sums[$i]}"
            exit 1
        fi
        echo "ok: ${urls[$i]}"
    done
}

main "$@"
