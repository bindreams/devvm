use super::{
    Beyond, Conflict, Item, Kind, Mode, ModeChange, Place, Present, Rules, Source, Twins, after_filling, base_name,
    check_destination, check_listing, check_names, normalize_user, parent_of, place, time_notes, twins, twins_refusal,
    while_filling,
};
use std::collections::HashSet;

use crate::guest::Guests;
use crate::guest::fake::FakeGuests;
use crate::host::names::{self, NameFolding};
use crate::{ErrorKind, GuestKind};

#[skuld::test]
fn where_a_source_lands_depends_only_on_the_source_the_slash_and_the_destination() {
    use Beyond::{Dir as ToDir, NotDir};
    use Place::{At, Inside, Root};
    use Present::{Dir, File, Link, Nothing};
    // (source, slash, destination, result)
    type Row = (Source<()>, bool, Present, Result<Place<()>, Conflict>);
    let table: &[Row] = &[
        // A directory becomes the destination, whatever is there, and never nests.
        (Source::Dir(()), false, Nothing, Ok(Root(()))),
        (Source::Dir(()), true, Nothing, Ok(Root(()))),
        (Source::Dir(()), false, Dir, Ok(Root(()))),
        (Source::Dir(()), true, Dir, Ok(Root(()))),
        (Source::Dir(()), false, File, Err(Conflict::DirOntoNonDir)),
        (Source::Dir(()), true, File, Err(Conflict::DirOntoNonDir)),
        // A destination that is a link counts as what it leads to: a directory is followed, with or without a slash,
        // and anything else is a file.
        (Source::Dir(()), false, Link(ToDir), Ok(Root(()))),
        (Source::Dir(()), true, Link(ToDir), Ok(Root(()))),
        (Source::Dir(()), false, Link(NotDir), Err(Conflict::DirOntoNonDir)),
        (Source::Dir(()), true, Link(NotDir), Err(Conflict::DirOntoNonDir)),
        // An entry goes inside a directory, and is the destination otherwise.
        (Source::Entry, false, Dir, Ok(Inside)),
        (Source::Entry, true, Dir, Ok(Inside)),
        (Source::Entry, false, Link(ToDir), Ok(Inside)),
        (Source::Entry, true, Link(ToDir), Ok(Inside)),
        (Source::Entry, false, Nothing, Ok(At)),
        (Source::Entry, true, Nothing, Ok(Inside)),
        (Source::Entry, false, File, Ok(At)),
        (Source::Entry, true, File, Err(Conflict::SlashOnNonDir)),
        (Source::Entry, false, Link(NotDir), Ok(At)),
        (Source::Entry, true, Link(NotDir), Err(Conflict::SlashOnNonDir)),
    ];
    for (source, slash, dest, want) in table {
        assert_eq!(place(*source, *slash, *dest), *want, "{source:?} {slash} {dest:?}");
    }
}

fn items(paths: &[&str]) -> Vec<Item> {
    paths
        .iter()
        .map(|path| Item {
            rel: path.split('/').map(str::to_owned).collect(),
            kind: Kind::Dir {
                mode: Mode::FIXED_DIR,
                mtime: None,
            },
        })
        .collect()
}

#[skuld::test]
fn a_target_refuses_the_names_it_cannot_store() {
    let rules = Rules {
        from: "host",
        to: "the guest",
        problem: &names::windows_problem,
        times: "",
    };
    check_names(&items(&["a", "a/b", "c.txt"]), &rules).unwrap();
    let paths = ["ok", "ok/a?b"];
    let error = check_names(&items(&paths), &rules).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("\"a?b\""), "{error}");
    assert!(error.message().contains("the guest"), "{error}");
    // The contract rules these out, so they are not checked.
    check_names(&items(&["Readme", "README", "con", "x."]), &rules).unwrap();
    let posix = Rules {
        from: "guest",
        to: "this host",
        problem: &names::posix_problem,
        times: "",
    };
    check_names(&items(&["Readme", "README", "con", "a?b"]), &posix).unwrap();
}

