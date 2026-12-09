//! The permission bits a copy carries, where the host is a Unix one.

use std::path::Path;

use super::{Env, MTIME, guest_side, mtime, scripted_server, set_mtime, tree};
use crate::GuestKind;
use crate::access::sftp::copy;
use crate::access::sftp::plan::{self, plan_tests::items};
use crate::test_groups::{Group, openssh_sftp};
use crate::test_support::file_mode;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::name_folding::measured_one_name;
use crate::test_support::root::refuse_root;

/// The process umask is `mask` while this lives; the old one comes back when it is dropped. The umask belongs to the
/// process, so a test that sets one is `serial`.
struct Umask(libc::mode_t);

impl Umask {
    #[allow(clippy::unnecessary_cast, reason = "`mode_t` is `u32` on Linux and `u16` on macOS")]
    fn set(mask: u32) -> Umask {
        // SAFETY: `umask` cannot fail.
        Umask(unsafe { libc::umask(mask as libc::mode_t) })
    }
}

impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: as in `set`.
        unsafe { libc::umask(self.0) };
    }
}

/// The third takes the owner's write bit, which the copy gives back to a directory it made while it fills it; the last
/// takes only the owner's read bit, which filling does not need.
const UMASKS: [u32; 4] = [0o022, 0o077, 0o222, 0o400];

/// A tree and the bits of each entry, the root (`""`) first and a directory before what is in it: a private directory
/// with a private file, and entries others can read, one of them setuid.
const TREE: [(&str, u32); 6] = [
    ("", 0o750),
    ("private", 0o700),
    ("private/secret", 0o600),
    ("public", 0o755),
    ("public/notes.txt", 0o644),
    ("public/run", 0o4755),
];

/// A tree whose directories their owner cannot write, the root first.
const READ_ONLY: [(&str, u32); 4] = [("", 0o555), ("f", 0o444), ("sub", 0o500), ("sub/g", 0o400)];

/// The bits that `entries` should land with under `umask`: their own, without setuid, setgid and sticky.
fn landed(entries: &[(&str, u32)], umask: u32) -> Vec<(String, Option<u32>)> {
    entries
        .iter()
        .map(|(rel, mode)| (rel.to_string(), Some(mode & 0o777 & !umask)))
        .collect()
}

/// The bits of `entries` as `mode` reads them, each by its relative path.
fn read(entries: &[(&str, u32)], mode: impl Fn(&str) -> Option<u32>) -> Vec<(String, Option<u32>)> {
    entries.iter().map(|(rel, _)| (rel.to_string(), mode(rel))).collect()
}

/// `rel` below the root `root`, `/`-separated.
fn below(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        root.to_owned()
    } else {
        format!("{root}/{rel}")
    }
}

/// Makes `entries` below the host directory `root` and gives them their bits, what is in a directory before it.
fn host_tree(root: &Path, entries: &[(&str, u32)]) {
    for (rel, _) in entries {
        let path = root.join(rel);
        if is_dir(entries, rel) {
            std::fs::create_dir_all(&path).unwrap();
        } else {
            std::fs::write(&path, rel.as_bytes()).unwrap();
        }
    }
    for (rel, mode) in entries.iter().rev() {
        file_mode::set_mode(&root.join(rel), *mode);
    }
}

/// Makes `entries` below the guest directory `root` and gives them their bits, what is in a directory before it.
fn guest_tree(env: &Env, root: &str, entries: &[(&str, u32)]) {
    std::fs::create_dir_all(env.at(root)).unwrap();
    for (rel, _) in entries {
        let path = env.at(&below(root, rel));
        if is_dir(entries, rel) {
            std::fs::create_dir_all(&path).unwrap();
        } else {
            std::fs::write(&path, rel.as_bytes()).unwrap();
        }
    }
    for (rel, mode) in entries.iter().rev() {
        env.set_guest_mode(&below(root, rel), *mode);
    }
}

