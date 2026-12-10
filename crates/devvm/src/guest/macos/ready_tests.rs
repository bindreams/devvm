use super::{SEED_STATUS, readiness};
use crate::exit::{ExitStatus, Output};
use crate::guest::Readiness;
use crate::guest::macos::seed::STATUS_FILE;
use crate::{Error, ErrorKind};

fn reply(status: ExitStatus, stdout: &str, stderr: &str) -> Output {
    Output {
        status,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        loss: None,
    }
}

#[skuld::test]
fn the_status_command_reads_the_file_the_boot_daemon_writes() {
    assert_eq!(SEED_STATUS, format!("cat {STATUS_FILE}"));
}

#[skuld::test]
fn an_applied_seed_is_ready() {
    let applied = reply(ExitStatus::Code(0), "applied\n", "");
    assert_eq!(readiness(&applied).unwrap(), Readiness::Ready);
}

/// Only the whole report `applied`, from a `cat` that exited 0, is readiness.
#[skuld::test]
fn anything_but_a_whole_applied_report_is_an_error_quoting_it() {
    for (status, report) in [
        (ExitStatus::Code(0), "applied"),
        (ExitStatus::Code(0), "applied\ncannot set the hostname\n"),
        (ExitStatus::Code(0), "Applied\n"),
        (ExitStatus::Code(0), " applied\n"),
        (ExitStatus::Code(1), "applied\n"),
    ] {
        let error = readiness(&reply(status.clone(), report, "")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Io, "{status:?} {report:?}");
        assert!(
            error.message().contains(report.trim()),
            "{status:?} {report:?}: {error}"
        );
    }
}

#[skuld::test]
fn a_seed_the_daemon_could_not_apply_is_an_error_quoting_its_report() {
    let failed = reply(
        ExitStatus::Code(0),
        "cannot grow the disk: diskutil apfs resizeContainer disk3 0 exited 1\n",
        "",
    );
    let error = readiness(&failed).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(
        error.message(),
        format!(
            "the guest did not apply its seed: cannot grow the disk: diskutil apfs resizeContainer disk3 0 exited 1 \
             (`{SEED_STATUS}`)"
        )
    );
}

#[skuld::test]
fn a_missing_status_file_is_an_error_naming_the_exit_and_stderr() {
    let missing = reply(
        ExitStatus::Code(1),
        "",
        "cat: /var/run/devvm/seed-status: No such file or directory\n",
    );
    let error = readiness(&missing).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(
        error.message(),
        format!(
            "the guest did not apply its seed: its boot daemon left no report (`{SEED_STATUS}`: exit code 1; stderr: \
             cat: /var/run/devvm/seed-status: No such file or directory)"
        )
    );
}

#[skuld::test]
fn a_killed_status_command_is_an_error_naming_the_signal() {
    let killed = reply(
        ExitStatus::Signal {
            name: "KILL".to_owned(),
            core_dumped: false,
        },
        "",
        "",
    );
    let error = readiness(&killed).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(error.message().contains("signal KILL"), "{error}");
}

const LOSS: &str = "the guest closed the connection";

fn with_loss(mut output: Output) -> Output {
    output.loss = Some(Error::new(ErrorKind::ConnectionLost, LOSS));
    output
}

#[skuld::test]
fn a_loss_after_a_whole_report_leaves_it_standing() {
    let applied = with_loss(reply(ExitStatus::Code(0), "applied\n", ""));
    assert_eq!(readiness(&applied).unwrap(), Readiness::Ready);

    let failed = with_loss(reply(ExitStatus::Code(0), "cannot set the hostname\n", ""));
    let error = readiness(&failed).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(
        error
            .message()
            .starts_with("the guest did not apply its seed: cannot set the hostname"),
        "{error}"
    );
    assert!(error.message().contains(LOSS), "{error}");
}

/// A report cut short by a lost connection is the loss's error, of its kind, for the caller to retry on a new
/// connection.
#[skuld::test]
fn a_report_cut_short_by_a_loss_is_an_error_of_the_losss_kind() {
    for stdout in ["", "cannot set the host"] {
        let cut = with_loss(reply(ExitStatus::Code(0), stdout, ""));
        let error = readiness(&cut).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{stdout:?}");
        assert_eq!(
            error.message(),
            format!(
                "the guest did not apply its seed: the output was lost (connection-lost: {LOSS}) (`{SEED_STATUS}`)"
            ),
            "{stdout:?}"
        );
    }
}
