//! What a command does in the Windows guest: the exec table of `exec/cases.rs` (exit codes, arguments, directories), `cp`
//! with drive paths, and the length of a script. These change nothing in the guest, so they share one instance.

use std::path::{Path, PathBuf};

use super::windows_recipe;
use super::{
    SharedWindowsGuest, WindowsBase, printed, ran, shared_windows_guest, windows_base, windows_iso, windows_options,
};
use crate::access::sftp::sftp_tests::tree;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::wrap::LINE_LIMIT;
use crate::guest::windows::wrap::wrap_tests::{hint, longest_fit, padded};
use crate::test_support::fixtures::unicode_home;
use crate::vm_suite::exec::InGuest;
use crate::vm_suite::exec::cases::{self, Case, Ended, ExecTarget, Os};
use crate::vm_suite::fixture::Up;
use crate::vm_suite::waits::{ANSWER_BOUND, awaiting, step};
use crate::{BuildOptions, Error, ErrorKind, ExitStatus, Guest};

#[skuld::test]
fn windows_exec_exit_codes_7_125_255_and_ntstatus(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    cases::exit_7_125_255(&InGuest(&guest.vm, Os::Windows));
}

#[skuld::test]
fn windows_a_guest_printing_devvm_error_and_exiting_125_is_a_guest_status(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    cases::a_guest_printing_devvm_error_and_exiting_125_is_a_guest_status(&InGuest(&guest.vm, Os::Windows));
}

#[skuld::test]
fn windows_argv_round_trips_hostile_arguments(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    cases::argv_round_trips_hostile_arguments(&InGuest(&guest.vm, Os::Windows));
}

#[skuld::test]
fn windows_cwd_and_elevated_cwd_are_honored(#[fixture(shared_windows_guest)] guest: &SharedWindowsGuest) {
    cases::cwd_is_honored(&InGuest(&guest.vm, Os::Windows));
    cases::elevated_cwd_is_honored(&InGuest(&guest.vm, Os::Windows));
}

#[skuld::test]
fn windows_a_powershell_command_as_argv0_exits_127_naming_pwsh_c(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    let target = InGuest(&guest.vm, Os::Windows);
    // A cmdlet, and `dir`, which is a PowerShell alias and not the `cmd` builtin of the same name.
    for name in ["Get-ComputerInfo", "dir"] {
        let seen = target.run(&Case::new(&[name]));
        assert_eq!(seen.ended, Ended::Code(127), "{name}: {}", seen.stderr_text());
        assert!(
            seen.stderr_text().contains(&hint(name)),
            "{name}: {}",
            seen.stderr_text()
        );
    }
    // The advice works: with `pwsh -c` a cmdlet runs (a cheap one: the hint above is the only use of the slow one).
    let seen = target.run(&Case::new(&["pwsh", "-c", "Get-Date"]));
    assert_eq!(seen.ended, Ended::Code(0), "{}", seen.stderr_text());
    // A name that is not a command is not found, with the old message.
    let seen = target.run(&Case::new(&["no-such-program-xyz"]));
    assert_eq!(seen.ended, Ended::Code(127), "{}", seen.stderr_text());
    assert!(
        seen.stderr_text().contains("no-such-program-xyz: command not found"),
        "{}",
        seen.stderr_text()
    );
}

// cp ==================================================================================================================

/// A tree with a space, non-ASCII characters and a surrogate pair in its names. It holds no link: the user's token
/// cannot make one in the guest.
fn pack(home: &Path) -> PathBuf {
    let pack = home.join("pack");
    std::fs::create_dir_all(pack.join("sub dir")).unwrap();
    std::fs::write(pack.join("real.txt"), b"real").unwrap();
    std::fs::write(pack.join("\u{e9} \u{416} \u{4e16} \u{1f600}.txt"), b"unicode").unwrap();
    std::fs::write(pack.join("sub dir").join("nested.txt"), b"nested").unwrap();
    pack
}

/// Runs one sftp transfer, which ends only with the guest's answer.
fn transfer<T>(what: &str, run: impl FnOnce() -> Result<T, Error>) -> T {
    let _watch = awaiting(what, ANSWER_BOUND);
    run().unwrap_or_else(|e| panic!("{what} failed: {e}"))
}

#[skuld::test]
fn windows_cp_files_and_directories_both_ways_with_drive_paths(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
    #[fixture(unicode_home)] home: &Path,
) {
    let pack = pack(home);
    let file = home.join("one.txt");
    std::fs::write(&file, b"one").unwrap();

    // A drive path with forward slashes, the spelling `cp` takes, for a tree and for a file.
    transfer("the copy of the tree in", || {
        guest.vm.copy_in(&pack, "C:/ProgramData/devvm/cp-pack")
    });
    transfer("the copy of the file in", || {
        guest.vm.copy_in(&file, "C:/ProgramData/devvm/cp-one.txt")
    });

    let listed = printed(
        &guest.vm,
        "Get-ChildItem -LiteralPath 'C:\\ProgramData\\devvm\\cp-pack' -Recurse | ForEach-Object { \
         $_.FullName.Substring('C:\\ProgramData\\devvm\\cp-pack\\'.Length) + $(if ($_.PSIsContainer) { '/' } else { '' }) } | Sort-Object",
    );
    let mut guest_tree: Vec<String> = listed.lines().map(|line| line.trim().replace('\\', "/")).collect();
    guest_tree.sort();
    assert_eq!(guest_tree, tree(&pack), "the tree in the guest");
    assert_eq!(
        printed(
            &guest.vm,
            "[IO.File]::ReadAllText('C:\\ProgramData\\devvm\\cp-pack\\sub dir\\nested.txt') + \
             [IO.File]::ReadAllText('C:\\ProgramData\\devvm\\cp-one.txt')"
        ),
        "nestedone"
    );

    transfer("the copy of the tree out", || {
        guest.vm.copy_out("C:/ProgramData/devvm/cp-pack", &home.join("back"))
    });
    transfer("the copy of the file out", || {
        guest
            .vm
            .copy_out("C:/ProgramData/devvm/cp-one.txt", &home.join("one-back.txt"))
    });

    assert_eq!(tree(&home.join("back")), tree(&pack), "the tree back");
    assert_eq!(
        std::fs::read(home.join("back").join("sub dir").join("nested.txt")).unwrap(),
        b"nested"
    );
    assert_eq!(
        std::fs::read(home.join("back").join("\u{e9} \u{416} \u{4e16} \u{1f600}.txt")).unwrap(),
        b"unicode"
    );
    assert_eq!(std::fs::read(home.join("one-back.txt")).unwrap(), b"one");
}

