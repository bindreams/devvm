#!/usr/bin/env bash
# Signs a devvm-vz-helper binary ad hoc with the virtualization entitlement, which Virtualization.framework requires of
# the process that runs a VM, and checks the signature.
#
# Usage: sign.sh <binary>
set -Eeuo pipefail
trap 'echo "sign.sh: failed at line ${LINENO} (exit $?)" >&2' ERR

main() {
    local binary="${1:?usage: sign.sh <binary>}"
    local here
    here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    codesign --force --sign - --entitlements "${here}/../entitlements.plist" "$binary"
    codesign --verify --strict "$binary"
    if ! codesign --display --entitlements - --xml "$binary" \
        | plutil -extract 'com\.apple\.security\.virtualization' raw - \
        | grep -qx true; then
        echo "sign.sh: ${binary} lacks com.apple.security.virtualization" >&2
        exit 1
    fi
}

main "$@"
