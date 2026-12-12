#!/bin/sh
# Applies the seed devvm attaches to every instance, a FAT volume labelled CIDATA: the client's authorized key, the
# hostname, the host key pair. launchd runs it as root at every boot (devvm.seed.plist). It also grows the boot APFS
# container into the room an instance disk has beyond its base's.
#
# sshd's only host key is the one this writes under /var/run, which macOS empties at boot, so sshd refuses every
# connection of a boot until this has run. The key is written after the report: once devvm connects, the report it reads
# is there. Without a host key nobody can read that report, so its lines also go to the console: the virtio console,
# which devvm keeps as the instance's serial log (/dev/console does not reach it).
set -eu

account=user
keys=/var/run/devvm
status=/var/run/devvm/seed-status
# The seed holds the private host key, and FAT has no owners: it is mounted where only root can reach it.
mount_parent=/var/run/devvm/seed
mount_point=/var/run/devvm/seed/volume
console=/dev/cu.virtio

# Runs "$@", its output in the log only when it fails.
quietly() {
    if output=$("$@" 2>&1); then
        return 0
    fi
    printf '%s\n' "$output" >&2
    return 1
}

# Prints the device of the whole disk whose volume is labelled CIDATA. Returns 1 while no disk carries it, and 2 when
# diskutil cannot list the disks.
seed_device() {
    disks=$(diskutil list -plist) || return 2
    i=0
    while disk=$(printf '%s' "$disks" | plutil -extract "WholeDisks.$i" raw -o - - 2>/dev/null); do
        name=$(diskutil info -plist "$disk" | plutil -extract VolumeName raw -o - - 2>/dev/null) || name=
        if [ "$name" = CIDATA ]; then
            printf '/dev/%s\n' "$disk"
            return 0
        fi
        i=$((i + 1))
    done
    return 1
}

# The disk can appear after launchd starts this daemon. The wait has no end of its own: devvm's bound on the boot is
# the failure bound. The log says why it waits once for each new reason.
wait_for_seed() {
    said=
    while :; do
        found=0
        device=$(seed_device) || found=$?
        case $found in
            0) break ;;
            1) reason="waiting for the seed disk" ;;
            *) reason="cannot list the disks" ;;
        esac
        if [ "$reason" != "$said" ]; then
            printf 'devvm.seed: %s\n' "$reason" >&2
            said=$reason
        fi
        sleep 1
    done
    printf '%s\n' "$device"
}

# Where the volume on the disk "$1" is mounted; empty while it is not.
mount_point_of() {
    diskutil info -plist "$1" | plutil -extract MountPoint raw -o - -
}

# Mounts the seed on the disk "$1" at $mount_point. Disk Arbitration may have mounted it world-readable, and
# `diskutil mount` does not move a mounted volume: unmount until it is here, by force so an open file cannot keep the key
# readable.
mount_seed() {
    # Whether the seed is at $mount_point is asked of the file system: diskutil names a mount point by another spelling
    # (/private/var for /var, decomposed accents).
    while [ "$(stat -f %Sd "$mount_point")" != "${1#/dev/}" ]; do
        mounted=$(mount_point_of "$1") || return 1
        if [ -n "$mounted" ]; then
            quietly diskutil unmount force "$1" || return 1
        fi
        quietly diskutil mount readOnly -mountPoint "$mount_point" "$1" || return 1
    done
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

# A container at its largest refuses to be resized (-69743), so it grows only when the disk has room past it.
grow_disk() {
    container=$(diskutil info -plist / | plutil -extract APFSContainerReference raw -o - -) || return 1
    limits=$(diskutil apfs resizeContainer "$container" limits -plist) || return 1
    current=$(printf '%s' "$limits" | plutil -extract CurrentSize raw -o - -) || return 1
    largest=$(printf '%s' "$limits" | plutil -extract MaximumSize raw -o - -) || return 1
    if [ "$current" -lt "$largest" ]; then
        diskutil apfs resizeContainer "$container" 0 || return 1
    fi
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

# Writes "$1" to the log and the console.
say() {
    printf 'devvm.seed: %s\n' "$1" >&2
    printf 'devvm.seed: %s\n' "$1" >> "$console"
}

# Under a root-only mount point, a seed left attached exposes nothing: log the failure, do not report it.
eject_seed() {
    if ! quietly diskutil eject "$1"; then
        say "cannot eject the seed"
    fi
}

# Runs the command "$2" and on, noting "cannot $1" when it fails.
attempt() {
    what=$1
    shift
    if ! "$@"; then
        note "$what"
    fi
}

# A seed the daemon cannot mount privately may be mounted where anyone can read it: it is ejected, files open there or
# not.
eject_seed_by_force() {
    attempt "eject the seed" quietly diskutil eject force "$1"
}

# Mounts the seed on the disk "$1" at $mount_point, applies it and stages the host key.
apply_seed() {
    if ! mount_seed "$1"; then
        note "mount the seed"
        eject_seed_by_force "$1"
        return 0
    fi
    seed=$mount_point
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

# Makes the directories of the report, the keys and the seed's mount point; notes the first it cannot make.
make_dirs() {
    if ! mkdir -p -m 755 "$keys"; then
        note "make $keys"
        return 1
    fi
    for dir in "$mount_parent" "$mount_point"; do
        if ! mkdir -p -m 700 "$dir"; then
            note "make $dir"
            return 1
        fi
    done
}

main() {
    problems=
    host_key=
    seed=
    attempt "grow the disk" grow_disk
    device=$(wait_for_seed)
    if make_dirs; then
        apply_seed "$device"
        attempt "write the report" publish_report
        if [ -n "$host_key" ]; then
            attempt "install the host key" install_host_key
        fi
        if [ -n "$seed" ]; then
            eject_seed "$device"
        fi
    else
        eject_seed_by_force "$device"
    fi
    report | sed 's/^/devvm.seed: /' >&2
    if [ -n "$problems" ]; then
        report | sed 's/^/devvm.seed: /' >> "$console"
    fi
}

main
