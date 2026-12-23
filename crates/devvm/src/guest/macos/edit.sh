#!/bin/sh
# Edits a freshly installed macOS 26 or older, plugged in over USB, so that it boots past Setup Assistant with Remote
# Login on and the account $2 (uid 501, an administrator allowed to log in over SSH) whose password is the first line of
# $1/password. Run as root in a macOS 27 guest, which makes the password data: macOS 26 and older take no provisioning.
# The edited volume and its mount point go to $1/edited as `mount` lists them, for the build's check after its flush.
set -eu

d=$1
user=$2

# The installed system's Data volume appears once Disk Arbitration has probed the plugged-in disk. The check is made
# again each second; 300 s bound the wait for that event in the guest.
deadline=$(($(date +%s) + 300))
while true; do
    dev=$(diskutil list external | awk '/APFS Volume Data/ {print $NF}' | head -n 1)
    if [ -n "$dev" ]; then
        break
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "the installed disk's Data volume did not appear within 300 s of its USB attach:" >&2
        diskutil list external >&2
        exit 1
    fi
    sleep 1
done

# A volume Disk Arbitration mounts from an external disk ignores ownership; the account's files must keep theirs. The
# mount is updated in place: an unmount is refused while any system process holds the volume.
diskutil mount "$dev" > /dev/null
root=$(diskutil info "$dev" | sed -n 's/^ *Mount Point: *//p')
if [ -z "$root" ]; then
    echo "the installed disk's Data volume $dev has no mount point" >&2
    exit 1
fi
mount -u -o owners,nodev,nosuid,nobrowse "/dev/$dev" "$root"
if mount | grep -F " on $root " | grep -q noowners; then
    echo "the installed disk's Data volume at $root still ignores ownership" >&2
    exit 1
fi

node=$root/private/var/db/dslocal/nodes/Default
account=$node/users/$user.plist
if [ -e "$account" ]; then
    echo "the installed disk already has an account $user" >&2
    exit 1
fi

# The password data: that of a temporary account of this guest, given the password and removed again.
password=$(head -n 1 "$d/password")
if [ -z "$password" ]; then
    echo "the build password is empty" >&2
    exit 1
fi
temporary=devvm-edit-$$
dscl . -create "/Users/$temporary"
dscl . -passwd "/Users/$temporary" "$password"
plutil -extract ShadowHashData xml1 -o "$d/shadow.plist" "/var/db/dslocal/nodes/Default/users/$temporary.plist"
dscl . -delete "/Users/$temporary"

uuid=$(uuidgen)
plutil -create xml1 "$account"
for pair in name="$user" realname="$user" uid=501 gid=20 home="/Users/$user" shell=/bin/zsh generateduid="$uuid" \
    "authentication_authority=;ShadowHash;HASHLIST:<SALTED-SHA512-PBKDF2,SRP-RFC5054-4096-SHA512-PBKDF2>"; do
    key=${pair%%=*}
    value=${pair#*=}
    plutil -insert "$key" -array "$account"
    plutil -insert "$key" -string "$value" -append "$account"
done
shadow=$(sed -n '/<array>/,/<\/array>/p' "$d/shadow.plist")
plutil -insert ShadowHashData -xml "$shadow" "$account"
chown root:wheel "$account"
chmod 600 "$account"
plutil -lint "$account" > /dev/null

for group in admin com.apple.access_ssh; do
    members=$node/groups/$group.plist
    # The member lists exist in a group only once it has a member.
    plutil -insert users -array "$members" 2> /dev/null || true
    plutil -insert users -string "$user" -append "$members"
    plutil -insert groupmembers -array "$members" 2> /dev/null || true
    plutil -insert groupmembers -string "$uuid" -append "$members"
    plutil -lint "$members" > /dev/null
done

mkdir -p "$root/Users/$user"
chown 501:20 "$root/Users/$user"
chmod 750 "$root/Users/$user"
touch "$root/private/var/db/.AppleSetupDone"

mkdir -p "$root/private/var/db/com.apple.xpc.launchd"
overrides=$root/private/var/db/com.apple.xpc.launchd/disabled.plist
if [ ! -e "$overrides" ]; then
    plutil -create xml1 "$overrides"
fi
# The dots are escaped: plutil reads a plain one as a step into a nested dictionary.
plutil -replace 'com\.openssh\.sshd' -bool false "$overrides"
chown root:wheel "$overrides"
chmod 644 "$overrides"
plutil -lint "$overrides" > /dev/null

printf '/dev/%s on %s\n' "$dev" "$root" > "$d/edited"