/// Whether `rel` is a directory of `entries`: the root, or an entry that holds another.
fn is_dir(entries: &[(&str, u32)], rel: &str) -> bool {
    rel.is_empty() || entries.iter().any(|(other, _)| other.starts_with(&format!("{rel}/")))
}

/// Gives every directory of `entries` below the host directory `root` back to its owner, so the test's home can be
/// removed.
fn writable(root: &Path, entries: &[(&str, u32)]) {
    for (rel, _) in entries.iter().filter(|(rel, _)| is_dir(entries, rel)) {
        file_mode::set_mode(&root.join(rel), 0o755);
    }
}

/// Gives every directory below `root`, and `root`, back to its owner, wherever the copy got to: a test that may fail
/// partway cannot list what it made.
fn open_up(root: &Path) {
    if std::fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir()) {
        file_mode::set_mode(root, 0o755);
        for entry in std::fs::read_dir(root).unwrap() {
            open_up(&entry.unwrap().path());
        }
    }
}

/// A home of its own for each umask a test tries.
fn home_for(home: &Path, umask: u32) -> std::path::PathBuf {
    let home = home.join(format!("umask-{umask:03o}"));
    std::fs::create_dir(&home).unwrap();
    home
}

#[skuld::test]
fn a_tree_and_a_file_go_into_the_guest_with_their_bits_less_its_umask(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(openssh_sftp)] _group: &Group,
) {
    for umask in UMASKS {
        let env = Env::with_server(&home_for(home, umask), true, |options| options.sftp_umask = Some(umask));
        let src = env.local.join("tree");
        host_tree(&src, &TREE);
        let copied = env.copy_in(&src, "/tree");
        let got = copied
            .is_ok()
            .then(|| read(&TREE, |rel| env.guest_mode(&below("/tree", rel))));
        writable(&env.at("/tree"), &TREE);
        copied.unwrap();
        assert_eq!(got, Some(landed(&TREE, umask)), "umask {umask:03o}");
        // A file copied over another takes the bits of the source, not those of the file it replaces.
        env.guest_file("secret", b"old");
        env.set_guest_mode("/secret", 0o644);
        env.copy_in(&src.join("private").join("secret"), "/secret").unwrap();
        assert_eq!(env.guest_mode("/secret"), Some(0o600 & !umask), "umask {umask:03o}");
    }
}

#[skuld::test(serial)]
fn a_tree_and_a_file_come_out_of_the_guest_with_their_bits_less_the_host_umask(#[fixture(unicode_home)] home: &Path) {
    for umask in UMASKS {
        let env = Env::new(&home_for(home, umask));
        guest_tree(&env, "/tree", &TREE);
        let over = env.host_file("secret", b"old");
        file_mode::set_mode(&over, 0o644);
        let dest = env.local.join("tree");
        let copied = {
            let _umask = Umask::set(umask);
            env.copy_out("/tree", &dest)
                .and_then(|()| env.copy_out("/tree/private/secret", &over))
        };
        let got = copied
            .is_ok()
            .then(|| read(&TREE, |rel| file_mode::mode(&dest.join(rel))));
        writable(&dest, &TREE);
        copied.unwrap();
        assert_eq!(got, Some(landed(&TREE, umask)), "umask {umask:03o}");
        assert_eq!(file_mode::mode(&over), Some(0o600 & !umask), "umask {umask:03o}");
    }
}

/// A directory its owner cannot write is writable while the copy fills it, and has its own bits, less the umask, once
/// it is filled. The copy never changes a directory that was there, so a second copy of the tree fails at the first
/// one it would write in.
#[skuld::test]
fn a_directory_its_owner_cannot_write_is_filled_and_then_keeps_its_bits_in_the_guest(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(openssh_sftp)] _group: &Group,
) {
    refuse_root("directory modes do not bind root");
    let umask = 0o077;
    let env = Env::with_server(home, true, |options| options.sftp_umask = Some(umask));
    let src = env.local.join("ro");
    host_tree(&src, &READ_ONLY);
    let copied = env.copy_in(&src, "/ro");
    let got = copied
        .is_ok()
        .then(|| read(&READ_ONLY, |rel| env.guest_mode(&below("/ro", rel))));
    let again = env.copy_in(&src, "/ro");
    writable(&src, &READ_ONLY);
    writable(&env.at("/ro"), &READ_ONLY);
    copied.unwrap();
    assert_eq!(got, Some(landed(&READ_ONLY, umask)));
    let error = again.unwrap_err();
    let said = "the guest directory /ro is not writable to you";
    assert!(error.message().contains(said), "{error}");
}