/// A look-up that fails for a name below one the target cannot store (Windows: `out\a:b\y` is not a path) must not hide
/// the refusal of the name above it; a look-up that fails below a name that exists is a real failure.
#[skuld::test]
fn a_failed_look_up_below_a_name_the_target_cannot_store_still_names_that_name() {
    let rules = Rules {
        from: "guest",
        to: "this host",
        problem: &names::windows_problem,
        times: "",
    };
    let chain = |names: &[&str]| {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| (Some((*name).to_owned()), names[..=i].join("/")))
            .collect::<Vec<_>>()
    };
    let invalid = || crate::Error::new(ErrorKind::Io, "cannot inspect: invalid name");
    // Only `y` fails to be looked up, as the target cannot read a path through `a:b`; nothing exists.
    let error = check_destination(
        &chain(&["out", "a:b", "y"]),
        &rules,
        &mut |path: &String| {
            if path.ends_with("/y") {
                Err(invalid())
            } else {
                Ok(Present::Nothing)
            }
        },
        &|path: &String| path.clone(),
    )
    .unwrap_err();
    assert!(error.message().contains("\"a:b\""), "{error}");
    assert!(error.message().contains("cannot be created"), "{error}");
    // `out` exists and nothing in the chain is a bad name: the failure to look `y` up is the error.
    let error = check_destination(
        &chain(&["out", "ok", "y"]),
        &rules,
        &mut |path: &String| match path.as_str() {
            "out" => Ok(Present::Dir),
            "out/ok/y" => Err(invalid()),
            _ => Ok(Present::Nothing),
        },
        &|path: &String| path.clone(),
    )
    .unwrap_err();
    assert!(error.message().contains("invalid name"), "{error}");
    // A file in the way is why the names below it cannot be looked up, and what is told.
    let error = check_destination(
        &chain(&["out", "a", "b"]),
        &rules,
        &mut |path: &String| match path.as_str() {
            "out" => Ok(Present::File),
            _ => Err(invalid()),
        },
        &|path: &String| format!("<{path}>"),
    )
    .unwrap_err();
    assert!(
        error.message().contains("<out> exists and is not a directory"),
        "{error}"
    );
}

/// A destination below what is not a directory is refused before the copy starts, whatever the look below it found:
/// nothing there or a failed look. What the destination itself is decides nothing here.
#[skuld::test]
fn a_destination_below_what_is_not_a_directory_is_refused() {
    use Present::{Dir, File, Link, Nothing};
    let rules = Rules {
        from: "guest",
        to: "this host",
        problem: &|_| None,
        times: "",
    };
    let chain: Vec<_> = (0..3).map(|i| (Some(format!("n{i}")), i)).collect();
    let failed = || Err(crate::Error::new(ErrorKind::Io, "cannot inspect"));
    // (what each part of the destination is from the outermost, `None` for a failed look; whether it is refused)
    type Row = ([Option<Present>; 3], bool);
    let table: &[Row] = &[
        ([Some(File), Some(Nothing), Some(Nothing)], true),
        ([Some(Dir), Some(File), Some(Nothing)], true),
        ([Some(Link(Beyond::NotDir)), Some(Nothing), Some(Nothing)], true),
        ([Some(File), None, None], true),
        ([Some(Dir), Some(Link(Beyond::Dir)), Some(Nothing)], false),
        ([Some(Dir), Some(Dir), Some(File)], false),
        ([Some(Dir), Some(Dir), Some(Link(Beyond::NotDir))], false),
        ([Some(Dir), Some(Nothing), Some(Nothing)], false),
    ];
    for (found, refused) in table {
        let result = check_destination(
            &chain,
            &rules,
            &mut |i: &usize| found[*i].map_or_else(failed, Ok),
            &|i: &usize| format!("<{i}>"),
        );
        match (result, refused) {
            (Err(error), true) => assert!(
                error.message().contains("exists and is not a directory"),
                "{found:?}: {error}"
            ),
            (Ok(()), false) => {}
            (result, _) => panic!("{found:?}: {result:?}"),
        }
    }
}

/// No real file system lists a name twice, so the fake server cannot be made to; the check is tested directly.
#[skuld::test]
fn a_listing_that_names_one_entry_twice_is_refused() {
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    check_listing("/t", &names(&["a", "b", "c"])).unwrap();
    let error = check_listing("/t", &names(&["a", "b", "b", "c"])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("\"b\" twice"), "{error}");
}

