//! What needs files or programs that only Unix has: a `copy` step's extraction command, wrapped as the guest wraps it and
//! run by a real `sh` with a real `tar`, and a recipe parent that is a FIFO.

use std::io::Write;
use std::path::Path;
use std::process::ExitStatus;

use super::build_tests::fixture;
use crate::guest::GuestOs;
use crate::guest::linux::LinuxGuest;
use crate::host::symlink_metadata_if_present;
use crate::recipe::Recipe;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::unix_files::make_fifo;
use crate::{BuildOptions, StartOptions};

/// A destination that does not exist yet and that a shell would split, expand or run if the command quoted it badly.
const DESTINATION: &str = "sp ace;semi &amp 'quote' \"double\" $(dollar) `tick` *star";

/// Runs the extraction of `archive` into `destination` as the guest would: the string the guest's wrapping makes of
/// the command, handed to `sh -c` as sshd hands it to the account's shell.
fn extract(destination: &Path, archive: &Path) -> ExitStatus {
    let command = LinuxGuest
        .extract_command(destination.to_str().unwrap(), archive.to_str().unwrap())
        .unwrap();
    std::process::Command::new("sh")
        .args(["-c", &LinuxGuest.wrap(&command).unwrap()])
        .status()
        .unwrap()
}

#[skuld::test]
fn extracting_a_good_archive_makes_the_destination_fills_it_and_removes_the_archive(
    #[fixture(unicode_home)] home: &Path,
) {
    let archive = home.join("devvm-copy-x.tar");
    let mut builder = tar::Builder::new(std::fs::File::create(&archive).unwrap());
    for (name, content) in [("a.txt", "tracked"), ("dir/b.txt", "also tracked")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        builder.append_data(&mut header, name, content.as_bytes()).unwrap();
    }
    builder.finish().unwrap();
    drop(builder);
    let destination = home.join(DESTINATION);

    let status = extract(&destination, &archive);

    assert!(status.success(), "{status}");
    assert_eq!(std::fs::read_to_string(destination.join("a.txt")).unwrap(), "tracked");
    assert_eq!(
        std::fs::read_to_string(destination.join("dir/b.txt")).unwrap(),
        "also tracked"
    );
    assert!(
        symlink_metadata_if_present(&archive).unwrap().is_none(),
        "the archive is left"
    );
}

#[skuld::test]
fn extracting_a_corrupt_archive_removes_it_and_fails(#[fixture(unicode_home)] home: &Path) {
    let archive = home.join("devvm-copy-x.tar");
    std::fs::write(&archive, vec![b'x'; 2048]).unwrap();

    let status = extract(&home.join(DESTINATION), &archive);

    assert!(!status.success(), "the status of tar is lost: {status}");
    assert!(
        symlink_metadata_if_present(&archive).unwrap().is_none(),
        "a failed extraction leaves the archive"
    );
}

/// The parent is a FIFO that gives its text to one reader; by then its path holds a parent that cannot be built here.
#[skuld::test]
fn a_build_to_start_reads_a_parent_recipe_once(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let parent = home.join("base.devvm.yaml");
    make_fifo(&parent);
    let writer = {
        let parent = parent.clone();
        std::thread::spawn(move || {
            // Returns once a reader has the FIFO open, so every later open of the path finds the replacement.
            let mut pipe = std::fs::OpenOptions::new().write(true).open(&parent).unwrap();
            let replacement = parent.with_extension("replacement");
            std::fs::write(&replacement, "from: macos-27\nsteps: []\n").unwrap();
            std::fs::rename(&replacement, &parent).unwrap();
            pipe.write_all(b"from: ubuntu-24.04\nsteps: []\n").unwrap();
        })
    };
    let recipe = Recipe::parse("from: base.devvm.yaml\nsteps: []\n", &home.join("top.devvm.yaml")).unwrap();

    fx.engine
        .build_to_start(&recipe, &BuildOptions::default(), &StartOptions::default())
        .expect("the parent's one reading is a Linux guest");
    writer.join().unwrap();
}