#[skuld::test(serial)]
fn a_directory_its_owner_cannot_write_is_filled_and_then_keeps_its_bits_on_the_host(
    #[fixture(unicode_home)] home: &Path,
) {
    refuse_root("directory modes do not bind root");
    let umask = 0o077;
    let env = Env::new(home);
    guest_tree(&env, "/ro", &READ_ONLY);
    let dest = env.local.join("ro");
    let (copied, again) = {
        let _umask = Umask::set(umask);
        (env.copy_out("/ro", &dest), env.copy_out("/ro", &dest))
    };
    let got = copied
        .is_ok()
        .then(|| read(&READ_ONLY, |rel| file_mode::mode(&dest.join(rel))));
    writable(&env.at("/ro"), &READ_ONLY);
    writable(&dest, &READ_ONLY);
    copied.unwrap();
    assert_eq!(got, Some(landed(&READ_ONLY, umask)));
    let error = again.unwrap_err();
    let said = format!("the host directory {} is not writable to you", dest.display());
    assert!(error.message().contains(&said), "{error}");
}

/// The copy never changes the mode of a host directory that was there: a file or a directory it cannot make in one
/// fails it, naming the directory.
#[skuld::test]
fn a_copy_into_a_host_directory_not_writable_to_you_fails_naming_it(#[fixture(unicode_home)] home: &Path) {
    refuse_root("directory modes do not bind root");
    let env = Env::new(home);
    env.guest_file("f", b"f");
    env.guest_file("d/a.txt", b"a");
    let ro = env.local.join("ro");
    std::fs::create_dir(&ro).unwrap();
    file_mode::set_mode(&ro, 0o555);
    let results = ["f", "d"].map(|name| (ro.join(name), env.copy_out(&format!("/{name}"), &ro.join(name))));
    file_mode::set_mode(&ro, 0o755);
    for (dest, result) in results {
        let error = result.unwrap_err();
        let said = format!(
            "the host directory ro (a part of {}) is not writable to you",
            dest.display()
        );
        assert!(error.message().starts_with(&said), "{error}");
    }
    assert!(tree(&ro).is_empty());
}

/// A merge into a host directory that already holds each of the names as an entry of its own writes nothing beside them:
/// it needs no right to, and a listing shows the directory tells the names apart.
#[skuld::test]
fn copy_into_host_directories_already_there_needs_no_right_to_write_beside_them(#[fixture(unicode_home)] home: &Path) {
    refuse_root("directory modes do not bind root");
    let env = Env::new(home);
    env.guest_file("t/i/a", b"a");
    env.guest_file("t/\u{131}/b", b"b");
    let ro = env.local.join("ro");
    for name in ["i", "\u{131}"] {
        std::fs::create_dir_all(ro.join(name)).unwrap();
    }
    file_mode::set_mode(&ro, 0o555);

    let copied = env.copy_out("/t", &ro);
    file_mode::set_mode(&ro, 0o755);

    copied.unwrap();
    assert_eq!(tree(&ro), ["i/", "i/a", "\u{131}/", "\u{131}/b"]);
}

