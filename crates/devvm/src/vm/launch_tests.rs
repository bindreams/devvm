use std::error::Error as _;
use std::path::Path;

use super::{naming_a_written_log, state_of, survivor};
use crate::test_support::fixtures::unicode_home;
use crate::{Error, ErrorKind};

#[skuld::test]
fn a_machine_that_could_not_be_killed_is_named_in_the_start_failure_which_keeps_its_source_and_serial_log() {
    let cause = Error::new(ErrorKind::Unavailable, "the guest did not answer")
        .with_source(std::fmt::Error)
        .with_serial_log("/x/serial.log");
    let kill = Error::new(ErrorKind::Io, "cannot kill the VM process 7");

    let error = survivor(cause, kill, "its record is kept");

    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(
        error.message(),
        "the guest did not answer; the machine that failed to start could not be killed either (io: cannot kill the \
         VM process 7) and may still run: its record is kept (serial log: /x/serial.log)"
    );
    assert!(
        error.source().is_some_and(|source| source.is::<std::fmt::Error>()),
        "the cause's source: {error}"
    );
}

#[skuld::test]
fn a_failed_resume_names_the_serial_log_only_if_it_was_written_since(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let errors = || {
        let unnamed = Error::new(ErrorKind::Io, "cannot resume");
        let named = Error::new(ErrorKind::ConnectionLost, "QEMU exited").with_serial_log(&log);
        [unnamed, named]
    };

    for error in errors() {
        assert_eq!(naming_a_written_log(error, &log, None).serial_log(), None, "never made");
    }
    std::fs::write(&log, "an earlier start\n").unwrap();
    let previous = state_of(&log);
    for error in errors() {
        assert_eq!(
            naming_a_written_log(error, &log, previous).serial_log(),
            None,
            "as it was"
        );
    }
    std::fs::write(&log, "booting\n").unwrap();
    for error in errors() {
        assert_eq!(
            naming_a_written_log(error, &log, previous).serial_log(),
            Some(log.as_path())
        );
    }
}
