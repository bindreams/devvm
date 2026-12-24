//! What devvm makes of the file a helper leaves, written by the helper's own protocol.

use std::path::Path;

use devvm_vz_helper::protocol::{Event, NsError, VZ_ERROR_DOMAIN, VZ_VM_LIMIT_EXCEEDED};

use super::{ending_file, forget, read, take};
use crate::ErrorKind;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};

fn failed_with(code: i64, text: &str) -> Event {
    Event::Error {
        message: text.to_owned(),
        errors: vec![NsError {
            domain: VZ_ERROR_DOMAIN.to_owned(),
            code,
            text: text.to_owned(),
        }],
    }
}

fn unexpected_stop() -> Event {
    failed_with(1, "The virtual machine stopped unexpectedly.")
}

const WELL: &str = "it ended well";
const NOT_KNOWN: &str = "not known";

#[skuld::test]
fn a_helper_ended_as_its_file_says(#[fixture(unicode_home)] home: &Path) {
    let whole = unexpected_stop().to_line();
    let limit = failed_with(VZ_VM_LIMIT_EXCEEDED, "Too many.").to_line();
    // What the file holds, how the helper ended, and what the warning says of a file that does not tell.
    let cases = [
        ("the guest shut down", Some(Event::Stopped.to_line()), WELL, None),
        ("the install finished", Some(Event::Installed.to_line()), WELL, None),
        (
            "the VM failed",
            Some(whole.clone()),
            "io: the VM ended with an error: the VZ helper failed: The virtual machine stopped unexpectedly. \
                 [VZErrorDomain 1]; see https://github.com/bindreams/devvm#macos-guests",
            None,
        ),
        (
            "the VM was one too many",
            Some(limit),
            "unavailable: the VM ended with an error: macOS allows two running macOS VMs; stop one of them (Too many. \
                 [VZErrorDomain 6])",
            None,
        ),
        ("no file", None, NOT_KNOWN, None),
        (
            "an empty file",
            Some(String::new()),
            NOT_KNOWN,
            Some("a line that is not an event"),
        ),
        (
            "a cut line",
            Some(whole[..whole.len() / 2].to_owned()),
            NOT_KNOWN,
            Some("a line that is not an event"),
        ),
        (
            "no last event",
            Some(Event::Running.to_line()),
            NOT_KNOWN,
            Some(r#"{"event":"running"} is no last event"#),
        ),
    ];
    let file = ending_file(&home.join("serial.log"));
    assert_eq!(file.parent(), Some(home));
    for (what, text, expected, warned) in cases {
        match text {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => assert!(!file.exists()),
        }
        let progress = MemoryProgress::default();

        let ended = read(&file, &progress);

        let ended = match ended {
            Some(Ok(())) => WELL.to_owned(),
            Some(Err(error)) => error.to_string(),
            None => NOT_KNOWN.to_owned(),
        };
        assert_eq!(ended, expected, "{what}");
        match (warned, &progress.warnings()[..]) {
            (None, []) => {}
            (Some(why), [warning]) => {
                assert!(warning.contains(&file.display().to_string()), "{what}: {warning}");
                assert!(warning.contains(why), "{what}: {warning}");
            }
            (_, warnings) => panic!("{what}: {warnings:?}"),
        }
        if file.exists() {
            std::fs::remove_file(&file).unwrap();
        }
    }
}

/// A directory in the file's place cannot be read or deleted as a file on any host.
#[skuld::test]
fn a_file_that_cannot_be_read_says_nothing_and_is_warned_of(#[fixture(unicode_home)] home: &Path) {
    let file = ending_file(&home.join("serial.log"));
    std::fs::create_dir(&file).unwrap();
    let progress = MemoryProgress::default();

    let ended = read(&file, &progress);

    assert!(ended.is_none(), "{ended:?}");
    let [warning] = &progress.warnings()[..] else {
        panic!("{:?}", progress.warnings());
    };
    assert!(
        warning.starts_with(&format!("cannot read {}: ", file.display())),
        "{warning}"
    );
}

#[skuld::test]
fn a_taken_ending_is_told_once(#[fixture(unicode_home)] home: &Path) {
    let file = ending_file(&home.join("serial.log"));
    std::fs::write(&file, unexpected_stop().to_line()).unwrap();
    let progress = MemoryProgress::default();

    let first = take(&file, &progress);
    let second = take(&file, &progress);

    assert!(matches!(first, Some(Err(_))), "{first:?}");
    assert!(second.is_none(), "{second:?}");
    assert_eq!(progress.warnings(), Vec::<String>::new());
}

/// The person can still look at the file that the warning names. A launch forgets it.
#[skuld::test]
fn a_taken_file_that_does_not_say_how_the_vm_ended_stays(#[fixture(unicode_home)] home: &Path) {
    let file = ending_file(&home.join("serial.log"));
    for text in ["", "no event", &Event::Running.to_line()] {
        std::fs::write(&file, text).unwrap();
        let progress = MemoryProgress::default();

        let ended = take(&file, &progress);

        assert!(ended.is_none(), "{text:?}: {ended:?}");
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some(text));
        assert_eq!(progress.warnings().len(), 1, "{text:?}: {:?}", progress.warnings());
    }
}

/// A directory in the file's place cannot be read. An attempt to delete it as a file would be a second warning.
#[skuld::test]
fn a_taken_file_that_cannot_be_read_is_not_deleted(#[fixture(unicode_home)] home: &Path) {
    let file = ending_file(&home.join("serial.log"));
    std::fs::create_dir(&file).unwrap();
    let progress = MemoryProgress::default();

    let ended = take(&file, &progress);

    assert!(ended.is_none(), "{ended:?}");
    let [warning] = &progress.warnings()[..] else {
        panic!("{:?}", progress.warnings());
    };
    assert!(warning.starts_with("cannot read "), "{warning}");
}

#[skuld::test]
fn a_forgotten_file_is_gone_and_one_that_cannot_be_deleted_is_an_error(#[fixture(unicode_home)] home: &Path) {
    let file = ending_file(&home.join("serial.log"));
    forget(&file).expect("no file to forget");
    std::fs::write(&file, unexpected_stop().to_line()).unwrap();

    forget(&file).unwrap();

    assert!(!file.exists());
    std::fs::create_dir(&file).unwrap();
    let error = forget(&file).expect_err("a directory is not deleted as a file");
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains(&file.display().to_string()), "{error}");
}
