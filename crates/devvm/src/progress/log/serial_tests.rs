use std::path::{Path, PathBuf};

use super::keep_serial_log;
use crate::store::layers::SystemClock;
use crate::test_support::fixtures::unicode_home;
use crate::{Error, ErrorKind};

/// `error` through `keep_serial_log` for the log `serial`, kept in `logs`; the warnings it told are in `warned`.
fn kept(logs: &Path, serial: &Path, error: Error, warned: &mut Vec<String>) -> Error {
    keep_serial_log(
        logs,
        &SystemClock,
        serial,
        &mut None,
        &mut |warning| warned.push(warning.to_owned()),
        error,
    )
}

fn serial_in(home: &Path, text: &str) -> PathBuf {
    let serial = home.join("instance").join("serial.log");
    std::fs::create_dir_all(serial.parent().unwrap()).unwrap();
    std::fs::write(&serial, text).unwrap();
    serial
}

#[skuld::test]
fn an_error_about_the_serial_log_names_a_kept_copy_that_survives_the_instance(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\nlogin:\n");
    let logs = home.join("logs");
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited")
        .with_source(std::io::Error::other("cause"))
        .with_serial_log(&serial);

    let error = kept(&logs, &serial, error, &mut Vec::new());
    std::fs::remove_dir_all(serial.parent().unwrap()).unwrap();

    let copy = error.serial_log().expect("the error names the copy").to_owned();
    assert_ne!(copy, serial);
    assert_eq!(copy.parent(), Some(logs.as_path()));
    assert!(copy.to_str().unwrap().ends_with(".serial.log"), "{}", copy.display());
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "boot\nlogin:\n");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert!(std::error::Error::source(&error).is_some(), "the source stays");
}

#[skuld::test]
fn the_error_ends_with_the_end_of_the_serial_log_and_names_the_kept_copy(#[fixture(unicode_home)] home: &Path) {
    let lines: Vec<String> = (1..=45).map(|n| format!("line {n}")).collect();
    let serial = serial_in(home, &lines.join("\n"));
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited").with_serial_log(&serial);

    let error = kept(&home.join("logs"), &serial, error, &mut Vec::new());

    let tail: Vec<String> = (26..=45).map(|n| format!("line {n}")).collect();
    assert!(error.message().starts_with("the VM process exited"), "{error}");
    assert!(error.message().contains(&tail.join("\n")), "{error}");
    assert!(!error.message().contains("line 25\n"), "{error}");
    assert!(error.message().ends_with("line 45"), "{error}");
    assert_ne!(error.serial_log(), Some(serial.as_path()), "the error names the copy");
    assert!(error.serial_log().unwrap().exists());
}

#[skuld::test]
fn a_copy_that_fails_is_named_and_the_first_error_stays(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\nlogin:\n");
    // The logs directory is a file: nothing can be made in it.
    let logs = home.join("logs");
    std::fs::write(&logs, "not a directory").unwrap();
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited")
        .with_source(std::io::Error::other("cause"))
        .with_serial_log(&serial);

    let error = kept(&logs, &serial, error, &mut Vec::new());

    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert!(error.message().starts_with("the VM process exited; "), "{error}");
    assert!(error.message().contains("the serial log was not kept: "), "{error}");
    assert!(error.message().contains(&logs.display().to_string()), "{error}");
    assert!(error.message().ends_with("boot\nlogin:"), "{error}");
    assert_eq!(error.serial_log(), None, "the log goes with the guest");
    assert!(std::error::Error::source(&error).is_some(), "the source stays");
    assert_eq!(std::fs::read_to_string(&logs).unwrap(), "not a directory");
}