#[skuld::test]
fn guest_path_pieces() {
    assert_eq!(parent_of("/a/b"), "/a");
    assert_eq!(parent_of("/a/b/"), "/a");
    assert_eq!(parent_of("/a"), "/");
    assert_eq!(parent_of("/"), "/");
    assert_eq!(parent_of("a"), ".");
    assert_eq!(base_name("/a/b/"), Some("b"));
    assert_eq!(base_name("/"), None);
}

#[skuld::test]
fn a_clash_is_looked_for_only_below_what_the_copy_does_not_create() {
    use Beyond::Dir as ToDir;
    use Present::{Dir, File, Link, Nothing};
    let rules = Rules {
        from: "host",
        to: "the guest",
        problem: &|_| None,
        times: "",
    };
    let file = |path: &str| Item {
        rel: path.split('/').map(str::to_owned).collect(),
        kind: Kind::File {
            mode: Mode::fixed_file(false),
            mtime: None,
            size: 0,
        },
    };
    let dir = |path: &str| items(&[path]).pop().unwrap();
    // `d` is a directory, `d/f` a file; what the destination holds at each path, and which paths are looked up.
    let tree = [dir("d"), file("d/f")];
    // (root starts empty, what is at `d`, what is at `d/f`, paths looked up, directories the copy creates or None for
    // an error). The root is the empty path.
    #[allow(clippy::type_complexity)]
    let table: &[(bool, Present, Present, &[&str], Option<&[&str]>)] = &[
        (true, Dir, Dir, &[], Some(&["", "d"])),
        (false, Nothing, Dir, &["d"], Some(&["d"])),
        (false, Link(ToDir), Dir, &["d"], Some(&["d"])),
        (false, Dir, Nothing, &["d", "d/f"], Some(&[])),
        (false, Dir, Link(ToDir), &["d", "d/f"], Some(&[])),
        (false, Dir, Dir, &["d", "d/f"], None),
        (false, File, Nothing, &["d"], None),
    ];
    for (root_fresh, at_d, at_f, looked_up, creates) in table {
        let mut asked = Vec::new();
        let result = super::check_clashes(
            &tree,
            *root_fresh,
            &rules,
            &mut |rel| {
                asked.push(rel.join("/"));
                Ok(if rel.len() == 1 { *at_d } else { *at_f })
            },
            &|rel| (rel.join("/"), format!("/dest/{}", rel.join("/"))),
        );
        assert_eq!(asked, *looked_up, "{root_fresh} {at_d:?} {at_f:?}");
        match creates {
            None => assert!(result.is_err(), "{root_fresh} {at_d:?} {at_f:?}: {result:?}"),
            Some(creates) => {
                let want: HashSet<String> = creates.iter().map(|path| (*path).to_owned()).collect();
                let got: HashSet<String> = result.unwrap().iter().map(|rel| rel.join("/")).collect();
                assert_eq!(got, want, "{root_fresh} {at_d:?} {at_f:?}");
            }
        }
    }
}

#[skuld::test]
fn the_root_of_a_merged_tree_is_fresh_only_when_missing() {
    use Beyond::{Dir as ToDir, NotDir};
    use Present::{Dir, File, Link, Nothing};
    for (present, fresh) in [
        (Nothing, true),
        (Dir, false),
        (Link(ToDir), false),
        (Link(NotDir), false),
        (File, false),
    ] {
        assert_eq!(super::root_is_fresh(present), fresh, "{present:?}");
    }
}

#[skuld::test]
fn a_guest_destination_is_resolved_by_name() {
    let linux = FakeGuests.os(GuestKind::Linux).unwrap();
    for (given, want) in [
        ("/h/new/.", "/h/new"),
        ("/h/a/../b", "/h/b"),
        ("/h/a/b/../../c", "/h/c"),
        ("/h/./x//y", "/h/x/y"),
        ("/h/a/..", "/h"),
        ("/..", "/"),
        ("/a/../..", "/"),
        ("/", "/"),
        ("new/.", "new"),
        ("a/../b", "b"),
        ("a/..", "."),
        (".", "."),
        ("..", ".."),
        ("../a", "../a"),
        ("a/../../b", "../b"),
        ("/.hidden/..x", "/.hidden/..x"),
    ] {
        assert_eq!(normalize_user(given, &*linux).unwrap(), want, "{given}");
    }
}