/// A directory the copy makes on the host is opened to change its mode where it needs a change: to add the owner's write
/// bit the umask took while it is filled, or to take one the source lacks after. A umask that takes the owner's read bit
/// prevents the open: the copy fails naming it.
#[skuld::test(serial)]
fn a_host_umask_that_takes_the_owner_read_bit_fails_a_copy_of_a_directory_that_needs_a_change_naming_it(
    #[fixture(unicode_home)] home: &Path,
) {
    refuse_root("directory modes do not bind root");
    // (the umask, the source directory's bits)
    for (umask, source) in [(0o600, 0o755), (0o400, 0o500)] {
        let env = Env::new(&home_for(home, umask));
        let entries = [("", source), ("a.txt", 0o644)];
        guest_tree(&env, "/d", &entries);
        let dest = env.local.join("d");
        let copied = {
            let _umask = Umask::set(umask);
            env.copy_out("/d", &dest)
        };
        file_mode::set_mode(&dest, 0o755);
        writable(&env.at("/d"), &entries);
        let error = copied.unwrap_err();
        let said = format!("the directory {}: its owner cannot read it", dest.display());
        assert!(error.message().contains(&said), "umask {umask:03o}: {error}");
    }
}

/// A guest whose server cannot change a mode without following a symlink leaves a directory the copy made with the
/// owner bits it was filled with, and says so for each; the rest are the source's, less the umask.
#[skuld::test(requires = [scripted_server])]
fn a_guest_without_lsetstat_keeps_the_owner_bits_a_directory_was_filled_with(#[fixture(unicode_home)] home: &Path) {
    let env = Env::with(home, |options| {
        options.no_lsetstat = true;
        options.sftp_umask = Some(0o022);
    });
    let src = env.local.join("ro");
    host_tree(&src, &READ_ONLY);
    let copied = env.copy_in(&src, "/ro");
    writable(&src, &READ_ONLY);
    copied.unwrap();
    assert_eq!(
        read(&READ_ONLY, |rel| env.guest_mode(&below("/ro", rel))),
        [
            ("".to_owned(), Some(0o755)),
            ("f".to_owned(), Some(0o444)),
            ("sub".to_owned(), Some(0o700)),
            ("sub/g".to_owned(), Some(0o400))
        ]
    );
    let warnings = env.progress.warnings();
    for dir in ["/ro:", "/ro/sub:"] {
        let named: Vec<&String> = warnings
            .iter()
            .filter(|line| line.contains(&format!("the guest directory {dir}")))
            .collect();
        assert_eq!(named.len(), 1, "{dir} {warnings:?}");
        assert!(named[0].contains("lsetstat@openssh.com"), "{dir} {warnings:?}");
    }
}

/// A tree whose last file, `b/f`, cannot be read, and whose directory `a`, which its owner cannot write, the copy fills
/// before it: the walk lists `a` and `b`, then what is in each.
const FAILS_LAST: [(&str, u32); 5] = [("", 0o755), ("a", 0o500), ("a/x", 0o644), ("b", 0o755), ("b/f", 0o000)];

/// A copy that fails partway still gives the directories it made their own bits.
#[skuld::test]
fn a_copy_into_the_guest_that_fails_partway_still_gives_the_directories_it_made_their_bits(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(openssh_sftp)] _group: &Group,
) {
    refuse_root("file modes do not bind root");
    let env = Env::with_server(home, true, |options| options.sftp_umask = Some(0o022));
    let src = env.local.join("t");
    host_tree(&src, &FAILS_LAST);
    set_mtime(&src.join("a"), MTIME);
    let copied = env.copy_in(&src, "/t");
    let got = env.guest_mode("/t/a");
    writable(&src, &FAILS_LAST);
    writable(&env.at("/t"), &FAILS_LAST);
    let error = copied.unwrap_err();
    assert!(error.message().contains("cannot read"), "{error}");
    assert_eq!(got, Some(0o500));
    // A time is set only on a copy that is complete.
    assert_ne!(mtime(&env.at("/t/a")), MTIME);
}

