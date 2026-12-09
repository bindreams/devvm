#!/usr/bin/env bash
# Signs a devvm-vz-helper binary ad hoc with the virtualization entitlement, which Virtualization.framework requires of
# the process that runs a VM, and checks the signature. With --check-only it only checks.
#
# Usage: sign.sh [--check-only] <binary>
set -Eeuo pipefail
trap 'echo "sign.sh: failed at line ${LINENO} (exit $?)" >&2' ERR

main() {
    local check_only=false
    if [[ "${1:-}" == "--check-only" ]]; then
        check_only=true
        shift
    fi
    local binary="${1:?usage: sign.sh [--check-only] <binary>}"
    local here
    here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    if [[ "$check_only" == false ]]; then
        codesign --force --sign - --entitlements "${here}/../entitlements.plist" "$binary"
    fi
    codesign --verify --strict "$binary"
    if ! codesign --display --entitlements - --xml "$binary" \
        | plutil -extract 'com\.apple\.security\.virtualization' raw - \
        | grep -qx true; then
        echo "sign.sh: ${binary} lacks com.apple.security.virtualization" >&2
        exit 1
    fi
}

main "$@"