/// A root stays a root and a `..` above it stays at it, whatever the guest calls a root.
#[skuld::test]
fn a_guest_root_stays_a_root_and_dotdot_does_not_go_above_it() {
    let linux = FakeGuests.os(GuestKind::Linux).unwrap();
    let windows = FakeGuests.os(GuestKind::Windows).unwrap();
    let on_drive = FakeGuests.os_on_drive(GuestKind::Linux, "Z:");
    type Cases<'a> = &'a [(&'a str, &'a str)];
    let table: &[(&dyn crate::guest::GuestOs, Cases)] = &[
        (
            &*on_drive,
            &[
                ("Z:/", "Z:/"),
                ("Z:", "Z:/"),
                ("Z://", "Z:/"),
                ("Z:/..", "Z:/"),
                ("Z:/a/../..", "Z:/"),
                ("Z:/a/../b", "Z:/b"),
                ("Z:/a/.", "Z:/a"),
                ("Z:/./a//b", "Z:/a/b"),
                ("/a/..", "/"),
            ],
        ),
        (
            &*windows,
            &[
                ("C:/", "C:/"),
                ("c:/../x", "c:/x"),
                ("C:", "C:/"),
                ("C:/a/b/../../..", "C:/"),
                ("//server/share/x", "//server/share/x"),
                ("//server/share", "//server/share/"),
                ("//server/share/", "//server/share/"),
                ("//server/share/..", "//server/share/"),
                ("//server/share/x/../../y", "//server/share/y"),
                ("//server//share/x", "//server/share/x"),
                ("/a/..", "/"),
                ("a/../b", "b"),
            ],
        ),
        // On a guest with no drives, `Z:` is a name and a leading `//` is one `/`.
        (
            &*linux,
            &[
                ("Z:/..", "."),
                ("Z:/a/..", "Z:"),
                ("//server/share/x", "/server/share/x"),
                ("//", "/"),
                ("/..", "/"),
            ],
        ),
    ];
    for (guest, cases) in table {
        for (given, want) in *cases {
            assert_eq!(normalize_user(given, *guest).unwrap(), *want, "{given}");
        }
    }
}

/// `C:a` is relative to the current directory of drive `C:`, which no path of ours names: it is refused, naming it,
/// instead of becoming a path on another drive or none. On a guest with no drives it is a plain name.
#[skuld::test]
fn a_drive_relative_windows_path_is_refused_naming_it() {
    let linux = FakeGuests.os(GuestKind::Linux).unwrap();
    let windows = FakeGuests.os(GuestKind::Windows).unwrap();
    for given in ["C:a/..", "C:a", "c:..", "D:a/b/../c"] {
        let error = normalize_user(given, &*windows).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{given}: {error}");
        assert!(error.message().contains(given), "{given}: {error}");
        assert!(normalize_user(given, &*linux).is_ok(), "{given}");
    }
    for given in ["C:", "C:/", "C:/a"] {
        assert!(normalize_user(given, &*windows).is_ok(), "{given}");
    }
}

#[skuld::test]
fn a_time_that_is_not_kept_is_named_only_for_what_the_copy_sets() {
    let rules = Rules {
        from: "host",
        to: "the guest",
        problem: &|_| None,
        times: "1970 to 2106",
    };
    let file = |path: &str, mtime| Item {
        rel: path.split('/').map(str::to_owned).collect(),
        kind: Kind::File {
            mode: Mode::fixed_file(false),
            mtime,
            size: 0,
        },
    };
    let dir = |path: &str, mtime| Item {
        rel: path.split('/').map(str::to_owned).collect(),
        kind: Kind::Dir {
            mode: Mode::FIXED_DIR,
            mtime,
        },
    };
    let top = Kind::Dir {
        mode: Mode::FIXED_DIR,
        mtime: None,
    };
    let tree = [
        dir("made", None),
        dir("kept", None),
        dir("set", Some(5)),
        file("made/lost.txt", None),
        file("made/fine.txt", Some(5)),
    ];
    let path = |rel: &[String]| format!("/src/{}", rel.join("/"));
    let notes = |created: &[&[&str]]| {
        let created: HashSet<Vec<String>> = created
            .iter()
            .map(|rel| rel.iter().map(|part| (*part).to_owned()).collect())
            .collect();
        time_notes(&rules, &top, &tree, &created, &path).join(
            "
",
        )
    };
    // A directory the copy does not create keeps its own time, so nothing is said about it; a file is always written.
    let said = notes(&[&["made"]]);
    assert!(said.contains("of /src/made is not kept"), "{said}");
    assert!(said.contains("of /src/made/lost.txt is not kept"), "{said}");
    assert!(!said.contains("/src/kept"), "{said}");
    assert!(!said.contains("/src/set"), "{said}");
    assert!(!said.contains("/src/made/fine.txt"), "{said}");
    assert!(!said.contains("of /src/ is not kept"), "the root is not made: {said}");
    assert!(said.contains("outside 1970 to 2106"), "{said}");
    // The root is the empty path.
    let said = notes(&[&[]]);
    assert!(said.contains("of /src/ is not kept"), "{said}");
}

