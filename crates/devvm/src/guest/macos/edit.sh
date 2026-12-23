#!/bin/sh
# Edits a freshly installed macOS 26 or older, plugged in over USB, so that it boots past Setup Assistant with Remote
# Login on and the account $2 (uid 501, an administrator allowed to log in over SSH), whose password is the first line
# of $1/password and whose home is filled. Run as root in a macOS 27 guest, which also makes the account's password data.
# The edited volume and its mount point go to $1/edited as `mount` lists them, for the build's check after its flush.
# An edit that succeeds leaves neither the password nor its hash in the guest; a failed one is discarded with its build
# directory.
set -eu

d=$1
trap 'rm -f "$d/password" "$d/shadow.plist"' EXIT
user=$2

# Prints where the installed disk's volume $1 is mounted.
mount_point() {
    point=$(diskutil info "$1" | sed -n 's/^ *Mount Point: *//p')
    if [ -z "$point" ]; then
        echo "the installed disk's volume $1 has no mount point" >&2
        exit 1
    fi
    printf '%s\n' "$point"
}

# The installed system's Data volume appears once Disk Arbitration has probed the plugged-in disk; 300 s bound the wait
# for that event in the guest.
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
root=$(mount_point "$dev")
mount -u -o owners,nodev,nosuid,nobrowse "/dev/$dev" "$root"
mounted=$(mount | grep -F "/dev/$dev on $root (" || true)
case $mounted in
"")
    echo "mount does not list the installed disk's Data volume /dev/$dev at $root" >&2
    exit 1
    ;;
*noowners*)
    echo "the installed disk's Data volume at $root still ignores ownership" >&2
    exit 1
    ;;
esac

node=$root/private/var/db/dslocal/nodes/Default
account=$node/users/$user.plist
if [ -e "$account" ]; then
    echo "the installed disk already has an account $user" >&2
    exit 1
fi

# The password data: that of a temporary account of this guest, given the password. The account has the installed one's
# UUID, so that `chmod`, which takes only names, can write entries for the installed account under its name. It is
# removed once the home is protected.
password=$(head -n 1 "$d/password")
if [ -z "$password" ]; then
    echo "the build password is empty" >&2
    exit 1
fi
uuid=$(uuidgen)
temporary=devvm-edit-$$
dscl . -create "/Users/$temporary"
dscl . -create "/Users/$temporary" GeneratedUID "$uuid"
# Without a user ID and a group, chmod does not find the account.
ids=$(dscl . -list /Users UniqueID)
free=$(printf '%s\n' "$ids" | awk '$2 > max { max = $2 } END { print max + 1 }')
dscl . -create "/Users/$temporary" UniqueID "$free"
dscl . -create "/Users/$temporary" PrimaryGroupID 20
dscl . -passwd "/Users/$temporary" "$password"
plutil -extract ShadowHashData xml1 -o "$d/shadow.plist" "/var/db/dslocal/nodes/Default/users/$temporary.plist"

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

# The home as macOS makes it for a new account, from the installed system's own user template and with the modes, the
# access control lists and the flag that macOS 27's provisioning sets and the template lacks. A path that this release's
# template does not have is left out. That system has not booted yet, so none of its programs writes to the home or
# protects folders of it from root.
home=$root/Users/$user
templates="$root/Library/User Template"
mkdir -p "$home"
for template in Non_localized English.lproj; do
    if [ ! -d "$templates/$template" ]; then
        echo "the installed system has no user template at $templates/$template" >&2
        exit 1
    fi
    ditto "$templates/$template" "$home"
done
chown -R 501:20 "$home"
chmod 750 "$home"
find "$home" -mindepth 1 -type d -exec chmod 700 {} +
find "$home" -type f ! -name .localized -exec chmod 600 {} +
if [ -d "$home/Public" ]; then
    chmod 755 "$home/Public"
fi
if [ -f "$home/.CFUserTextEncoding" ]; then
    chmod 400 "$home/.CFUserTextEncoding"
fi
for kept in "$home" "$home/Desktop" "$home/Documents" "$home/Downloads" "$home/Library" \
    "$home/Library/Compositions" "$home/Library/Favorites" "$home/Library/FontCollections" \
    "$home/Library/Input Methods" "$home/Library/Preferences" "$home/Music" "$home/Pictures" "$home/Public" \
    "$home/Public/Drop Box"; do
    if [ -d "$kept" ]; then
        chmod +a "group:everyone deny delete" "$kept"
    fi
done
if [ -d "$home/Public/Drop Box" ]; then
    chmod 733 "$home/Public/Drop Box"
    rights=list,add_file,search,delete,add_subdirectory,delete_child,readattr,writeattr,readextattr,writeextattr
    rights=$rights,readsecurity,writesecurity,chown,file_inherit,directory_inherit
    chmod +a "$temporary allow $rights" "$home/Public/Drop Box"
fi
dscl . -delete "/Users/$temporary"
if [ -d "$home/Library" ]; then
    chflags hidden "$home/Library"
fi

# Full Disk Access for programs run over SSH, as macOS 27 gives it when its provisioning turns Remote Login on: without
# it macOS keeps them, root's too, out of the home's protected folders. The privacy database does not exist before the
# first boot. Its layout differs by release, so it is made with the statements that the installed system's own tccd has
# for a new one.
container=${dev%s*}
system_dev=$(diskutil apfs list "$container" | awk '$NF == "(System)" {print $(NF - 1)}')
if [ -z "$system_dev" ]; then
    echo "the installed disk's container $container has no System volume:" >&2
    diskutil apfs list "$container" >&2
    exit 1
fi
diskutil mount readOnly "$system_dev" > /dev/null
system=$(mount_point "$system_dev")
tccd=$system/System/Library/PrivateFrameworks/TCC.framework/Support/tccd
# A universal binary has the statements once per architecture. The sets without active_policy upgrade older databases.
statements=$(LC_ALL=C grep -a -o 'CREATE TABLE IF NOT EXISTS admin [[:print:]]* active_policy [[:print:]]*' "$tccd" \
    | sort -u)
if [ "$(printf '%s' "$statements" | grep -c '')" -ne 1 ]; then
    echo "the installed system's $tccd does not hold exactly one set of statements that make its privacy database" >&2
    exit 1
fi
privacy_dir="$root/Library/Application Support/com.apple.TCC"
if [ ! -d "$privacy_dir" ]; then
    mkdir -p "$privacy_dir"
    chown root:wheel "$privacy_dir"
    chmod 755 "$privacy_dir"
fi
privacy=$privacy_dir/TCC.db
# The values of macOS 27.2.1's own row. The csreq is the compiled requirement `identifier
# "com.apple.sshd-keygen-wrapper" and anchor apple`.
csreq=fade0c000000003c0000000100000006000000020000001d
csreq=${csreq}636f6d2e6170706c652e737368642d6b657967656e2d7772617070657200000000000003
sqlite3 -bail "$privacy" "$statements" "INSERT INTO access (service, client, client_type, auth_value, auth_reason,
    auth_version, csreq, indirect_object_identifier_type, flags) VALUES ('kTCCServiceSystemPolicyAllFiles',
    '/usr/libexec/sshd-keygen-wrapper', 1, 2, 4, 1, X'$csreq', 0, 0)"
chown root:wheel "$privacy"
chmod 644 "$privacy"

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