#[skuld::test(serial)]
fn a_copy_out_of_the_guest_that_fails_partway_still_gives_the_directories_it_made_their_bits(
    #[fixture(unicode_home)] home: &Path,
) {
    refuse_root("file modes do not bind root");
    let env = Env::new(home);
    guest_tree(&env, "/t", &FAILS_LAST);
    // The scripted server only records guest modes, and reads as this process: chmod the real file too.
    file_mode::set_mode(&env.at("/t/b/f"), 0o000);
    set_mtime(&env.at("/t/a"), MTIME);
    let dest = env.local.join("t");
    let copied = {
        let _umask = Umask::set(0o022);
        env.copy_out("/t", &dest)
    };
    let got = file_mode::mode(&dest.join("a"));
    writable(&dest, &FAILS_LAST);
    writable(&env.at("/t"), &FAILS_LAST);
    let error = copied.unwrap_err();
    assert!(error.message().contains("/t/b/f"), "{error}");
    assert_eq!(got, Some(0o500));
    assert_ne!(mtime(&dest.join("a")), MTIME);
}

/// A Windows guest keeps no permission bits: what it shows for a file says only whether it is executable.
#[skuld::test(serial)]
fn entries_of_a_windows_guest_come_out_with_the_fixed_bits(#[fixture(unicode_home)] home: &Path) {
    let mut env = Env::new(home);
    env.guest = env.os(GuestKind::Windows);
    let entries = [("", 0o700), ("secret", 0o600), ("tool.exe", 0o700)];
    guest_tree(&env, "/w", &entries);
    let dest = env.local.join("w");
    {
        let _umask = Umask::set(0o022);
        env.copy_out("/w", &dest).unwrap();
    }
    assert_eq!(
        read(&entries, |rel| file_mode::mode(&dest.join(rel))),
        [
            ("".to_owned(), Some(0o755)),
            ("secret".to_owned(), Some(0o644)),
            ("tool.exe".to_owned(), Some(0o755))
        ]
    );
}

/// A Windows guest keeps no permission bits: a directory its owner cannot write is made as the guest makes one by
/// default, and its mode is never changed.
#[skuld::test]
fn a_directory_its_owner_cannot_write_goes_to_a_windows_guest_with_the_guest_default(
    #[fixture(unicode_home)] home: &Path,
) {
    let mut env = Env::with(home, |options| options.sftp_umask = Some(0o022));
    env.guest = env.os(GuestKind::Windows);
    let entries = [("", 0o500), ("f", 0o644)];
    let src = env.local.join("ro");
    host_tree(&src, &entries);
    let copied = env.copy_in(&src, "/ro");
    writable(&src, &entries);
    copied.unwrap();
    assert_eq!(env.guest_mode("/ro"), Some(0o755));
}

/// A tree whose directories differ in mode from [`EXISTING`]'s.
const SOURCE: [(&str, u32); 3] = [("", 0o755), ("sub", 0o755), ("sub/f", 0o644)];
/// The directories a copy of [`SOURCE`] goes into, there before it.
const EXISTING: [(&str, u32); 3] = [("", 0o700), ("sub", 0o775), ("sub/f", 0o644)];

/// The modes of the directories of [`EXISTING`] as `mode` reads them.
fn existing_dir_modes(mode: impl Fn(&str) -> Option<u32>) -> [Option<u32>; 2] {
    ["", "sub"].map(mode)
}

#[skuld::test]
fn directories_already_in_the_guest_keep_their_own_modes(#[fixture(unicode_home)] home: &Path) {
    let env = Env::new(home);
    let src = env.local.join("t");
    host_tree(&src, &SOURCE);
    guest_tree(&env, "/t", &EXISTING);
    env.copy_in(&src, "/t").unwrap();
    assert_eq!(
        existing_dir_modes(|rel| env.guest_mode(&below("/t", rel))),
        [Some(0o700), Some(0o775)]
    );
}

#[skuld::test]
fn directories_already_on_the_host_keep_their_own_modes(#[fixture(unicode_home)] home: &Path) {
    let env = Env::new(home);
    guest_tree(&env, "/t", &SOURCE);
    let dest = env.local.join("t");
    host_tree(&dest, &EXISTING);
    env.copy_out("/t", &dest).unwrap();
    assert_eq!(
        existing_dir_modes(|rel| file_mode::mode(&dest.join(rel))),
        [Some(0o700), Some(0o775)]
    );
}