#[skuld::test]
fn when_no_copy_can_be_made_the_error_names_the_earlier_one(#[fixture(unicode_home)] home: &Path) {
    // Not the beginning of the serial log, so it cannot be extended.
    let serial = serial_in(home, "boot\nlogin:\n");
    let earlier = home.join("earlier.serial.log");
    std::fs::write(&earlier, "another text").unwrap();
    let logs = home.join("logs");
    std::fs::write(&logs, "not a directory").unwrap();
    let mut last = Some(earlier.clone());

    let error = keep_serial_log(
        &logs,
        &SystemClock,
        &serial,
        &mut last,
        &mut |_| {},
        Error::new(ErrorKind::ConnectionLost, "lost").with_serial_log(&serial),
    );

    assert_eq!(error.serial_log(), Some(earlier.as_path()), "{error}");
    assert_eq!(last, Some(earlier));
    assert!(error.message().contains("the serial log was not kept: "), "{error}");
    assert!(
        error.message().ends_with("boot\nlogin:"),
        "the end of the log itself: {error}"
    );
}

#[skuld::test]
fn when_no_copy_can_be_made_and_the_earlier_one_is_gone_the_error_names_none(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\n");
    let logs = home.join("logs");
    std::fs::write(&logs, "not a directory").unwrap();
    let mut last = Some(home.join("earlier.serial.log"));

    let error = keep_serial_log(
        &logs,
        &SystemClock,
        &serial,
        &mut last,
        &mut |_| {},
        Error::new(ErrorKind::ConnectionLost, "lost").with_serial_log(&serial),
    );

    assert_eq!(error.serial_log(), None, "{error}");
    assert_eq!(last, None);
}

/// Longer than any buffer the comparison reads at once.
#[skuld::test]
fn a_copy_of_a_long_serial_log_grows_only_by_what_was_added(#[fixture(unicode_home)] home: &Path) {
    let long: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
    let serial = serial_in(home, &long);
    let logs = home.join("logs");
    let mut last = None;
    let mut keep = || {
        let error = Error::new(ErrorKind::ConnectionLost, "lost").with_serial_log(&serial);
        keep_serial_log(&logs, &SystemClock, &serial, &mut last, &mut |_| {}, error)
    };
    let first = keep();
    std::fs::write(&serial, format!("{long}one more\n")).unwrap();

    let second = keep();

    assert_eq!(second.serial_log(), first.serial_log(), "one copy");
    let copy = std::fs::read_to_string(second.serial_log().unwrap()).unwrap();
    assert!(copy == format!("{long}one more\n"), "{} bytes", copy.len());
}

/// The guest's directory goes with the failure, so a path in it leads nowhere.
#[skuld::test]
fn an_error_names_no_serial_log_that_was_never_made(#[fixture(unicode_home)] home: &Path) {
    let serial = home.join("instance").join("serial.log");
    let logs = home.join("logs");
    let error = Error::new(ErrorKind::ConnectionLost, "the VM process exited").with_serial_log(&serial);

    let error = kept(&logs, &serial, error, &mut Vec::new());

    assert_eq!(error.serial_log(), None);
    assert_eq!(error.message(), "the VM process exited");
    assert!(!logs.exists(), "no file is made");
}

#[skuld::test]
fn a_copy_that_cannot_be_extended_is_named_in_a_warning_and_replaced(#[fixture(unicode_home)] home: &Path) {
    let serial = serial_in(home, "boot\n");
    // No open for writing succeeds on a directory, for any user.
    let earlier = home.join("earlier.serial.log");
    std::fs::create_dir(&earlier).unwrap();
    let mut last = Some(earlier.clone());
    let mut warned = Vec::new();

    let error = keep_serial_log(
        &home.join("logs"),
        &SystemClock,
        &serial,
        &mut last,
        &mut |warning| warned.push(warning.to_owned()),
        Error::new(ErrorKind::ConnectionLost, "lost").with_serial_log(&serial),
    );

    assert_eq!(std::fs::read_to_string(error.serial_log().unwrap()).unwrap(), "boot\n");
    assert_eq!(last.as_deref(), error.serial_log());
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains(&earlier.display().to_string()), "{warned:?}");
}
