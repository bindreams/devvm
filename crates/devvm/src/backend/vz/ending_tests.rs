//! What devvm makes of the file a helper leaves, written by the helper's own protocol.

use std::path::Path;

use devvm_vz_helper::protocol::{Event, NsError};

use super::{ending_file, forget, read};
use crate::ErrorKind;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};

fn unexpected_stop() -> Event {
    let text = "The virtual machine stopped unexpectedly.".to_owned();
    Event::Error {
        message: text.clone(),
        errors: vec![NsError {
            domain: "VZErrorDomain".to_owned(),
            code: 1,
            text,
        }],
    }
}

const WELL: &str = "it ended well";
const NOT_KNOWN: &str = "not known";

#[skuld::test]
fn a_helper_ended_as_its_file_says(#[fixture(unicode_home)] home: &Path) {
    let whole = unexpected_stop().to_line();
    let cases = [
        ("the guest shut down", Some(Event::Stopped.to_line()), WELL),
        ("the install finished", Some(Event::Installed.to_line()), WELL),
        (
            "the VM failed",
            Some(whole.clone()),
            "io: the VM ended with an error: the VZ helper failed: The virtual machine stopped unexpectedly. \
                 [VZErrorDomain 1]; see https://github.com/bindreams/devvm#macos-guests",
        ),
        ("no file", None, NOT_KNOWN),
        ("an empty file", Some(String::new()), NOT_KNOWN),
        ("a cut line", Some(whole[..whole.len() / 2].to_owned()), NOT_KNOWN),
        ("no last event", Some(Event::Running.to_line()), NOT_KNOWN),
    ];
    let file = ending_file(&home.join("serial.log"));
    assert_eq!(file.parent(), Some(home));
    for (what, text, expected) in cases {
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
        assert_eq!(progress.warnings(), Vec::<String>::new(), "{what}");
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