/// A tree with a directory its owner cannot search, `p`, that holds a directory whose mode is changed too.
const UNSEARCHABLE: [(&str, u32); 4] = [("", 0o755), ("p", 0o600), ("p/q", 0o500), ("p/q/f", 0o644)];

/// The copy finishes a directory after what is in it: once `p` has its own bits, the copy could not reach `p/q`. The
/// scripted server only records guest modes, so the source can be walked.
#[skuld::test(serial, requires = [scripted_server])]
fn a_directory_its_owner_cannot_search_gets_its_bits_after_what_is_in_it(#[fixture(unicode_home)] home: &Path) {
    refuse_root("directory modes do not bind root");
    let env = Env::new(home);
    guest_tree(&env, "/t", &UNSEARCHABLE);
    let dest = env.local.join("t");
    let copied = {
        let _umask = Umask::set(0o022);
        env.copy_out("/t", &dest)
    };
    let got = copied.is_ok().then(|| {
        let p = file_mode::mode(&dest.join("p"));
        file_mode::set_mode(&dest.join("p"), 0o755);
        (p, file_mode::mode(&dest.join("p/q")))
    });
    open_up(&dest);
    copied.unwrap();
    assert_eq!(got, Some((Some(0o600), Some(0o500))));
}

/// A tree the copy makes `a`, `b`, `c` and `d` of, then fails in at `b/f`, which cannot be read.
const FAILS_IN_B: [(&str, u32); 8] = [
    ("", 0o755),
    ("a", 0o500),
    ("a/x", 0o644),
    ("b", 0o500),
    ("b/f", 0o000),
    ("c", 0o500),
    ("c/y", 0o644),
    ("d", 0o500),
];

/// A copy that fails, and whose directories then fail to get their modes as well, says its own failure and the first
/// of those, names every other in a line, and still gives the rest their bits. The directories are finished in the
/// reverse of the order they were made: `d`, `c`, `b`, `a`.
#[skuld::test(requires = [scripted_server])]
fn a_failed_copy_whose_directories_fail_too_says_both_and_still_finishes_the_rest(
    #[fixture(unicode_home)] home: &Path,
) {
    refuse_root("file modes do not bind root");
    let env = Env::with(home, |options| options.sftp_umask = Some(0o022));
    for dir in ["/t/a", "/t/c"] {
        env.rig.sshd.refuse_lsetstat(dir);
    }
    let src = env.local.join("t");
    host_tree(&src, &FAILS_IN_B);
    let copied = env.copy_in(&src, "/t");
    writable(&src, &FAILS_IN_B);
    let error = copied.unwrap_err();
    let text = error.message();
    assert!(text.contains("cannot read"), "{error}");
    assert!(
        text.contains("finishing the directories it filled failed as well"),
        "{error}"
    );
    assert!(text.contains("the guest directory /t/c:"), "{error}");
    assert!(!text.contains("/t/a:"), "{error}");
    let warnings = env.progress.warnings();
    let named: Vec<&String> = warnings
        .iter()
        .filter(|line| line.contains("the guest directory /t/a:"))
        .collect();
    assert_eq!(named.len(), 1, "{warnings:?}");
    assert!(named[0].contains("Permission denied"), "{warnings:?}");
    assert_eq!(
        ["/t/b", "/t/d"].map(|dir| env.guest_mode(dir)),
        [Some(0o500), Some(0o500)]
    );
}

/// The paths of a copy to `dest` whose modes a test reads: its missing parents `parents`, `dest`, and `rest` below it.
fn made(parents: &[&str], dest: &str, rest: &[&str]) -> Vec<String> {
    let mut paths: Vec<String> = parents.iter().map(|path| path.to_string()).collect();
    paths.push(dest.to_owned());
    paths.extend(rest.iter().map(|rel| below(dest, rel)));
    paths
}

/// What the paths of [`made`] land with under `umask`: a missing parent gets the default mode, with the owner's write
/// and search bits added where the umask took them, as `mkdir -p` gives them; the rest get `own` less the umask.
fn made_modes(parents: usize, own: &[u32], umask: u32) -> Vec<Option<u32>> {
    let parent = (0o777 & !umask) | 0o300;
    std::iter::repeat_n(Some(parent), parents)
        .chain(own.iter().map(|mode| Some(mode & !umask)))
        .collect()
}

