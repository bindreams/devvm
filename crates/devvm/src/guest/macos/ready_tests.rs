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

/// A report that arrived whole is read even when something was lost after it; a lost report names the loss.
#[skuld::test]
fn a_loss_after_the_report_leaves_it_standing_and_a_lost_report_names_the_loss() {
    let loss = Error::new(ErrorKind::ConnectionLost, "the guest closed the connection");
    let mut applied = reply(ExitStatus::Code(0), "applied\n", "");
    applied.loss = Some(loss.clone());
    assert_eq!(readiness(&applied).unwrap(), Readiness::Ready);

    let mut empty = reply(ExitStatus::Code(0), "", "");
    empty.loss = Some(loss);
    let error = readiness(&empty).unwrap_err();
    assert!(error.message().contains("the guest closed the connection"), "{error}");
}
