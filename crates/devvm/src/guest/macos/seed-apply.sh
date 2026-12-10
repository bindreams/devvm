#!/bin/sh
# Applies the seed devvm attaches to every instance, a FAT volume labelled CIDATA: the client's authorized key, the
# hostname, the host key pair. launchd runs it as root at every boot (devvm.seed.plist). It also grows the boot APFS
# container into the room an instance disk has beyond its base's.
#
# sshd's only host key is the one this writes under /var/run, which macOS empties at boot, so sshd refuses every
# connection of a boot until this has run. The key is written last: once devvm connects, the report it reads is there.
set -eu

account=user
keys=/var/run/devvm
status=/var/run/devvm/seed-status
mount_point=/var/run/devvm/seed

# The device of the whole disk whose volume is labelled CIDATA; fails while no disk carries it.
seed_device() {
    disks=$(diskutil list -plist) || return 1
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
# the failure bound.
wait_for_seed() {
    until device=$(seed_device); do
        sleep 1
    done
    printf '%s\n' "$device"
}

# Where the seed is mounted. `diskutil mount` leaves a volume that Disk Arbitration already mounted where it is.
mount_seed() {
    diskutil mount readOnly -mountPoint "$mount_point" "$1" >/dev/null || return 1
    diskutil info -plist "$1" | plutil -extract MountPoint raw -o - -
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

install_host_key() {
    install -m 644 "$seed/ssh_host_ed25519_key.pub" "$keys/ssh_host_ed25519_key.pub" || return 1
    install -m 600 "$seed/ssh_host_ed25519_key" "$keys/ssh_host_ed25519_key" || return 1
}

# Runs the step "$2", adding "cannot $1" to the report when it fails.
attempt() {
    if ! "$2"; then
        problems="${problems}cannot $1
"
    fi
}

mkdir -p -m 700 "$keys" "$mount_point"
device=$(wait_for_seed)
seed=$(mount_seed "$device")

problems=
attempt "install the authorized key of $account" install_authorized_key
attempt "set the hostname" set_hostname
attempt "grow the disk" grow_disk
if [ -z "$problems" ]; then
    printf 'applied\n' > "$status"
else
    printf '%s' "$problems" > "$status"
fi
install_host_key
diskutil eject "$device" >/dev/null