// pwsh ================================================================================================================

#[skuld::test]
fn windows_the_machine_path_names_pwsh_7_and_the_default_shell_step_runs_it(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
    #[fixture(windows_base)] base: &WindowsBase,
    #[fixture(windows_iso)] iso: &Path,
) {
    // That an argv naming `pwsh` runs it is `pwsh_resolves_by_name_in_the_built_base`'s; this is the PATH it finds it on.
    assert_eq!(
        printed(
            &guest.vm,
            r"[Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' -contains 'C:\Program Files\PowerShell\7'"
        ),
        "True",
        "the machine PATH names PowerShell 7's directory"
    );

    // A step with no `shell` runs in `pwsh`, which the step's own guest finds by name.
    let recipe = windows_recipe(
        &base.roots.dirs.state,
        iso,
        &[
            "run: 'Set-Content -LiteralPath C:/ProgramData/devvm/default-shell.txt -Value $PSVersionTable.PSVersion.Major'",
        ],
    );
    step("building the base with the step");
    let image = base.engine.build(&recipe, &BuildOptions::default()).unwrap();
    step("booting an instance of it");
    let up = Up::new(&image, "w-default-shell", &windows_options()).unwrap();
    assert_eq!(
        printed(&*up, "Get-Content -LiteralPath C:/ProgramData/devvm/default-shell.txt"),
        "7"
    );
}

// Length ==============================================================================================================

/// The longest script that `wrap` takes runs in the guest, and the next one is refused before anything is sent. `wrap`'s
/// limit is computed from both command lines of the guest (sshd's and ssh-broker's), so a script that it takes and the
/// guest cannot run means the computation is wrong.
#[skuld::test]
fn windows_a_script_at_the_computed_limit_runs_and_one_over_is_refused_before_sending(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
) {
    let fits = longest_fit(&padded, LINE_LIMIT);
    let over = fits + 1;
    WindowsGuest
        .wrap(&padded(fits))
        .expect("the longest pad that fits is taken");
    WindowsGuest
        .wrap(&padded(over))
        .expect_err("a pad over the longest that fits is refused");

    let at_the_limit = ran(
        &guest.vm,
        &format!("the script at the limit, a pad of {fits}"),
        &padded(fits),
    )
    .unwrap_or_else(|e| panic!("a pad of {fits} did not run: {e}"));
    assert_eq!(
        at_the_limit.status,
        ExitStatus::Code(0),
        "a pad of {fits}: {}",
        at_the_limit.stderr_lossy()
    );
    assert_eq!(at_the_limit.stdout_lossy().trim(), "ok", "a pad of {fits}");

    let error = ran(
        &guest.vm,
        &format!("the script over the limit, a pad of {over}"),
        &padded(over),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage, "a pad of {over}: {error}");
}

/// Names a copy cannot tell apart by their text alone (one with a mark, one without) are asked of the guest's own
/// server: a probe directory made in the destination's parent, through Win32-OpenSSH. NTFS tells them apart, so both
/// are carried, and the probe is gone.
#[skuld::test]
fn windows_cp_asks_win32_openssh_about_names_that_may_be_one_and_carries_those_ntfs_tells_apart(
    #[fixture(shared_windows_guest)] guest: &SharedWindowsGuest,
    #[fixture(unicode_home)] home: &Path,
) {
    let names = ["cafe", "caf\u{e9}"];
    let twins = home.join("twins");
    std::fs::create_dir(&twins).unwrap();
    for name in names {
        std::fs::write(twins.join(name), name.as_bytes()).unwrap();
    }
    // A parent of the test's own, so the instance's other tests do not write beside the probe.
    printed(
        &guest.vm,
        "New-Item -ItemType Directory -Path 'C:\\ProgramData\\devvm\\cp-twins' | Out-Null",
    );

    transfer("the copy of the names in", || {
        guest.vm.copy_in(&twins, "C:/ProgramData/devvm/cp-twins/t")
    });

    let lines = |script: &str| -> Vec<String> {
        let mut lines: Vec<String> = printed(&guest.vm, script)
            .lines()
            .map(|line| line.trim().to_owned())
            .collect();
        lines.sort();
        lines
    };
    assert_eq!(
        lines(
            "Get-ChildItem -LiteralPath 'C:\\ProgramData\\devvm\\cp-twins\\t' -Name | ForEach-Object { \
             [IO.File]::ReadAllText('C:\\ProgramData\\devvm\\cp-twins\\t\\' + $_) }"
        ),
        names,
        "each name holds its own file"
    );
    assert_eq!(
        lines("Get-ChildItem -LiteralPath 'C:\\ProgramData\\devvm\\cp-twins' -Force -Name"),
        ["t"],
        "the probe is gone"
    );
}