#[skuld::test]
fn a_mode_carries_the_rwx_bits_and_nothing_else() {
    // (Unix mode as a side shows it, the bits carried)
    for (shown, carried) in [
        (0o100600, 0o600),
        (0o040700, 0o700),
        (0o104755, 0o755),
        (0o042775, 0o775),
        (0o041777, 0o777),
    ] {
        assert_eq!(Mode::of(shown).bits(), carried, "{shown:o}");
    }
}

/// A directory the copy made is filled with its owner's bits added where it lacks write or search, and ends with what the
/// umask left of its source's bits.
#[skuld::test]
fn a_made_directory_ends_with_its_source_bits_less_the_umask() {
    // (the source's bits; the mode the directory was made with; the mode while it is filled; the mode after, when it
    // differs)
    for (source, had, filling, after) in [
        // Made with the source's bits and the owner's added, less the umask.
        (0o755, 0o755, 0o755, None),
        (0o700, 0o700, 0o700, None),
        (0o555, 0o755, 0o755, Some(0o555)),
        (0o555, 0o700, 0o700, Some(0o500)),
        (0o500, 0o700, 0o700, Some(0o500)),
        (0o000, 0o700, 0o700, Some(0o000)),
        (0o355, 0o711, 0o711, Some(0o311)),
        // A umask that takes the owner's write or search bit: the owner's bits are added while it is filled.
        (0o755, 0o555, 0o755, Some(0o555)),
        (0o700, 0o500, 0o700, Some(0o500)),
        (0o755, 0o455, 0o755, Some(0o455)),
        (0o755, 0o155, 0o755, Some(0o155)),
        // Filling needs no read bit: a umask that takes only that leaves the directory as it was made.
        (0o755, 0o355, 0o355, None),
        (0o700, 0o300, 0o300, None),
        (0o500, 0o300, 0o300, Some(0o100)),
        // A setgid bit the directory got from its parent stays.
        (0o755, 0o2755, 0o2755, None),
        (0o500, 0o2700, 0o2700, Some(0o2500)),
        // The file type is not a mode bit.
        (0o755, 0o040755, 0o755, None),
    ] {
        assert_eq!(while_filling(had), filling, "{source:o} had {had:o}");
        assert_eq!(after_filling(Mode::of(source), had), after, "{source:o} had {had:o}");
    }
}

/// A missing parent keeps the mode it was made with, with the owner's write and search bits where the umask took them,
/// as `mkdir -p` gives them: not the owner's read bit.
#[skuld::test]
fn a_made_parent_gets_the_owner_write_and_search_bits_the_umask_took() {
    // (the mode the parent was made with; the mode it keeps)
    for (had, kept) in [
        (0o755, 0o755),
        (0o700, 0o700),
        (0o555, 0o755),
        (0o455, 0o755),
        (0o155, 0o355),
        (0o055, 0o355),
        (0o355, 0o355),
        (0o2555, 0o2755),
        (0o040555, 0o755),
    ] {
        assert_eq!(ModeChange::ForParent.apply(had), kept, "had {had:o}");
    }
}

// Names a directory takes for one =====================================================================================

/// `twins` of `paths`, as the directory and the entries of each set, `/`-joined.
fn twins_of(paths: &[&str]) -> Vec<(String, Vec<String>)> {
    twins(&items(paths))
        .into_iter()
        .map(|Twins { dir, entries }| (dir.join("/"), entries.iter().map(|entry| entry.join("/")).collect()))
        .collect()
}

