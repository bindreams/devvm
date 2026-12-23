use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use devvm::{Arch, Network, StopOptions, StopWait};

use crate::args::{Cli, Cmd, CpSide, VmFlags, parse_cp_side};

fn parse(args: &[&str]) -> Cmd {
    let full = std::iter::once("devvm").chain(args.iter().copied());
    Cli::try_parse_from(full)
        .unwrap_or_else(|e| panic!("{args:?}: {e}"))
        .command
}

fn flags(arch: Option<Arch>, cpus: Option<u32>, memory: Option<u64>, network: Network) -> VmFlags {
    VmFlags {
        arch,
        cpus,
        memory,
        network,
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[skuld::test]
fn every_command_parses() {
    let none = flags(None, None, None, Network::Nat);
    let table: Vec<(Vec<&str>, Cmd)> = vec![
        (
            vec!["run", "ubuntu-24.04", "--", "uname", "-a"],
            Cmd::Run {
                reference: "ubuntu-24.04".into(),
                flags: none.clone(),
                elevated: false,
                argv: strings(&["uname", "-a"]),
            },
        ),
        (
            vec![
                "run",
                "r.devvm.yaml",
                "--arch",
                "arm64",
                "--cpus",
                "4",
                "--memory",
                "4GiB",
                "--network",
                "none",
                "--elevated",
                "--",
                "id",
                "-u",
            ],
            Cmd::Run {
                reference: "r.devvm.yaml".into(),
                flags: flags(Some(Arch::Arm64), Some(4), Some(4 << 30), Network::None),
                elevated: true,
                argv: strings(&["id", "-u"]),
            },
        ),
        (
            vec!["run", "x", "--memory", "512MiB", "--", "true"],
            Cmd::Run {
                reference: "x".into(),
                flags: flags(None, None, Some(512 << 20), Network::Nat),
                elevated: false,
                argv: strings(&["true"]),
            },
        ),
        (
            vec!["run", "x", "--", "echo", "--", "--elevated", "-x", "--network", "none"],
            Cmd::Run {
                reference: "x".into(),
                flags: none.clone(),
                elevated: false,
                argv: strings(&["echo", "--", "--elevated", "-x", "--network", "none"]),
            },
        ),
        (
            vec!["up", "x", "--name", "box", "--cpus", "1"],
            Cmd::Up {
                reference: "x".into(),
                name: "box".into(),
                flags: flags(None, Some(1), None, Network::Nat),
            },
        ),
        (
            vec!["ssh", "box"],
            Cmd::Ssh {
                instance: "box".into(),
                elevated: false,
                argv: Vec::new(),
            },
        ),
        (
            vec!["ssh", "box", "--elevated", "--", "whoami"],
            Cmd::Ssh {
                instance: "box".into(),
                elevated: true,
                argv: strings(&["whoami"]),
            },
        ),
        (
            vec!["cp", "a.txt", "box:~/a.txt"],
            Cmd::Cp {
                src: CpSide::Local(PathBuf::from("a.txt")),
                dst: CpSide::Guest {
                    instance: "box".into(),
                    path: "~/a.txt".into(),
                },
            },
        ),
        (
            vec!["ls"],
            Cmd::Ls {
                all: false,
                json: false,
            },
        ),
        (vec!["ls", "--all", "--json"], Cmd::Ls { all: true, json: true }),
        (vec!["start", "box"], Cmd::Start { name: "box".into() }),
        (vec!["rm", "box"], Cmd::Rm { name: "box".into() }),
        (
            vec!["build", "x"],
            Cmd::Build {
                reference: "x".into(),
                arch: None,
            },
        ),
        (
            vec!["build", "x", "--arch", "amd64"],
            Cmd::Build {
                reference: "x".into(),
                arch: Some(Arch::Amd64),
            },
        ),
        (vec!["doctor"], Cmd::Doctor),
    ];
    for (args, expected) in table {
        assert_eq!(parse(&args), expected, "{args:?}");
    }
}

/// What `devvm stop box <args>` asks of the library.
fn stop_options(args: &[&str]) -> StopOptions {
    let full = [&["stop", "box"], args].concat();
    match parse(&full) {
        Cmd::Stop { name, flags } => {
            assert_eq!(name, "box");
            flags.options()
        }
        other => panic!("{other:?}"),
    }
}

#[skuld::test]
fn stop_flags() {
    let millis = |millis| StopWait::Within(Duration::from_millis(millis));
    let table: [(&[&str], StopWait, bool); 14] = [
        (&[], millis(30_000), false),
        (&["--timeout", "10s"], millis(10_000), false),
        (&["--timeout", "1m"], millis(60_000), false),
        (&["--timeout", "2m30s"], millis(150_000), false),
        (&["--timeout", "1m 30s"], millis(90_000), false),
        (&["--timeout", "500ms"], millis(500), false),
        (&["--timeout", "1.5"], millis(1500), false),
        (&["--timeout", "45"], millis(45_000), false),
        (&["--timeout", "0"], StopWait::NoWait, false),
        (&["--timeout", "0s", "--kill"], StopWait::NoWait, true),
        (&["--no-timeout"], StopWait::Unbounded, false),
        (&["--no-timeout", "--kill"], StopWait::Unbounded, true),
        (&["--kill", "--no-kill"], millis(30_000), false),
        (&["--no-kill", "--kill"], millis(30_000), true),
    ];
    for (args, wait, kill) in table {
        assert_eq!(stop_options(args), StopOptions { wait, kill }, "{args:?}");
    }
}

#[skuld::test]
fn a_timeout_that_is_not_a_duration_is_refused_naming_it() {
    for bad in ["soon", "", "-1", "-1s", "nan", "inf", "1e40", "10 parsecs"] {
        let full = ["devvm", "stop", "box", &format!("--timeout={bad}")].map(str::to_owned);
        let error = Cli::try_parse_from(full)
            .err()
            .unwrap_or_else(|| panic!("{bad:?} parsed"));
        let text = error.to_string();
        assert!(text.contains("is not a duration"), "{bad:?}: {text}");
        assert!(text.contains(&format!("`{bad}`")), "{bad:?}: {text}");
    }
}

#[skuld::test]
fn stop_refuses_a_timeout_beside_no_timeout() {
    let error = Cli::try_parse_from(["devvm", "stop", "box", "--timeout", "5", "--no-timeout"])
        .err()
        .expect("the flags conflict");
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict, "{error}");
}

#[skuld::test]
fn the_status_file_flag_is_global() {
    let cli = Cli::try_parse_from(["devvm", "ls", "--status-file", "s.json"]).unwrap();
    assert_eq!(cli.status_file, Some(PathBuf::from("s.json")));
}

#[skuld::test]
fn bad_command_lines_are_usage_errors() {
    for args in [
        vec!["run", "x"],
        vec!["run", "x", "--cpus", "many", "--", "true"],
        vec!["run", "x", "--memory", "lots", "--", "true"],
        vec!["run", "x", "--network", "wifi", "--", "true"],
        vec!["run", "x", "--arch", "riscv", "--", "true"],
        vec!["up", "x"],
        vec!["rm"],
        vec!["bogus"],
        vec!["cp", "only-one"],
    ] {
        let full = std::iter::once("devvm").chain(args.iter().copied());
        assert!(Cli::try_parse_from(full).is_err(), "{args:?}");
    }
}

#[skuld::test]
fn cp_sides() {
    let local = |text: &str| CpSide::Local(PathBuf::from(text));
    let guest = |instance: &str, path: &str| CpSide::Guest {
        instance: instance.to_owned(),
        path: path.to_owned(),
    };
    let table = [
        (r"c:\x", local(r"c:\x")),
        ("c:/x", local("c:/x")),
        ("C:", local("C:")),
        (r"C:\", local(r"C:\")),
        ("cc:/x", guest("cc", "/x")),
        ("c:x", guest("c", "x")),
        ("vm:~/a", guest("vm", "~/a")),
        ("vm:", guest("vm", "")),
        (r"\\host\share\file", local(r"\\host\share\file")),
        ("plain.txt", local("plain.txt")),
        ("./a:b", local("./a:b")),
        (r"dir\a:b", local(r"dir\a:b")),
        (":x", local(":x")),
        (r"box:C:\Users\user\a", guest("box", r"C:\Users\user\a")),
        ("box:path with spaces/Ж", guest("box", "path with spaces/Ж")),
        ("/home/unicode-é Ж 世 😀/file", local("/home/unicode-é Ж 世 😀/file")),
    ];
    for (text, expected) in table {
        assert_eq!(parse_cp_side(text), expected, "{text}");
    }
}

#[skuld::test]
fn cp_help_says_a_one_letter_instance_is_addressable_as_c_colon_path() {
    let help = Cli::try_parse_from(["devvm", "cp", "--help"])
        .err()
        .unwrap()
        .to_string();
    assert!(help.contains("c:path"), "{help}");
    assert!(help.contains(r"c:\dir"), "{help}");
}

fn long_help(command: &str) -> String {
    Cli::command()
        .find_subcommand_mut(command)
        .unwrap_or_else(|| panic!("no command {command}"))
        .render_long_help()
        .to_string()
}

#[skuld::test]
fn help_states_the_copy_login_profile_snapshot_and_doctor_contracts() {
    let table = [
        (
            "cp",
            vec![
                "takes them for one",
                "about 28 bytes",
                "1970 to 2106",
                ".devvm-partial-",
            ],
        ),
        ("run", vec!["startup files", "mixed"]),
        ("ssh", vec!["startup files"]),
        ("up", vec!["mixed"]),
        ("build", vec!["mixed"]),
        ("doctor", vec!["accelerator", "disk space", "ssh", "git", "QEMU"]),
    ];
    for (command, phrases) in table {
        let help = long_help(command);
        for phrase in phrases {
            assert!(
                help.contains(phrase),
                "`devvm {command} --help` lacks `{phrase}`:\n{help}"
            );
        }
    }
}

#[skuld::test]
fn an_interactive_shell_takes_no_elevated_flag() {
    assert!(Cli::try_parse_from(["devvm", "ssh", "box", "--elevated"]).is_err());
    assert!(Cli::try_parse_from(["devvm", "ssh", "box", "--elevated", "--", "id"]).is_ok());
}

#[skuld::test]
fn verbose_parses_before_and_after_the_subcommand() {
    let verbose = |args: &[&str]| {
        let full = std::iter::once("devvm").chain(args.iter().copied());
        Cli::try_parse_from(full)
            .unwrap_or_else(|e| panic!("{args:?}: {e}"))
            .verbose
    };
    assert!(!verbose(&["doctor"]));
    assert!(verbose(&["-v", "doctor"]));
    assert!(verbose(&["--verbose", "doctor"]));
    assert!(verbose(&["doctor", "-v"]));
    assert!(verbose(&["build", "x.devvm.yaml", "--verbose"]));
    // After `--` it belongs to the guest command.
    assert!(!verbose(&["run", "x", "--", "ls", "-v"]));
}
