#!/bin/sh
# Applies the seed devvm attaches to every instance: the client's authorized key, the hostname, the host key pair. The
# seed is a tar archive written to the raw disk, with no file system for Disk Arbitration to mount; its first member,
# empty, is named $marker. launchd runs this as root at every boot (devvm.seed.plist).
#
# The disk stays attached: an internal disk with no volume refuses `diskutil eject`. Its device node, like every disk's,
# is root:operator 0640, and operator has no member but root.
#
# sshd's only host key is the one this writes under /var/run, which macOS empties at boot, so sshd refuses every
# connection of a boot until this has run. The key is written after the report: once devvm connects, the report it reads
# is there. Without a host key nobody can read that report, so its lines also go to the console: the virtio console,
# which devvm keeps as the instance's serial log (/dev/console does not reach it).
set -eu

account=user
keys=/var/run/devvm
status=/var/run/devvm/seed-status
# The seed's files, the private host key among them, are read into a directory only root can open.
seed=/var/run/devvm/seed
devices=/dev
console=/dev/cu.virtio
marker=devvm-seed

# Runs "$@", its output in the log only when it fails.
quietly() {
    if output=$("$@" 2>&1); then
        return 0
    fi
    printf '%s\n' "$output" >&2
    return 1
}

# Prints the raw device of the first whole disk whose first archive member is named $marker; returns 1 while no disk
# is. A disk that cannot be read is passed over.
seed_device() {
    for device in "$devices"/rdisk*; do
        case ${device##*/} in
            rdisk*s*) continue ;;
        esac
        # The member's name is the first 100 bytes of its header, padded with NULs.
        name=$(head -c 100 "$device" 2>/dev/null | tr -d '\000')
        if [ "$name" = "$marker" ]; then
            printf '%s\n' "$device"
            return 0
        fi
    done
    return 1
}

# The disk can appear after launchd starts this daemon. The wait has no end of its own: devvm's bound on the boot is
# the failure bound. The log says once that it waits.
wait_for_seed() {
    said=
    until device=$(seed_device); do
        if [ -z "$said" ]; then
            printf 'devvm.seed: waiting for the seed disk\n' >&2
            said=1
        fi
        sleep 1
    done
    printf '%s\n' "$device"
}

install_authorized_key() {
    home=$(dscl . -read "/Users/$account" NFSHomeDirectory) || return 1
    home=${home#NFSHomeDirectory: }
    group=$(id -gn "$account") || return 1
    install -d -m 700 -o "$account" -g "$group" "$home/.ssh" || return 1
    install -m 600 -o "$account" -g "$group" "$seed/authorized_keys" "$home/.ssh/authorized_keys" || return 1
}

set_hostname() {
    name=$(cat "$seed/hostname") || return 1
    scutil --set HostName "$name" || return 1
    scutil --set LocalHostName "$name" || return 1
    scutil --set ComputerName "$name" || return 1
}

# Copies stdin to a new file beside "$2" with mode "$1" and prints its path. Renamed over "$2", it appears whole: sshd
# and devvm read files this writes while it runs.
stage() {
    staged=$(mktemp "$2.XXXXXX") || return 1
    if cat > "$staged" && chmod "$1" "$staged"; then
        printf '%s\n' "$staged"
        return 0
    fi
    rm -f "$staged"
    return 1
}

# Renames the staged file "$1" over "$2"; removes it if it cannot.
place() {
    if ! mv -f "$1" "$2"; then
        rm -f "$1"
        return 1
    fi
}

# Puts stdin at "$2" with mode "$1", whole.
put() {
    staged=$(stage "$1" "$2") || return 1
    place "$staged" "$2"
}

# Puts the public host key in place, and stages the private one in $host_key for install_host_key.
stage_host_key() {
    put 644 "$keys/ssh_host_ed25519_key.pub" < "$seed/ssh_host_ed25519_key.pub" || return 1
    host_key=$(stage 600 "$keys/ssh_host_ed25519_key" < "$seed/ssh_host_ed25519_key") || return 1
}

install_host_key() {
    place "$host_key" "$keys/ssh_host_ed25519_key"
}

note() {
    problems="${problems}cannot $1
"
}

# Runs the command "$2" and on, noting "cannot $1" when it fails.
attempt() {
    what=$1
    shift
    if ! "$@"; then
        note "$what"
    fi
}

# Reads the seed on the device "$1" into $seed, applies it and stages the host key.
apply_seed() {
    if ! quietly bsdtar -x -f "$1" -C "$seed"; then
        note "read the seed"
        return 0
    fi
    attempt "install the authorized key of $account" install_authorized_key
    attempt "set the hostname" set_hostname
    attempt "read the host key" stage_host_key
}

# `applied`, or the problems.
report() {
    if [ -z "$problems" ]; then
        printf 'applied\n'
    else
        printf '%s' "$problems"
    fi
}

publish_report() {
    report | put 644 "$status"
}

# Makes the directories of the report, the keys and the seed's files; notes the first it cannot make.
make_dirs() {
    if ! mkdir -p -m 755 "$keys"; then
        note "make $keys"
        return 1
    fi
    if ! mkdir -p -m 700 "$seed"; then
        note "make $seed"
        return 1
    fi
}

main() {
    problems=
    host_key=
    device=$(wait_for_seed)
    if make_dirs; then
        apply_seed "$device"
        attempt "write the report" publish_report
        if [ -n "$host_key" ]; then
            attempt "install the host key" install_host_key
        fi
    fi
    report | sed 's/^/devvm.seed: /' >&2
    if [ -n "$problems" ]; then
        report | sed 's/^/devvm.seed: /' >> "$console"
    fi
}

main
