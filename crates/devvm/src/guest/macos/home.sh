#!/bin/sh
# Fills the home of the account $1 as macOS does for a new account: from the user template of the release and of the
# system's language, with the account's ownership and the modes that macOS 27's provisioning sets. Run as root in a guest
# of macOS 26 or older, whose account the build wrote onto the disk.
set -eu

user=$1
home=/Users/$user
templates="/System/Library/User Template"

# Foundation picks the language: the template names mix codes with old names ("en_GB", "Japanese"), and a system whose
# language nobody chose has no list of languages. The first name offered is what no match falls back to.
language=$(osascript -l JavaScript - "$templates" <<'JXA'
function run([templates]) {
    ObjC.import("Foundation");
    const files = ObjC.deepUnwrap($.NSFileManager.defaultManager.contentsOfDirectoryAtPathError(templates, null));
    const names = files.filter((name) => name.endsWith(".lproj")).map((name) => name.slice(0, -".lproj".length));
    const settings = $.NSDictionary.dictionaryWithContentsOfFile("/Library/Preferences/.GlobalPreferences.plist");
    const wanted = settings.isNil() ? undefined : ObjC.deepUnwrap(settings.objectForKey("AppleLanguages"));
    const best = $.NSBundle.preferredLocalizationsFromArrayForPreferences(["English", ...names], wanted || ["en"]);
    return ObjC.unwrap(best.objectAtIndex(0));
}
JXA
)

# The account's own programs write to the live home meanwhile, so it is not walked: the tree is made complete in a
# directory that only root can open, and then copied in.
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
filled=$stage/home
mkdir "$filled"
for template in Non_localized "$language.lproj"; do
    ditto "$templates/$template" "$filled"
done
chown -R "$user:staff" "$filled"
find "$filled" -mindepth 1 -type d -exec chmod 700 {} +
find "$filled" -type f ! -name .localized -exec chmod 600 {} +
chmod 755 "$filled/Public"
chmod 733 "$filled/Public/Drop Box"
ditto "$filled" "$home"

# ditto leaves a folder that was there with its owner and mode, so those are set by name, a parent before its children.
folders=$stage/folders
(cd "$filled" && find . -mindepth 1 -type d -exec stat -f '%Lp %N' {} +) > "$folders"
while IFS=' ' read -r mode folder; do
    chown "$user:staff" "$home/$folder"
    chmod "$mode" "$home/$folder"
done < "$folders"
