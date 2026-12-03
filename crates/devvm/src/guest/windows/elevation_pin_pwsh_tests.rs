//! The script of `set: { uac: auto-approve }` in a real PowerShell 7 on the test host (the `pwsh_wrap` group), on a file
//! of the test. `sshd` is a batch file: what the real one makes of the file is measured on a guest.

use std::path::{Path, PathBuf};
use std::process::Output;

use super::script;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::wrap::wrap_pwsh_tests::{run, shown, stderr};
use crate::recipe::Shell;
use crate::test_groups::{Group, pwsh_wrap};
use crate::test_support::fixtures::unicode_home;

const PIN: &str = "SetEnv SSH_BROKER_ELEVATION=auto-approve";
const READ: &str = "setenv SSH_BROKER_ELEVATION=auto-approve";

/// A stand-in for `sshd -T` in `dir` that prints `lines` and ends with `status`.
fn sshd(dir: &Path, lines: &[&str], status: i32) -> PathBuf {
    let stub = dir.join("sshd.cmd");
    let mut batch = String::from("@echo off\r\n");
    for line in lines {
        batch.push_str(&format!("echo {line}\r\n"));
    }
    batch.push_str(&format!("exit /b {status}\r\n"));
    std::fs::write(&stub, batch).unwrap();
    stub
}

/// Runs the script on `config` as the guest does.
fn pin(config: &Path, sshd: &Path) -> Output {
    let script = script(&config.display().to_string(), &sshd.display().to_string());
    let argv = WindowsGuest.shell_argv(Some(Shell::Pwsh), &script).unwrap();
    run(argv.last().unwrap(), "none", None)
}

/// The lines of a file that held `before`, after the script ran on it once and after it ran on it again.
fn pinned_twice(home: &Path, before: &[&str]) -> [Vec<String>; 2] {
    let config = home.join("sshd_config");
    std::fs::write(&config, before.join("\n")).unwrap();
    let sshd = sshd(home, &["port 22", READ], 0);
    [(); 2].map(|()| {
        let output = pin(&config, &sshd);
        assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
        let text = std::fs::read_to_string(&config).unwrap();
        text.lines().map(str::to_owned).collect()
    })
}

#[skuld::test]
fn every_sshd_configuration_ends_with_one_pin_that_holds_and_keeps_its_other_lines(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let joined = format!("{PIN} A=b");
    let quoted = format!(r#"{PIN} "A=b c" 'D=\'e' F=g\ h # note"#);
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("an empty file", &[], &[PIN]),
        (
            "no Match block",
            &["Port 22", "# \u{e9}"],
            &["Port 22", "# \u{e9}", PIN],
        ),
        (
            "two Match blocks: above the first",
            &["Port 22", "match Group administrators", "  X y", "Match User u"],
            &["Port 22", PIN, "match Group administrators", "  X y", "Match User u"],
        ),
        (
            "a keyword that only starts with Match or SetEnv, and comments",
            &["MatchX y", "SetEnvX A=b", "# SetEnv A=b", "#Match all"],
            &["MatchX y", "SetEnvX A=b", "# SetEnv A=b", "#Match all", PIN],
        ),
        ("another value", &["SetEnv SSH_BROKER_ELEVATION=never"], &[PIN]),
        (
            "another value, quoted, in another case and with =",
            &[r#"setenv = "ssh_broker_elevation=never" A=b"#],
            &[&joined],
        ),
        (
            "other variables",
            &[r#"SetEnv "A=b c" 'D=\'e' F=g\ h # note"#, "Match all"],
            &[&quoted, "Match all"],
        ),
        (
            "a SetEnv line of a Match block, which replaces the global one",
            &["Match all", "    SetEnv A=b"],
            &[PIN, "Match all", &joined],
        ),
    ];
    for (what, before, after) in cases {
        let [once, twice] = pinned_twice(home, before);
        assert_eq!(once, *after, "{what}");
        assert_eq!(twice, *after, "{what}, the second time");
    }
}

#[skuld::test]
fn a_pin_that_sshd_does_not_read_fails_the_step_with_what_it_reads(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let config = home.join("sshd_config");
    std::fs::write(&config, "Include other.conf\n").unwrap();

    let output = pin(&config, &sshd(home, &["port 22", "setenv A=b"], 0));

    assert_eq!(output.status.code(), Some(1), "{}", shown(&output));
    let said = stderr(&output);
    assert!(
        said.contains("sshd does not read") && said.contains("setenv A=b"),
        "{said}"
    );
}

#[skuld::test]
fn a_configuration_that_sshd_refuses_fails_the_step_with_what_sshd_said(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(unicode_home)] home: &Path,
) {
    let config = home.join("sshd_config");
    std::fs::write(&config, "Nonsense\n").unwrap();

    // `sshd` lists the pin and still ends with a failure: the status decides.
    let output = pin(&config, &sshd(home, &[READ, "Bad configuration option"], 255));

    assert_eq!(output.status.code(), Some(1), "{}", shown(&output));
    let said = stderr(&output);
    assert!(
        said.contains("status 255") && said.contains("Bad configuration option"),
        "{said}"
    );
}