/// The entries of the one set of twins of `paths` that a directory ignoring what `folding` says takes for one name.
fn one_name_of(paths: &[&str], folding: NameFolding) -> Option<Vec<String>> {
    let items = items(paths);
    let sets = twins(&items);
    assert_eq!(sets.len(), 1, "{paths:?}");
    sets[0]
        .one_name_in(folding)
        .map(|entries| entries.iter().map(|entry| entry.join("/")).collect())
}

#[skuld::test]
fn names_of_one_directory_that_differ_only_in_case_are_twins() {
    let found = twins_of(&["README", "Readme", "readme.md", "src", "src/a"]);
    assert_eq!(found, [(String::new(), vec!["README".to_owned(), "Readme".to_owned()])]);
}

#[skuld::test]
fn names_of_one_directory_that_differ_only_in_normalization_are_twins() {
    let found = twins_of(&["caf\u{e9}", "cafe\u{301}", "cafe"]);
    assert_eq!(
        found,
        [(String::new(), vec!["caf\u{e9}".to_owned(), "cafe\u{301}".to_owned()])]
    );
}

#[skuld::test]
fn names_in_two_directories_are_never_twins() {
    assert!(twins_of(&["a", "a/x", "b", "b/X"]).is_empty());
}

#[skuld::test]
fn every_set_of_twins_is_found_in_walk_order_with_all_its_names() {
    let found = twins_of(&["d", "d/x", "d/X", "e", "E", "d/Y", "d/y", "ε", "Ε"]);
    let want = [
        ("d", vec!["d/x", "d/X"]),
        ("", vec!["e", "E"]),
        ("d", vec!["d/Y", "d/y"]),
        ("", vec!["ε", "Ε"]),
    ];
    let want: Vec<(String, Vec<String>)> = want
        .iter()
        .map(|(dir, entries)| ((*dir).to_owned(), entries.iter().map(|e| (*e).to_owned()).collect()))
        .collect();
    assert_eq!(found, want);
    let three = twins_of(&["ab", "AB", "aB"]);
    assert_eq!(three[0].1, ["ab", "AB", "aB"]);
}

/// A directory that tells case apart but not normalization (case-sensitive APFS) takes only the normalization twins
/// for one; one that ignores case alone (NTFS) only the case twins.
#[skuld::test]
fn twins_are_one_name_only_in_a_directory_that_ignores_what_sets_them_apart() {
    let paths = ["CAF\u{c9}", "caf\u{e9}", "cafe\u{301}"];
    assert_eq!(
        one_name_of(&paths, NameFolding::CASE),
        Some(vec!["CAF\u{c9}".to_owned(), "caf\u{e9}".to_owned()])
    );
    assert_eq!(
        one_name_of(&paths, NameFolding::NORMALIZATION),
        Some(vec!["caf\u{e9}".to_owned(), "cafe\u{301}".to_owned()])
    );
    assert_eq!(one_name_of(&paths, NameFolding::ALL).unwrap().len(), 3);
    assert_eq!(one_name_of(&paths, NameFolding::NONE), None);
    assert_eq!(one_name_of(&["README", "Readme"], NameFolding::NORMALIZATION), None);
}

#[skuld::test]
fn the_twins_refusal_names_every_source_path_the_destination_directory_and_what_it_ignores() {
    let rules = Rules {
        from: "guest",
        to: "this host",
        problem: &names::posix_problem,
        times: "",
    };
    let two = twins_refusal(
        &rules,
        &["/s/README".to_owned(), "/s/Readme".to_owned()],
        r"C:\out",
        NameFolding::CASE,
    );
    assert_eq!(two.kind(), ErrorKind::Io);
    assert_eq!(
        two.message(),
        r"cannot copy the guest paths /s/README and /s/Readme to this host: C:\out takes their names for one, as it ignores case"
    );
    let three = twins_refusal(
        &rules,
        &["/a".to_owned(), "/A".to_owned(), "/aB".to_owned()],
        "/out",
        NameFolding::ALL,
    );
    assert_eq!(
        three.message(),
        "cannot copy the guest paths /a, /A and /aB to this host: /out takes their names for one, as it ignores case \
         and Unicode normalization"
    );
}