/// A private tree with a file in it.
const PRIVATE: [(&str, u32); 2] = [("", 0o700), ("f", 0o600)];

/// The paths a copy of [`PRIVATE`] to `new1/new2/tree`, and of its file to `new3/new4/f`, reads the modes of.
fn private_copies() -> [Vec<String>; 2] {
    [
        made(&["/new1", "/new1/new2"], "/new1/new2/tree", &["f"]),
        made(&["/new3", "/new3/new4"], "/new3/new4/f", &[]),
    ]
}

/// What [`private_copies`] land with under `umask`.
fn private_modes(umask: u32) -> [Vec<Option<u32>>; 2] {
    [made_modes(2, &[0o700, 0o600], umask), made_modes(2, &[0o600], umask)]
}

/// The third umask takes the owner's write bit: a parent the copy made could not be filled without it.
#[skuld::test]
fn missing_parents_in_the_guest_get_the_default_mode_with_the_owner_write_and_search_bits(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(openssh_sftp)] _group: &Group,
) {
    for umask in [0o022, 0o077, 0o222] {
        let env = Env::with_server(&home_for(home, umask), true, |options| options.sftp_umask = Some(umask));
        let src = env.local.join("tree");
        host_tree(&src, &PRIVATE);
        let copied = env
            .copy_in(&src, "/new1/new2/tree")
            .and_then(|()| env.copy_in(&src.join("f"), "/new3/new4/f"));
        let got = copied
            .is_ok()
            .then(|| private_copies().map(|paths| paths.iter().map(|path| env.guest_mode(path)).collect::<Vec<_>>()));
        open_up(&env.at("/new1"));
        open_up(&env.at("/new3"));
        copied.unwrap();
        assert_eq!(got, Some(private_modes(umask)), "umask {umask:03o}");
    }
}

#[skuld::test(serial)]
fn missing_parents_on_the_host_get_the_default_mode_with_the_owner_write_and_search_bits(
    #[fixture(unicode_home)] home: &Path,
) {
    for umask in [0o022, 0o077, 0o222] {
        let env = Env::new(&home_for(home, umask));
        guest_tree(&env, "/tree", &PRIVATE);
        let at = |path: &str| env.local.join(path.trim_start_matches('/'));
        let copied = {
            let _umask = Umask::set(umask);
            env.copy_out("/tree", &at("/new1/new2/tree"))
                .and_then(|()| env.copy_out("/tree/f", &at("/new3/new4/f")))
        };
        let got = copied.is_ok().then(|| {
            private_copies().map(|paths| paths.iter().map(|path| file_mode::mode(&at(path))).collect::<Vec<_>>())
        });
        open_up(&at("/new1"));
        open_up(&at("/new3"));
        copied.unwrap();
        assert_eq!(got, Some(private_modes(umask)), "umask {umask:03o}");
    }
}

/// A guest directory the user may write in but not list is asked about every set.
#[skuld::test]
fn a_guest_directory_that_cannot_be_listed_answers_which_names_it_takes_for_one(#[fixture(unicode_home)] home: &Path) {
    refuse_root("directory modes do not bind root");
    let env = Env::new(home);
    let want = measured_one_name(env.root(), "README", "Readme").then_some("README");
    std::fs::create_dir(env.at("/drop")).unwrap();
    // To its owner, what `0733` is to everyone else.
    file_mode::set_mode(&env.at("/drop"), 0o333);
    let entries = items(&["README", "Readme"]);
    let sets = plan::twins(&entries);

    let found = copy::taken_for_one(&guest_side(&env), &env.g("/drop"), &sets.iter().collect::<Vec<_>>());
    file_mode::set_mode(&env.at("/drop"), 0o755);

    assert_eq!(found.unwrap().map(|pair| pair[0][0].as_str()), want);
    assert_eq!(tree(env.root()), ["drop/"], "the probe is gone");
}
