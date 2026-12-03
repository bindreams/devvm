//! The permission bits a copy carries, where the host is a Windows one.

use std::path::Path;

use super::Env;
use crate::test_support::file_security::{Security, set_protected_dacl};
use crate::test_support::fixtures::unicode_home;

/// `AceFlags` of an entry that came from the parent.
const INHERITED_ACE: u8 = 0x10;

/// A Windows host keeps no permission bits and shows no execute bit: a directory goes to the guest with 0755, a file
/// with 0644.
#[skuld::test]
fn entries_of_a_windows_host_go_into_the_guest_with_the_fixed_bits(#[fixture(unicode_home)] home: &Path) {
    let env = Env::new(home);
    env.host_file("w/notes.txt", b"n");
    env.host_file("w/tool.exe", b"t");
    env.copy_in(&env.local.join("w"), "/w").unwrap();
    env.copy_in(&env.local.join("w").join("notes.txt"), "/single.txt")
        .unwrap();
    assert_eq!(
        ["/w", "/w/notes.txt", "/w/tool.exe", "/single.txt"].map(|path| env.guest_mode(path)),
        [Some(0o755), Some(0o644), Some(0o644), Some(0o644)]
    );
}

/// A file or a directory copied to a Windows host has the ACL its directory hands down, whatever bits it had in the
/// guest.
#[skuld::test]
fn entries_copied_to_a_windows_host_take_the_acl_their_directory_hands_down(#[fixture(unicode_home)] home: &Path) {
    let env = Env::new(home);
    env.guest_file("p/secret", b"s");
    env.set_guest_mode("/p/secret", 0o600);
    env.set_guest_mode("/p", 0o700);
    let out = env.local.join("out");
    std::fs::create_dir(&out).unwrap();
    // The owner may do anything, everyone may read; both entries pass on to files and directories.
    set_protected_dacl(&out, "D:P(A;OICI;FA;;;OW)(A;OICI;FR;;;WD)");
    env.copy_out("/p", &out.join("p")).unwrap();
    env.copy_out("/p/secret", &out.join("secret")).unwrap();
    for path in [out.join("p"), out.join("p").join("secret"), out.join("secret")] {
        let security = Security::of(&path);
        assert!(!security.dacl_is_protected(), "{}", path.display());
        let mut entries: Vec<(String, bool)> = security
            .allowed()
            .into_iter()
            .map(|entry| (entry.sid, entry.flags & INHERITED_ACE != 0))
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            [("S-1-1-0".to_owned(), true), ("S-1-3-4".to_owned(), true)],
            "{}",
            path.display()
        );
    }
}
