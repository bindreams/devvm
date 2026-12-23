//! The answer disk's scripts and helper in real PowerShells (the `pwsh_wrap` group, which the CI Windows Test lane and
//! the deputy's runner run; a developer's PC may not). The text tests of `templates_tests.rs` cannot see a syntax error
//! or a compile error; these can. What the scripts do on a guest is measured on a guest.

use std::process::Output;

use quick_xml::Reader;
use quick_xml::events::Event;

use tar::EntryType;

use super::{AnswerInputs, NATIVE_DLL, NATIVE_SOURCE, TEMPLATES, answer_disk_files, answer_file, disk_files};
use crate::backend::VIRTIO_SERIAL_PORT;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::seed::seed_files;
use crate::guest::windows::seed::seed_tests::spec;
use crate::guest::windows::templates::templates_tests::{arm64_inputs, inputs};
use crate::guest::windows::wrap::literal;
use crate::guest::windows::wrap::wrap_pwsh_tests::{HOSTILE, Search, run, run_with, shown};
use crate::media::archive::MARKER;
use crate::test_groups::{Group, ntfs_names, pwsh_wrap, symlinks};
use crate::test_support::host::RecordingHost;

/// `script` in Windows PowerShell 5.1 (`powershell.exe`), the PowerShell the guest's first-logon command and bootstrap
/// run in.
fn run_windows_powershell(script: &str) -> Output {
    run_with("powershell.exe", script, None, Search::Caller)
}

/// The PowerShells that run each script on the guest: the first-logon command runs `bootstrap.ps1` (5.1); the tasks it
/// registers run the others (7); `lib.ps1` is dot-sourced by both.
const INTERPRETERS: [(&str, &[&str]); 4] = [
    ("bootstrap.ps1", &["powershell.exe"]),
    ("lib.ps1", &["powershell.exe", "pwsh"]),
    ("boot-task.ps1", &["pwsh"]),
    ("eb-runner.ps1", &["pwsh"]),
];

/// A script that parses `input` with the parser method `method` (`ParseFile` takes a path, `ParseInput` the text) and
/// prints its parse errors, one per line, with their line numbers. It never runs `input`.
fn parse_errors_script(method: &str, input: &str) -> String {
    r#"$ErrorActionPreference = 'Stop'
$errors = $null; $tokens = $null
[void][System.Management.Automation.Language.Parser]::@@METHOD@@(@@INPUT@@, [ref]$tokens, [ref]$errors)
foreach ($e in $errors) { "$($e.Extent.StartLineNumber): $($e.Message)" }
"#
    .replace("@@METHOD@@", method)
    // Last, so the input is never scanned for a placeholder.
    .replace("@@INPUT@@", &literal(input))
}

/// The parse errors of the script `text` in the grammar of the PowerShell `exe`, read from a file as that PowerShell
/// reads a script it runs. Windows PowerShell 5.1 reads it in this host's ANSI code page, not the guest's, so `text` must
/// be ASCII.
fn parse_errors(exe: &str, dir: &std::path::Path, name: &str, text: &[u8]) -> Output {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    run_with(
        exe,
        &parse_errors_script("ParseFile", &path.display().to_string()),
        None,
        Search::Caller,
    )
}

#[skuld::test]
fn every_script_of_the_answer_disk_parses_in_each_powershell_that_runs_it(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let mut scripts: Vec<_> = answer_disk_files(&inputs())
        .unwrap()
        .into_iter()
        .filter(|file| file.name.ends_with(".ps1"))
        .collect();
    scripts.sort_by(|a, b| a.name.cmp(&b.name));
    let mut named: Vec<_> = INTERPRETERS.iter().map(|(name, _)| *name).collect();
    named.sort();
    assert_eq!(
        scripts.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(),
        named,
        "every script of the answer disk names the PowerShells that run it"
    );
    for (name, exes) in INTERPRETERS {
        let file = scripts.iter().find(|file| file.name == name).unwrap();
        assert!(file.bytes.is_ascii(), "{name} as rendered is not ASCII");
        for exe in exes {
            let output = parse_errors(exe, dir.path(), name, &file.bytes);
            assert_eq!(output.status.code(), Some(0), "{name} in {exe}: {}", shown(&output));
            let errors = String::from_utf8_lossy(&output.stdout);
            assert!(errors.trim().is_empty(), "{name} does not parse in {exe}:\n{errors}");
        }
    }
}

#[skuld::test]
fn the_native_helper_compiles_as_the_bootstrap_compiles_it_and_the_scripts_can_load_it(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    // A plain directory: the C# 5 compiler Windows PowerShell 5.1 uses gets its paths in the ANSI code page.
    let dir = tempfile::tempdir().unwrap();
    let dll = dir.path().join(NATIVE_DLL);

    // Windows PowerShell 5.1, as the first-logon script does: C#, written to an assembly on disk.
    compile_native_helper(dir.path());
    assert!(dll.is_file(), "no assembly was written");

    // PowerShell 7 loads it as the runner and the boot task do, and finds the three types they use.
    let load = format!(
        "$ErrorActionPreference = 'Stop'; Add-Type -LiteralPath {}; foreach ($name in 'Devvm.Caller', 'Devvm.Child', 'Devvm.Disk') {{ ([type]$name).FullName }}",
        literal(&dll.display().to_string())
    );
    let loaded = run(&load, "none", None);
    assert_eq!(loaded.status.code(), Some(0), "{}", shown(&loaded));
    let names: Vec<String> = String::from_utf8_lossy(&loaded.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .collect();
    assert_eq!(
        names,
        ["Devvm.Caller", "Devvm.Child", "Devvm.Disk"],
        "{}",
        shown(&loaded)
    );
}

#[skuld::test]
fn the_arm64_native_helper_compiles_and_has_the_port_writer(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    compile_native_helper_with(dir.path(), &arm64_inputs());
    let load = format!(
        "$ErrorActionPreference = 'Stop'; Add-Type -LiteralPath {}; [Devvm.Serial].GetMethod('Write').ToString()",
        literal(&dir.path().join(NATIVE_DLL).display().to_string())
    );
    let loaded = run(&load, "none", None);
    assert_eq!(loaded.status.code(), Some(0), "{}", shown(&loaded));
    assert_eq!(
        String::from_utf8_lossy(&loaded.stdout).trim(),
        "Void Write(System.String, Byte[])",
        "{}",
        shown(&loaded)
    );
}

/// `Send-Line` of the arm64 `lib.ps1` as shipped, run in the PowerShell `exe` after `setup` and with the port's name
/// replaced by `port`, a file that exists as the port does: it is opened by `CreateFileW` for writing. Returns what the
/// file holds, as text, then the script's log.
fn arm64_send_line(exe: &str, setup: &str, dir: &std::path::Path, line: &str) -> (String, String) {
    let device = format!(r"\\.\Global\{VIRTIO_SERIAL_PORT}");
    let port = dir.join("port");
    std::fs::write(&port, b"").unwrap();
    let files = answer_disk_files(&arm64_inputs()).unwrap();
    let lib = files.iter().find(|file| file.name == "lib.ps1").unwrap();
    let lib = String::from_utf8(lib.bytes.clone()).unwrap();
    assert!(lib.contains(&literal(&device)), "lib.ps1 does not name {device}");
    let lib_path = dir.join("lib.ps1");
    std::fs::write(
        &lib_path,
        lib.replace(&literal(&device), &literal(&port.display().to_string())),
    )
    .unwrap();
    let log = dir.join("log.txt");
    let script = format!(
        "$ErrorActionPreference = 'Stop'
{setup}$script:DevvmLog = {log}
{functions}Send-Line {line}
",
        log = literal(&log.display().to_string()),
        functions = shipped_functions(&lib_path, &["Get-SerialMutex", "Send-Line"]),
        line = literal(line),
    );
    let output = run_with(exe, &script, None, Search::Caller);
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    let written = String::from_utf8(std::fs::read(&port).unwrap()).unwrap();
    (written, std::fs::read_to_string(&log).unwrap_or_default())
}

/// The first-logon script sends its markers before Devvm.dll exists, so its writer is the one `lib.ps1` carries.
#[skuld::test]
fn an_arm64_marker_the_first_logon_script_sends_reaches_the_port(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let (written, log) = arm64_send_line("powershell.exe", "", dir.path(), "DEVVM-PROGRESS=sent");
    assert_eq!(written, "\nDEVVM-PROGRESS=sent\n", "log: {log}");
}

/// The boot task sends its markers with Devvm.dll loaded, so they go through its writer.
#[skuld::test]
fn an_arm64_marker_the_boot_task_sends_reaches_the_port_through_the_native_helper(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let dir = tempfile::tempdir().unwrap();
    compile_native_helper_with(dir.path(), &arm64_inputs());
    let load = format!(
        "Add-Type -LiteralPath {}\n",
        literal(&dir.path().join(NATIVE_DLL).display().to_string())
    );
    let (written, log) = arm64_send_line("pwsh", &load, dir.path(), "DEVVM-PROGRESS=sent");
    assert_eq!(written, "\nDEVVM-PROGRESS=sent\n", "log: {log}");
}

#[skuld::test]
fn a_hostile_value_in_a_powershell_template_reads_back_as_itself(#[fixture(pwsh_wrap)] _group: &Group) {
    let template = [(
        "t.ps1",
        "$v = @@V@@\n[Convert]::ToHexString([Text.Encoding]::UTF8.GetBytes($v)).ToLowerInvariant()\n",
    )];
    assert!(TEMPLATES.iter().all(|(name, _)| *name != "t.ps1"));
    let extra = ["@@", "@@V@@", "it's @@V@@", "'; Write-Output pwned; '"];
    for value in HOSTILE.iter().chain(&extra) {
        let files = disk_files(&template, &[("V", (*value).to_owned())]).unwrap();
        let script = String::from_utf8(files[0].bytes.clone()).unwrap();
        let output = run(&script, "none", None);
        assert_eq!(output.status.code(), Some(0), "{value:?}: {}", shown(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            hex::encode(value.as_bytes()),
            "{value:?}: {}",
            shown(&output)
        );
    }
}

// The first-logon command =============================================================================================

/// The script of the first-logon command of `answer`, as the XML parser reads it (entities undone) with the
/// `powershell.exe ... -Command "` frame taken off. The frame is not argv-unquoted: the text is what `powershell.exe`
/// receives only if it holds no `"` (a `\"` has one too) and does not end in a `\` (it would escape the closing `"`), so
/// a script with either is refused.
fn first_logon_script(answer: &str) -> String {
    let mut reader = Reader::from_str(answer);
    loop {
        match reader.read_event().expect("the answer file is XML") {
            Event::Start(start) if start.name().as_ref() == "CommandLine" => {
                let raw = reader.read_text(start.name()).unwrap();
                let line = quick_xml::escape::unescape(&raw.xml10_content()).unwrap().into_owned();
                let script = line
                    .strip_prefix("powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"")
                    .and_then(|rest| rest.strip_suffix('"'))
                    .unwrap_or_else(|| panic!("not a powershell.exe -Command line: {line}"));
                assert!(
                    !script.contains('"'),
                    "a `\"` inside the -Command frame needs argv quoting: {line}"
                );
                assert!(
                    !script.ends_with('\\'),
                    "a `\\` before the closing `\"` escapes it: {line}"
                );
                return script.to_owned();
            }
            Event::Eof => panic!(
                "the answer file has no first-logon command:
{answer}"
            ),
            _ => {}
        }
    }
}

/// What the command does is pinned by `the_first_logon_command_waits_for_the_answer_disk_with_no_cap`; this is that it
/// parses in Windows PowerShell 5.1, which runs it on the guest.
#[skuld::test]
fn the_first_logon_command_parses_in_windows_powershell(#[fixture(pwsh_wrap)] _group: &Group) {
    let script = first_logon_script(&answer_file(&inputs()).unwrap());
    let output = run_windows_powershell(&parse_errors_script("ParseInput", &script));
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "", "{script}");
}

// The shipped scripts' functions ======================================================================================

/// The answer disk's file `name` as rendered, written to `dir`.
fn write_shipped(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    write_shipped_with(dir, name, &inputs())
}

/// [`write_shipped`] for other inputs.
fn write_shipped_with(dir: &std::path::Path, name: &str, inputs: &AnswerInputs) -> std::path::PathBuf {
    let files = answer_disk_files(inputs).unwrap();
    let file = files.iter().find(|file| file.name == name).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, &file.bytes).unwrap();
    path
}

/// PowerShell, for the top level of a script, that defines the functions `names` of the script at `path` as shipped and
/// runs nothing else of it. It throws if the script does not parse or lacks one of them.
fn shipped_functions(path: &std::path::Path, names: &[&str]) -> String {
    r#"$tokens = $null; $errors = $null
$tree = [Management.Automation.Language.Parser]::ParseFile(@@PATH@@, [ref]$tokens, [ref]$errors)
if ($errors) { throw "@@NAME@@ does not parse: $($errors | Out-String)" }
$shipped = @@NAMES@@
$found = @($tree.FindAll({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] }, $false) | Where-Object { $_.Name -in $shipped })
foreach ($function in $found) { Invoke-Expression $function.Extent.Text }
if ($found.Count -ne $shipped.Count) { throw "@@NAME@@ lacks one of: $shipped" }
"#
    .replace("@@NAMES@@", &names.iter().map(|name| literal(name)).collect::<Vec<_>>().join(", "))
    .replace("@@NAME@@", &path.file_name().unwrap().to_string_lossy())
    .replace("@@PATH@@", &literal(&path.display().to_string()))
}

// The bootstrap's install of ssh-broker ===============================================================================

/// `Install-Broker` as shipped, in Windows PowerShell 5.1 under the bootstrap's `Stop`, given a stub `ssh-broker.exe` (a
/// batch file) that writes `stdout` and `stderr`, a line each, and ends with `status`. Returns `returned`, or
/// `threw:<message>`.
fn install_broker(stdout: &[&str], stderr: &[&str], status: i32) -> String {
    let dir = tempfile::tempdir().unwrap();
    let lib = write_shipped(dir.path(), "lib.ps1");
    let bootstrap = write_shipped(dir.path(), "bootstrap.ps1");
    let stub = dir.path().join("ssh-broker.cmd");
    let mut batch = String::from("@echo off\r\n");
    for line in stdout {
        batch.push_str(&format!("echo {line}\r\n"));
    }
    for line in stderr {
        batch.push_str(&format!("1>&2 echo {line}\r\n"));
    }
    batch.push_str(&format!("exit /b {status}\r\n"));
    std::fs::write(&stub, batch).unwrap();
    let script = format!(
        "$ErrorActionPreference = 'Stop'
{}{}try {{ Install-Broker {}; 'returned' }} catch {{ \"threw:$($_.Exception.Message)\" }}
",
        shipped_functions(&lib, &["Assert-Exit"]),
        shipped_functions(&bootstrap, &["Install-Broker"]),
        literal(&stub.display().to_string())
    );
    let output = run_windows_powershell(&script);
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

const STOPPED_SSHD: &str = "sshd is not running; it reads the change when it starts";

#[skuld::test]
fn an_install_that_says_only_that_the_stopped_sshd_reads_the_change_later_passes(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(install_broker(&["installed"], &[STOPPED_SSHD], 0), "returned");
}

#[skuld::test]
fn an_install_that_writes_only_to_stdout_passes(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(install_broker(&["installed", "agent started"], &[], 0), "returned");
}

#[skuld::test]
fn an_install_that_warns_of_anything_else_fails_naming_the_warning(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(
        install_broker(&["installed"], &[STOPPED_SSHD, "the agent did not start"], 0),
        "threw:ssh-broker install warned: the agent did not start"
    );
}

#[skuld::test]
fn a_failed_install_fails_with_its_status_and_what_it_said(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(
        // One stream: PowerShell reads stdout and stderr on separate pipes, so their order under `2>&1` is not fixed.
        install_broker(&["copying", "access is denied"], &[], 3),
        "threw:ssh-broker install ended with status 3: copying | access is denied"
    );
}

#[skuld::test]
fn a_failed_install_that_says_why_on_stderr_fails_with_that_line(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(
        install_broker(&[], &["access is denied"], 3),
        "threw:ssh-broker install ended with status 3: access is denied"
    );
}

// The boot task's decisions ===========================================================================================

/// What the boot task's rename decision starts from: the computer's name, the seed's `meta.json`,
/// the name the last boot restarted for, and the statuses `shutdown.exe` answers with, one for each request.
struct Rename<'a> {
    computer: &'a str,
    meta: &'a str,
    marker: Option<&'a str>,
    statuses: &'a [i32],
    /// The status of `shutdown.exe /a`.
    abort: i32,
    /// Every replaced function also writes a line to its output stream, as a real command might.
    noisy: bool,
}

const SEED_NAME: &str = "devvm-0a1b2c3d";

impl Default for Rename<'_> {
    fn default() -> Self {
        Rename {
            computer: "DEVVM",
            meta: r#"{"local-hostname": "devvm-0a1b2c3d"}"#,
            marker: None,
            statuses: &[0],
            abort: 0,
            noisy: false,
        }
    }
}

/// `call` run, in PowerShell 7, against the functions of the boot task as shipped (`Restart-Now`,
/// `Set-ComputerNameFromSeed`, `Send-Failure` and the removal of leftover requests), with everything that changes the system replaced
/// by a function that logs its call: `Rename-Computer`, the flush of the name, `Write-Whole`, `Send-Line`,
/// `Start-Sleep` and `shutdown.exe` (a function outranks the application of that name). Returns the log, one entry per
/// call, then `call`'s own entries; an error of `call` is the entry `threw:<message>`. `$meta` is the seed's `meta.json`,
/// `$marker` the path of the name the last boot restarted for, and `$dir` the test's directory that holds it.
fn boot_task(start: &Rename, call: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let task = write_shipped(dir.path(), "boot-task.ps1");
    let marker = dir.path().join("renamed-to");
    if let Some(name) = start.marker {
        std::fs::write(&marker, name).unwrap();
    }
    let statuses = start.statuses.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
    let script = r#"$ErrorActionPreference = 'Stop'
$log = [Collections.Generic.List[string]]::new()
$statuses = [Collections.Generic.Queue[int]]::new([int[]]@(@@STATUSES@@))
@@SHIPPED@@$noisy = @@NOISY@@
function Stray { if ($noisy) { 'stray output' } }
function Rename-Computer { param([string]$NewName, [switch]$Force) $log.Add("rename:$NewName"); Stray }
function Save-ComputerName { $log.Add('flush'); Stray }
function Write-Whole([string]$Target, [byte[]]$Bytes, [string[]]$ReadSids = @()) {
    $log.Add('marker:' + [Text.Encoding]::UTF8.GetString($Bytes))
    [IO.File]::WriteAllBytes($Target, $Bytes)
    Stray
}
function Send-Line([string]$Text) { $log.Add("line:$Text"); Stray }
function Start-Sleep { param([int]$Milliseconds) $log.Add('sleep') }
function shutdown.exe {
    $log.Add("shutdown:$args")
    Stray
    if ($args[0] -eq '/a') { $global:LASTEXITCODE = @@ABORT@@; return }
    if ($statuses.Count -eq 0) { throw 'the stub ran out of statuses' }
    $global:LASTEXITCODE = $statuses.Dequeue()
}
$env:COMPUTERNAME = @@COMPUTER@@
$dir = @@DIR@@
$meta = [Text.Encoding]::UTF8.GetBytes(@@META@@)
$marker = @@MARKER@@
try { @@CALL@@ } catch { $log.Add("threw:$($_.Exception.Message)") }
$log
"#
    .replace("@@STATUSES@@", &statuses)
    .replace("@@NOISY@@", if start.noisy { "$true" } else { "$false" })
    .replace("@@COMPUTER@@", &literal(start.computer))
    .replace("@@ABORT@@", &start.abort.to_string())
    .replace("@@DIR@@", &literal(&dir.path().display().to_string()))
    .replace("@@META@@", &literal(start.meta))
    .replace("@@MARKER@@", &literal(&marker.display().to_string()))
    .replace(
        "@@SHIPPED@@",
        &shipped_functions(
            &task,
            &[
                "Restart-Now",
                "Test-NoShutdownDue",
                "Send-Failure",
                "Set-ComputerNameFromSeed",
                "Test-RemovalPending",
                "Get-Verbatim",
                "Test-Link",
                "Remove-Entry",
                "Remove-Request",
                "Remove-StaleRequests",
            ],
        ),
    )
    // Last, so the call is never scanned for a placeholder.
    .replace("@@CALL@@", call);
    let output = run(&script, "none", None);
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

const DECIDE: &str = r#"$log.Add("returned:$(Set-ComputerNameFromSeed $meta $marker)")"#;
const RESTART: &str = "Restart-Now; $log.Add('returned')";

#[skuld::test]
fn a_computer_that_has_the_seeds_name_is_left_alone(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename {
            computer: SEED_NAME,
            ..Rename::default()
        },
        DECIDE,
    );
    assert_eq!(log, ["returned:False"]);
}

#[skuld::test]
fn a_computer_whose_name_differs_from_the_seeds_only_in_case_is_left_alone(#[fixture(pwsh_wrap)] _group: &Group) {
    // Windows reports a computer name in capitals.
    let log = boot_task(
        &Rename {
            computer: "DEVVM-0A1B2C3D",
            ..Rename::default()
        },
        DECIDE,
    );
    assert_eq!(log, ["returned:False"]);
}

#[skuld::test]
fn the_decision_is_one_bool_whatever_the_commands_it_runs_write_to_their_output(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename {
            noisy: true,
            ..Rename::default()
        },
        r#"$result = @(Set-ComputerNameFromSeed $meta $marker); $log.Add("count:$($result.Count) $($result[0] -is [bool]) $($result[0])")"#,
    );
    assert_eq!(log.last().map(String::as_str), Some("count:1 True True"), "{log:?}");
}

#[skuld::test]
fn a_computer_that_has_another_name_is_renamed_flushed_recorded_and_restarted(#[fixture(pwsh_wrap)] _group: &Group) {
    // A marker of another name (an earlier rename) does not stop the rename.
    for marker in [None, Some("devvm-ffffffff")] {
        let log = boot_task(
            &Rename {
                marker,
                ..Rename::default()
            },
            DECIDE,
        );
        assert_eq!(
            log,
            [
                &format!("rename:{SEED_NAME}"),
                "flush",
                &format!("marker:{SEED_NAME}"),
                &format!("line:DEVVM-RENAMED={SEED_NAME}"),
                "shutdown:/r /f /t 0",
                "returned:True",
            ],
            "marker {marker:?}"
        );
    }
}

#[skuld::test]
fn a_rename_that_did_not_take_effect_fails_naming_the_rename_instead_of_restarting_again(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename {
            marker: Some(SEED_NAME),
            ..Rename::default()
        },
        DECIDE,
    );
    assert_eq!(
        log,
        [format!(
            "threw:the computer is still named DEVVM after the rename to {SEED_NAME} and a restart"
        )]
    );
}

#[skuld::test]
fn a_seed_without_a_local_hostname_fails_naming_it(#[fixture(pwsh_wrap)] _group: &Group) {
    for meta in ["{}", r#"{"local-hostname": ""}"#] {
        let log = boot_task(
            &Rename {
                meta,
                ..Rename::default()
            },
            DECIDE,
        );
        assert_eq!(log, ["threw:the seed's meta.json has no local-hostname"], "{meta}");
    }
}

#[skuld::test]
fn a_restart_is_requested_again_while_it_is_refused_as_not_ready_and_each_refusal_is_logged_once(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename {
            statuses: &[21, 1722, 21, 1190, 1722, 1190, 0],
            ..Rename::default()
        },
        RESTART,
    );
    let request = "shutdown:/r /f /t 0";
    let refused = |status: i32| format!("line:DEVVM-RESTART-REFUSED={status}");
    // Each refusal is followed by a wait before the next request; 1190 aborts the scheduled shutdown first.
    assert_eq!(
        log,
        [
            request,
            &refused(21),
            "sleep",
            request,
            &refused(1722),
            "sleep",
            request,
            "sleep",
            request,
            &refused(1190),
            "shutdown:/a",
            "sleep",
            request,
            "sleep",
            request,
            "shutdown:/a",
            "sleep",
            request,
            "returned",
        ]
    );
}

#[skuld::test]
fn a_shutdown_already_in_progress_counts_as_a_restart_that_was_accepted(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename {
            statuses: &[1115],
            ..Rename::default()
        },
        RESTART,
    );
    assert_eq!(log, ["shutdown:/r /f /t 0", "returned"]);
}

#[skuld::test]
fn any_other_refusal_of_the_restart_ends_the_boot_naming_the_status(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename {
            statuses: &[21, 5],
            ..Rename::default()
        },
        RESTART,
    );
    assert_eq!(
        log,
        [
            "shutdown:/r /f /t 0",
            "line:DEVVM-RESTART-REFUSED=21",
            "sleep",
            "shutdown:/r /f /t 0",
            "threw:shutdown.exe /r ended with status 5",
        ]
    );
}

const FAIL: &str = "Send-Failure 'the disk is gone'";
const WARNING: &str = "line:DEVVM-WARNING=the disk is gone";
const FINAL: &str = "line:DEVVM-BOOT-FAILED=the disk is gone";
/// A request for a restart that changes nothing when one is due.
const PROBE: &str = "shutdown:/r /t 315360000";

/// What `Send-Failure` does when the requests for a restart end with `statuses` and the one to take it back with `abort`.
fn failure(statuses: &[i32], abort: i32) -> Vec<String> {
    boot_task(
        &Rename {
            statuses,
            abort,
            ..Rename::default()
        },
        FAIL,
    )
}

/// `&[]`: `shutdown.exe` cannot be started, and throws.
#[skuld::test]
fn a_failure_is_only_a_warning_unless_windows_says_that_no_restart_is_due(#[fixture(pwsh_wrap)] _group: &Group) {
    for statuses in [&[1190][..], &[1115], &[5], &[-1073741502], &[]] {
        assert_eq!(failure(statuses, 0), [WARNING, PROBE], "{statuses:?}");
    }
}

#[skuld::test]
fn a_failure_with_no_restart_due_is_final_and_the_restart_asked_for_is_taken_back(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    assert_eq!(failure(&[0], 0), [WARNING, PROBE, "shutdown:/a", FINAL]);
}

#[skuld::test]
fn a_failure_is_only_a_warning_when_the_restart_asked_for_cannot_be_taken_back(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(failure(&[0], 1115), [WARNING, PROBE, "shutdown:/a"]);
}

#[skuld::test]
fn a_failure_asks_again_while_windows_is_not_ready_to_say(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(
        failure(&[21, 1722, 0], 0),
        [WARNING, PROBE, "sleep", PROBE, "sleep", PROBE, "shutdown:/a", FINAL]
    );
}

/// A root under the test's directory with the requests `a` and `b`, each holding `script.ps1`, `stdout`, `caller` and
/// `claim`; `Show-Left`, which logs the files left under the root as `left:<request>/<file> ...`; and `Show-Root`, which
/// logs the names in the root as `root:<name> ...`.
const STALE_REQUESTS: &str = r#"$root = Join-Path $dir 'eb'
foreach ($name in 'a', 'b') {
    $d = Join-Path $root $name
    [void][IO.Directory]::CreateDirectory($d)
    foreach ($file in 'script.ps1', 'stdout', 'caller', 'claim') { [IO.File]::WriteAllText((Join-Path $d $file), '') }
}
function Show-Root { $log.Add('root:' + ((Get-ChildItem -LiteralPath $root -Force | ForEach-Object Name | Sort-Object) -join ' ')) }
function Show-Left { $log.Add('left:' + ((Get-ChildItem -LiteralPath $root -Recurse -Force -File | ForEach-Object { $_.Directory.Name + '/' + $_.Name } | Sort-Object) -join ' ')) }
"#;

#[skuld::test]
fn a_leftover_request_with_a_held_file_is_a_warning_at_boot_and_the_other_requests_are_removed(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
$held = [IO.File]::Open((Join-Path $root 'a\stdout'), 'Open', 'Read', 'None')
try {{ Remove-StaleRequests $root }} finally {{ $held.Dispose() }}
Show-Left"#
        ),
    );
    // `a` keeps what a removal in the fixed order leaves of it: `caller`, `claim` and the held file. It is the next
    // sweep's. No pause: the boot does not wait on a request.
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].starts_with("line:DEVVM-WARNING=a leftover is still there after one try: ") && log[0].contains(r"eb\a"),
        "{log:?}"
    );
    assert_eq!(log[1], "left:a/caller a/claim a/stdout");
}

#[skuld::test]
fn a_leftover_request_whose_removal_throws_is_a_warning_at_boot_and_the_next_is_still_removed(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
function Remove-Request([string]$path, [switch]$Once) {{
    if ($path.EndsWith('a')) {{ throw 'access is denied' }}
    [IO.Directory]::Delete($path, $true)
}}
Remove-StaleRequests $root
Show-Left"#
        ),
    );
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].starts_with("line:DEVVM-WARNING=a leftover could not be removed: ")
            && log[0].contains("access is denied"),
        "{log:?}"
    );
    assert_eq!(log[1], "left:a/caller a/claim a/script.ps1 a/stdout");
}

/// A directory `target` beside the root (`$root` is set), holding `precious`; `Link` makes a junction to it at a path;
/// `Show-Target`, which logs `target:<names>` (where `$log` is), says what is left in it. A removal that goes through a
/// link empties `target`.
const LINK_TARGET: &str = r#"$target = Join-Path (Split-Path -Parent $root) 'target'
[void][IO.Directory]::CreateDirectory($target)
[IO.File]::WriteAllText((Join-Path $target 'precious'), '')
function Link([string]$path) { [void](New-Item -ItemType Junction -Path $path -Target $target) }
function Show-Target { $log.Add('target:' + ((Get-ChildItem -LiteralPath $target -Force | ForEach-Object Name) -join ' ')) }
"#;

#[skuld::test]
fn a_leftover_request_that_is_a_junction_is_unlinked_and_its_target_is_left_alone(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}{LINK_TARGET}
Link (Join-Path $root 'c')
Remove-StaleRequests $root
Show-Root; Show-Target"#
        ),
    );
    assert_eq!(log, ["root:", "target:precious"]);
}

#[skuld::test]
fn a_junction_inside_a_leftover_request_is_unlinked_and_its_target_is_left_alone(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}{LINK_TARGET}
Link (Join-Path $root 'a\link')
Remove-StaleRequests $root
Show-Root; Show-Target"#
        ),
    );
    assert_eq!(log, ["root:", "target:precious"]);
}

#[skuld::test]
fn a_stray_file_in_the_root_is_removed_and_one_that_is_held_is_a_warning(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
[IO.File]::WriteAllText((Join-Path $root 'stray'), '')
[IO.File]::WriteAllText((Join-Path $root 'held'), '')
$held = [IO.File]::Open((Join-Path $root 'held'), 'Open', 'Read', 'None')
try {{ Remove-StaleRequests $root }} finally {{ $held.Dispose() }}
Show-Root"#
        ),
    );
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].starts_with("line:DEVVM-WARNING=a leftover is still there after one try: ")
            && log[0].contains(r"eb\held"),
        "{log:?}"
    );
    assert_eq!(log[1], "root:held");
}

#[skuld::test]
fn a_read_only_file_of_a_leftover_request_is_removed(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
[IO.File]::SetAttributes((Join-Path $root 'a\script.ps1'), [IO.FileAttributes]::ReadOnly)
Remove-StaleRequests $root
Show-Root"#
        ),
    );
    assert_eq!(log, ["root:"]);
}

#[skuld::test]
fn leftover_requests_are_all_removed_when_nothing_holds_them_and_a_missing_root_is_nothing(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
Remove-StaleRequests $root
Remove-StaleRequests (Join-Path $root 'missing')
Show-Left"#
        ),
    );
    assert_eq!(log, ["left:"]);
}

#[skuld::test]
fn a_request_another_remover_finished_is_not_waited_for(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
# The other remover deletes the request between this one's look at it and its delete, which then fails as not found.
function Remove-Entry([string]$entry) {{
    [IO.Directory]::Delete([IO.Path]::GetDirectoryName($entry), $true)
    throw [IO.FileNotFoundException]::new('gone')
}}
Remove-Request (Join-Path $root 'a')
$log.Add('returned')"#
        ),
    );
    assert_eq!(log, ["returned"]);
}

/// A request `a` holding the file `f`, and a `Remove-Entry` that, on each of its first two calls, first removes what it
/// was asked to and then puts a new file `late<n>` beside it: a late runner's `CreateNew` of `claim`, which a removal
/// meets in any state. The second call is the removal of the last child of the directory `a`, so the directory is no
/// longer empty when it is deleted.
const LATE_CHILD: &str = r#"$a = Join-Path $root 'a'
[void][IO.Directory]::CreateDirectory($a)
[IO.File]::WriteAllText((Join-Path $a 'f'), '')
$script:calls = 0
$shipped = ${function:Remove-Entry}
function Remove-Entry([string]$entry) {
    & $shipped $entry
    if (++$script:calls -le 2) { [IO.File]::WriteAllText((Join-Path $a "late$($script:calls)"), '') }
}
function Show-Root { $log.Add('root:' + ((Get-ChildItem -LiteralPath $root -Recurse -Force | ForEach-Object { $_.FullName.Substring($_.FullName.IndexOf('\eb') + 4) } | Sort-Object) -join ' ')) }
"#;

#[skuld::test]
fn a_directory_that_gets_a_child_after_it_was_emptied_is_removed_on_the_retry(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"$root = Join-Path $dir 'eb'
{LATE_CHILD}
Remove-Request $a
$log.Add('returned'); Show-Root"#
        ),
    );
    assert_eq!(log, ["sleep", "returned", "root:"]);
}

#[skuld::test]
fn a_request_whose_claim_is_held_loses_its_caller_first_and_is_removed_when_the_hold_ends(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    // The pause is where the hold ends, so the retry is the second try and nothing is timed.
    let log = boot_task(
        &Rename::default(),
        r#"$root = Join-Path $dir 'eb'
$a = Join-Path $root 'a'
[void][IO.Directory]::CreateDirectory($a)
foreach ($file in 'caller', 'claim', 'stdout') { [IO.File]::WriteAllText((Join-Path $a $file), '') }
$held = [IO.File]::Open((Join-Path $a 'claim'), 'Open', 'Read', 'None')
function Start-Sleep { param([int]$Milliseconds)
    $log.Add('paused:' + ((Get-ChildItem -LiteralPath $a -Force | ForEach-Object Name | Sort-Object) -join ' '))
    $held.Dispose()
}
try { Remove-Request $a } finally { $held.Dispose() }
$log.Add('returned:' + [IO.Directory]::Exists($a))"#,
    );
    assert_eq!(log, ["paused:claim", "returned:False"]);
}

#[skuld::test]
fn a_directory_that_gets_a_child_after_it_was_emptied_is_left_for_the_next_sweep_when_tried_once(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"$root = Join-Path $dir 'eb'
{LATE_CHILD}
Remove-Request $a -Once
$log.Add('returned'); Show-Root"#
        ),
    );
    assert_eq!(log, ["returned", r"root:a a\late2"]);
}

#[skuld::test]
fn a_path_whose_attributes_cannot_be_read_reads_as_a_link_and_a_missing_one_does_not(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
# `|` is no name Windows reads: an I/O error, which is neither not-found nor a link.
$log.Add('unreadable:' + (Test-Link (Join-Path $root 'a|b')))
$log.Add('missing:' + (Test-Link (Join-Path $root 'missing')))
$log.Add('under a file:' + (Test-Link (Join-Path $root 'a\script.ps1\child')))
$log.Add('real:' + (Test-Link (Join-Path $root 'a')))"#
        ),
    );
    assert_eq!(
        log,
        ["unreadable:True", "missing:False", "under a file:False", "real:False"]
    );
}

#[skuld::test]
fn a_read_only_junction_is_unlinked_and_its_target_is_left_alone(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}{LINK_TARGET}
Link (Join-Path $root 'c')
attrib +r /l (Join-Path $root 'c')
Remove-StaleRequests $root
Show-Root; Show-Target"#
        ),
    );
    assert_eq!(log, ["root:", "target:precious"]);
}

#[skuld::test]
fn a_read_only_request_directory_is_removed(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
attrib +r (Join-Path $root 'a')
Remove-StaleRequests $root
Show-Root"#
        ),
    );
    assert_eq!(log, ["root:"]);
}

/// A request `a` holding `caller` and entries whose names Win32 changes (a trailing dot or space, a device name), made
/// under `\\?\`, where they exist. `Clean` removes them the same way; `Start-Sleep` fails the test: nothing here pauses.
const NORMALIZED: &str = r#"$root = Join-Path $dir 'eb'
$a = '\\?\' + (Join-Path $root 'a')
[void][IO.Directory]::CreateDirectory($a)
foreach ($name in 'caller', 'foo.', 'bar ', 'con', 'nul') { [IO.File]::WriteAllText("$a\$name", '') }
[void][IO.Directory]::CreateDirectory("$a\dir.")
[IO.File]::WriteAllText("$a\dir.\inner.", '')
function Clean { if ([IO.Directory]::Exists($a)) { [IO.Directory]::Delete($a, $true) } }
function Start-Sleep { throw 'the removal paused' }
function Show-Root { $log.Add('root:' + ((Get-ChildItem -LiteralPath $root -Force | ForEach-Object Name | Sort-Object) -join ' ')) }
"#;

#[skuld::test]
fn a_request_holding_entries_whose_names_windows_normalizes_is_removed_without_a_pause(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(ntfs_names)] _names: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{NORMALIZED}
try {{ Remove-Request (Join-Path $root 'a'); Show-Root }} finally {{ Clean }}"#
        ),
    );
    assert_eq!(log, ["root:"]);
}

#[skuld::test]
fn a_request_holding_entries_whose_names_windows_normalizes_is_removed_by_one_try(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(ntfs_names)] _names: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{NORMALIZED}
try {{ Remove-Request (Join-Path $root 'a') -Once; Show-Root }} finally {{ Clean }}"#
        ),
    );
    assert_eq!(log, ["root:"]);
}

#[skuld::test]
fn leftovers_whose_names_windows_normalizes_are_removed_at_boot_in_the_root_and_in_a_request(
    #[fixture(pwsh_wrap)] _group: &Group,
    #[fixture(ntfs_names)] _names: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{NORMALIZED}
$stray = '\\?\' + (Join-Path $root 'foo.')
$spaced = '\\?\' + (Join-Path $root 'baz ')
[IO.File]::WriteAllText($stray, '')
[void][IO.Directory]::CreateDirectory($spaced)
[IO.File]::WriteAllText("$spaced\con", '')
try {{ Remove-StaleRequests $root; Show-Root }} finally {{
    Clean
    if ([IO.File]::Exists($stray)) {{ [IO.File]::Delete($stray) }}
    if ([IO.Directory]::Exists($spaced)) {{ [IO.Directory]::Delete($spaced, $true) }}
}}"#
        ),
    );
    assert_eq!(log, ["root:"]);
}

#[skuld::test]
fn a_root_that_cannot_be_read_is_a_warning_and_only_a_root_that_is_not_there_is_quiet(
    #[fixture(pwsh_wrap)] _group: &Group,
) {
    let log = boot_task(
        &Rename::default(),
        &format!(
            r#"{STALE_REQUESTS}
# `|` is no name Windows reads: the root is neither listed nor reported as missing.
Remove-StaleRequests (Join-Path $root 'a|b')
$sid = '*' + [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
icacls $root /deny "${{sid}}:(RD)" | Out-Null
try {{ Remove-StaleRequests $root }} finally {{ icacls $root /remove:d $sid | Out-Null }}
Remove-StaleRequests (Join-Path $root 'missing')
Show-Left"#
        ),
    );
    assert_eq!(log.len(), 3, "{log:?}");
    for warning in &log[..2] {
        assert!(
            warning.starts_with("line:DEVVM-WARNING=the leftovers could not be listed: "),
            "{log:?}"
        );
    }
    assert_eq!(
        log[2],
        "left:a/caller a/claim a/script.ps1 a/stdout b/caller b/claim b/script.ps1 b/stdout"
    );
}

#[skuld::test]
fn a_removal_is_pending_only_for_an_entry_that_is_gone_or_open_elsewhere(#[fixture(pwsh_wrap)] _group: &Group) {
    let log = boot_task(
        &Rename::default(),
        r#"foreach ($hresult in 0x80070020, 0x80070021, 0x80070091, 0x80070005) {
    $failure = [IO.IOException]::new('x', $hresult)
    $wrapped = [Management.Automation.MethodInvocationException]::new('m', $failure)
    $log.Add(('{0:X8}: {1} {2}' -f $hresult, (Test-RemovalPending $failure), (Test-RemovalPending $wrapped)))
}
$log.Add('denied: ' + (Test-RemovalPending ([UnauthorizedAccessException]::new('x'))))
$log.Add('not found: ' + (Test-RemovalPending ([IO.FileNotFoundException]::new('x'))) + ' ' + (Test-RemovalPending ([IO.DirectoryNotFoundException]::new('x'))))"#,
    );
    assert_eq!(
        log,
        [
            "80070020: True True",
            "80070021: True True",
            "80070091: True True",
            "80070005: False False",
            "denied: False",
            "not found: True True",
        ]
    );
}

// The boot task's seed ================================================================================================

/// A disk as the boot task's `Get-Disk` lists it.
fn disk_object(path: &std::path::Path, size: usize, sector: usize) -> String {
    format!(
        "[pscustomobject]@{{ Path = {}; Size = [uint64]{size}; LogicalSectorSize = [uint32]{sector} }}",
        literal(&path.display().to_string())
    )
}

/// A disk the boot task's `Get-Disk` lists: a file of the test's holding `bytes`, with sectors of 512 bytes.
fn disk_of(dir: &std::path::Path, number: usize, bytes: &[u8]) -> String {
    let path = dir.join(format!("disk{number}"));
    std::fs::write(&path, bytes).unwrap();
    disk_object(&path, bytes.len(), 512)
}

/// [`read_seed_polled`] with `Get-Disk` listing files that hold `disks`, in order.
fn read_seed(disks: &[&[u8]]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let listed: Vec<String> = disks
        .iter()
        .enumerate()
        .map(|(number, bytes)| disk_of(dir.path(), number, bytes))
        .collect();
    read_seed_polled(dir.path(), &listed.join("; "), "")
}

/// `Read-Seed` of the boot task as shipped, polled twice for the seed's file names, with `get_disk` as the body of
/// `Get-Disk` and `between` run between the polls. Returns each line it sent as `sent:<line>`, then what the second
/// poll gave: `none`, or each file as `<name>=<hex>`; or `threw:<message>`.
fn read_seed_polled(dir: &std::path::Path, get_disk: &str, between: &str) -> Vec<String> {
    let task = write_shipped(dir, "boot-task.ps1");
    let names: Vec<String> = seed_members().iter().map(|(name, _)| literal(name)).collect();
    let script = r#"$ErrorActionPreference = 'Stop'
@@SHIPPED@@function Get-Disk { @@GET_DISK@@ }
function Send-Line([string]$Text) { [Console]::Out.WriteLine("sent:$Text") }
try {
    $unread = [Collections.Generic.HashSet[string]]::new()
    $files = Read-Seed @(@@NAMES@@) $unread
    @@BETWEEN@@
    $files = Read-Seed @(@@NAMES@@) $unread
    if ($null -eq $files) { 'none' } else { foreach ($name in $files.Keys) { "$name=$([Convert]::ToHexString($files[$name]).ToLowerInvariant())" } }
} catch { "threw:$($_.Exception.Message)" }
"#
    .replace("@@NAMES@@", &names.join(", "))
    .replace("@@GET_DISK@@", get_disk)
    .replace("@@BETWEEN@@", between)
    .replace(
        "@@SHIPPED@@",
        &shipped_functions(&task, &["Read-SeedArchive", "Read-Seed"]),
    );
    let output = run(&script, "none", None);
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The lines `read` sent, and the rest of it.
fn sent_and_read(read: Vec<String>) -> (Vec<String>, Vec<String>) {
    read.into_iter().partition(|line| line.starts_with("sent:"))
}

/// The image of the seed devvm writes for an instance.
fn seed_image() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let media = WindowsGuest
        .instance_seed(&RecordingHost::new(), &spec(dir.path(), 1))
        .unwrap()
        .media;
    std::fs::read(media.path).unwrap()
}

/// The files of the seed devvm writes, after its marker, in order.
fn seed_members() -> Vec<(String, Vec<u8>)> {
    seed_files(&spec(std::path::Path::new(""), 1))
        .unwrap()
        .into_iter()
        .map(|file| (file.name, file.bytes))
        .collect()
}

/// What [`read_seed`] prints for the seed devvm writes.
fn seed_read() -> Vec<String> {
    seed_members()
        .into_iter()
        .map(|(name, bytes)| format!("{name}={}", hex::encode(bytes)))
        .collect()
}

/// A ustar archive of `members`, padded as devvm's is, for archives devvm does not write.
fn archive(members: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, kind, bytes) in members {
        let mut header = tar::Header::new_ustar();
        header.set_path(name).unwrap();
        header.set_entry_type(*kind);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        builder.append(&header, *bytes).unwrap();
    }
    let mut image = builder.into_inner().unwrap();
    image.resize(image.len().next_multiple_of(1 << 20), 0);
    image
}

/// A member of an archive written by hand.
type Member = (String, EntryType, Vec<u8>);

/// [`archive`] of `marker`, a member named [`MARKER`], then `rest`.
fn archive_after(marker: (EntryType, &[u8]), rest: &[Member]) -> Vec<u8> {
    let mut members = vec![(MARKER, marker.0, marker.1)];
    members.extend(
        rest.iter()
            .map(|(name, kind, bytes)| (name.as_str(), *kind, bytes.as_slice())),
    );
    archive(&members)
}

#[skuld::test]
fn a_disk_that_cannot_be_opened_or_read_is_passed_over(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    // Opening a directory as a file is refused as an access denial.
    let refused = dir.path().join("refused");
    std::fs::create_dir(&refused).unwrap();
    let no_sectors = dir.path().join("no-sectors");
    std::fs::write(&no_sectors, [0; 512]).unwrap();
    let listed = [
        disk_object(&dir.path().join("absent"), 1 << 20, 512),
        disk_object(&refused, 1 << 20, 512),
        disk_of(dir.path(), 1, b""),
        disk_object(&no_sectors, 512, 0),
        disk_of(dir.path(), 2, &seed_image()),
    ];
    let (sent, files) = sent_and_read(read_seed_polled(dir.path(), &listed.join("; "), ""));
    assert_eq!(files, seed_read());
    // Each unreadable disk is named once, though both polls fail on it.
    assert_eq!(sent.len(), 4, "{sent:?}");
    for (disk, line) in ["absent", "refused", "disk1", "no-sectors"].iter().zip(&sent) {
        assert!(
            line.starts_with("sent:DEVVM-WARNING=the disk ") && line.contains(disk),
            "{sent:?}"
        );
    }
}

#[skuld::test]
fn a_seed_disk_that_cannot_be_opened_at_one_poll_is_read_at_the_next(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let image = seed_image();
    let early = dir.path().join("early");
    std::fs::write(&early, &image).unwrap();
    let late = dir.path().join("late");
    let appear = format!(
        "[IO.File]::Move({}, {})",
        literal(&early.display().to_string()),
        literal(&late.display().to_string())
    );
    let listed = disk_object(&late, image.len(), 512);
    let (sent, files) = sent_and_read(read_seed_polled(dir.path(), &listed, &appear));
    assert_eq!(files, seed_read());
    assert_eq!(sent.len(), 1, "{sent:?}");
}

#[skuld::test]
fn disks_of_the_seed_that_cannot_be_listed_at_one_poll_are_read_at_the_next(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let get_disk = format!(
        "if (-not $listable) {{ throw 'the provider failed' }}; {}",
        disk_of(dir.path(), 0, &seed_image())
    );
    let (sent, files) = sent_and_read(read_seed_polled(dir.path(), &get_disk, "$listable = $true"));
    assert_eq!(files, seed_read());
    assert_eq!(
        sent,
        ["sent:DEVVM-WARNING=the disks cannot be listed: the provider failed"]
    );
}

/// The archive is whole in the part that can be read, but the disk is not.
#[skuld::test]
fn a_seed_disk_read_only_in_part_gives_nothing(#[fixture(pwsh_wrap)] _group: &Group) {
    let dir = tempfile::tempdir().unwrap();
    let image = seed_image();
    let path = dir.path().join("short");
    std::fs::write(&path, &image).unwrap();
    let listed = disk_object(&path, image.len() * 2, 512);
    let (sent, files) = sent_and_read(read_seed_polled(dir.path(), &listed, ""));
    assert_eq!(files, ["none"]);
    assert_eq!(sent.len(), 1, "{sent:?}");
}

#[skuld::test]
fn the_boot_task_reads_back_each_file_of_the_seed_devvm_writes(#[fixture(pwsh_wrap)] _group: &Group) {
    assert_eq!(read_seed(&[&seed_image()]), seed_read());
}

/// The system disk and any other disk are passed over by their first sector.
#[skuld::test]
fn the_seed_is_the_disk_whose_archive_starts_with_the_marker(#[fixture(pwsh_wrap)] _group: &Group) {
    let other = archive(&[("other-archive", EntryType::Regular, b"")]);
    let mut prefixed = b"devvm-seed-not".to_vec();
    prefixed.resize(1 << 20, 0);
    assert_eq!(
        read_seed(&[&vec![0; 1 << 20], &other, &prefixed, &seed_image()]),
        seed_read()
    );
}

#[skuld::test]
fn without_a_disk_that_starts_with_the_marker_there_is_no_seed(#[fixture(pwsh_wrap)] _group: &Group) {
    let mut prefixed = b"devvm-seed-not".to_vec();
    prefixed.resize(4096, 0);
    assert_eq!(read_seed(&[&[0; 4096], &prefixed]), ["none"]);
    assert_eq!(read_seed(&[]), ["none"]);
}

/// A seed disk whose archive is not what devvm writes is an error: no part of it is applied.
#[skuld::test]
fn a_seed_whose_members_are_not_the_ones_devvm_writes_is_refused_naming_why(#[fixture(pwsh_wrap)] _group: &Group) {
    let members = seed_members();
    let regular: Vec<Member> = members
        .iter()
        .map(|(name, bytes)| (name.clone(), EntryType::Regular, bytes.clone()))
        .collect();
    let changed = |change: &dyn Fn(&mut Vec<Member>)| {
        let mut rest = regular.clone();
        change(&mut rest);
        archive_after((EntryType::Regular, b""), &rest)
    };
    let empty_marker = format!("threw:the seed's first member, {MARKER}, is not an empty file");
    let cases: [(&str, Vec<u8>, String); 7] = [
        (
            "a marker with contents",
            archive_after((EntryType::Regular, b"x"), &regular),
            empty_marker.clone(),
        ),
        (
            "a marker that is a directory",
            archive_after((EntryType::Directory, b""), &regular),
            empty_marker,
        ),
        (
            "a member devvm does not write",
            changed(&|rest| rest.push(("extra".to_owned(), EntryType::Regular, b"x".to_vec()))),
            "threw:the seed holds a member devvm does not write: extra".to_owned(),
        ),
        (
            "a member twice",
            changed(&|rest| rest.push(rest[1].clone())),
            format!("threw:the seed holds {} twice", members[1].0),
        ),
        (
            "a directory",
            changed(&|rest| {
                rest[0].1 = EntryType::Directory;
                rest[0].2.clear();
            }),
            format!("threw:the seed's member {} is not a file", members[0].0),
        ),
        (
            "a link",
            changed(&|rest| {
                rest[2].1 = EntryType::Symlink;
                rest[2].2.clear();
            }),
            format!("threw:the seed's member {} is not a file", members[2].0),
        ),
        (
            "a missing member",
            changed(&|rest| {
                rest.remove(0);
            }),
            format!("threw:the seed has no {}", members[0].0),
        ),
    ];
    for (what, image, said) in cases {
        assert_eq!(read_seed(&[&image]), [said], "{what}");
    }
}

/// An archive cut short, or with a member longer than the disk, is refused by the archive's reader.
#[skuld::test]
fn a_seed_whose_archive_is_damaged_is_refused(#[fixture(pwsh_wrap)] _group: &Group) {
    let mut long = seed_image();
    // The second member's size, 1 MiB in octal, and its header's checksum to match.
    long[512 + 124..512 + 136].copy_from_slice(b"00004000000\0");
    let mut header = tar::Header::new_old();
    header.as_mut_bytes().copy_from_slice(&long[512..1024]);
    header.set_cksum();
    long[512..1024].copy_from_slice(header.as_bytes());
    let mut cut = seed_image()[..1024].to_vec();
    cut.resize(4096, 0xff);
    for (what, image) in [("a member longer than the disk", long), ("a cut archive", cut)] {
        let read = read_seed(&[&image]);
        assert!(read.len() == 1 && read[0].starts_with("threw:"), "{what}: {read:?}");
    }
}

// The elevated helper's runner ========================================================================================

/// Compiles the native helper into `dir` as the bootstrap does, so a rendered runner there can load it.
fn compile_native_helper(dir: &std::path::Path) {
    compile_native_helper_with(dir, &inputs());
}

/// [`compile_native_helper`] of the helper as `inputs` render it.
fn compile_native_helper_with(dir: &std::path::Path, inputs: &AnswerInputs) {
    let source = write_shipped_with(dir, NATIVE_SOURCE, inputs);
    let compile = format!(
        "$ErrorActionPreference = 'Stop'; Add-Type -TypeDefinition (Get-Content -LiteralPath {} -Raw) -OutputAssembly {}",
        literal(&source.display().to_string()),
        literal(&dir.join(NATIVE_DLL).display().to_string())
    );
    let built = run_windows_powershell(&compile);
    assert_eq!(built.status.code(), Some(0), "{}", shown(&built));
}

/// The native helper, compiled once per test run: compiling takes seconds, and every runner test needs it.
struct NativeHelper(tempfile::TempDir);

#[skuld::fixture(scope = process)]
fn native_helper(#[fixture(pwsh_wrap)] _group: &Group) -> Result<NativeHelper, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("cannot create a temp dir: {e}"))?;
    compile_native_helper(dir.path());
    Ok(NativeHelper(dir))
}

/// The runner as the answer disk has it, with `root` as the requests' root, written to `dir/eb-runner.ps1` beside a
/// copy of the native helper, where the runner finds it.
fn write_runner(helper: &NativeHelper, dir: &std::path::Path, root: &std::path::Path) -> std::path::PathBuf {
    std::fs::copy(helper.0.path().join(NATIVE_DLL), dir.join(NATIVE_DLL)).unwrap();
    let mut values = super::values(&inputs());
    values.iter_mut().find(|(name, _)| *name == "EB_ROOT").unwrap().1 = root.display().to_string();
    let files = disk_files(
        &[TEMPLATES
            .iter()
            .find(|(name, _)| *name == "eb-runner.ps1")
            .copied()
            .unwrap()],
        &values,
    )
    .unwrap();
    let path = dir.join("eb-runner.ps1");
    std::fs::write(&path, &files[0].bytes).unwrap();
    path
}

/// What a request's caller file says in [`run_runner`].
#[derive(Clone, Copy)]
enum Caller {
    /// The process that runs the test script, which is alive.
    Alive,
    /// The id of that process with another start time: ended.
    Ended,
    /// No caller file.
    Missing,
}

/// The id of a request that is not in the root: a runner started for it only sweeps.
const NO_REQUEST: &str = "00000000000000000000000000000000";

/// The id of a request a runner is started for.
const REQUEST: &str = "abcdefabcdefabcdefabcdefabcdefab";

/// A file of the request `request` that is open to nobody else until the removal first pauses.
struct Held<'a> {
    request: &'a str,
    file: &'a str,
}

/// What [`run_runner`] saw.
struct RunnerRun {
    /// The names left in the root, sorted.
    left: Vec<String>,
    /// The names in the held request at the removal's first pause, sorted: where the removal that failed on the held file
    /// had got to. Empty if it never paused.
    at_first_pause: Vec<String>,
    /// The names in the directory `target` beside the root, sorted, when the test made one: what a junction in the root
    /// points at.
    target: Vec<String>,
    /// Every file under the root, as a path from it, sorted.
    files: Vec<String>,
    /// What the runner and the script wrote on standard error.
    stderr: String,
}

/// A runner started for the request `id` when the root held `requests`: each a name, its caller and the other files it
/// holds. The runner runs in the test's own PowerShell, whose `Start-Sleep` is replaced by a function: with `held`, the
/// file is open to nobody else until the first pause, and the pause says what the request holds then.
fn run_runner(helper: &NativeHelper, id: &str, requests: &[(&str, Caller, &[&str])], held: Option<Held>) -> RunnerRun {
    run_runner_with(helper, id, requests, held, "", "")
}

/// [`run_runner`] with `setup`, PowerShell run once the requests are made, and `teardown`, run after the runner whatever
/// it did: `$root` is the root, `$target` a directory `target` beside it that [`RunnerRun::target`] reports.
fn run_runner_with(
    helper: &NativeHelper,
    id: &str,
    requests: &[(&str, Caller, &[&str])],
    held: Option<Held>,
    setup: &str,
    teardown: &str,
) -> RunnerRun {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("eb");
    let runner = write_runner(helper, dir.path(), &root);
    let mut script = format!(
        "$ErrorActionPreference = 'Stop'
$root = {}
$self = [Diagnostics.Process]::GetCurrentProcess()
function Make([string]$name, $caller, [string[]]$files) {{
    $d = Join-Path $root $name
    [void][IO.Directory]::CreateDirectory($d)
    foreach ($file in $files) {{ [IO.File]::WriteAllText((Join-Path $d $file), '') }}
    if ($null -ne $caller) {{ [IO.File]::WriteAllText((Join-Path $d 'caller'), $caller) }}
}}
",
        literal(&root.display().to_string())
    );
    for (name, caller, files) in requests {
        let caller = match caller {
            Caller::Alive => "\"$($self.Id) $($self.StartTime.ToUniversalTime().Ticks)\"",
            Caller::Ended => "\"$($self.Id) 1\"",
            Caller::Missing => "$null",
        };
        let files = files.iter().map(|file| literal(file)).collect::<Vec<_>>().join(", ");
        script.push_str(&format!("Make {} {caller} @({files})\n", literal(name)));
    }
    script.push_str("[void][IO.Directory]::CreateDirectory($root)\n");
    script.push_str(setup);
    script.push('\n');
    if let Some(Held { request, file }) = held {
        script.push_str(&format!(
            "$global:requestDir = Join-Path $root {}
$global:held = [IO.File]::Open((Join-Path $global:requestDir {}), 'Open', 'Read', 'None')
function global:Start-Sleep {{ param($Milliseconds)
    if ($global:held) {{
        $names = Get-ChildItem -LiteralPath $global:requestDir -Force | ForEach-Object Name | Sort-Object
        [Console]::Out.WriteLine('PAUSE ' + ($names -join ' '))
        $global:held.Dispose(); $global:held = $null
    }}
}}
",
            literal(request),
            literal(file)
        ));
    }
    script.push_str(&format!(
        "$global:LASTEXITCODE = 0
try {{
    & {} {}
    if ($LASTEXITCODE -ne 0) {{ throw \"the runner ended with $LASTEXITCODE\" }}
}} finally {{
    {teardown}
}}
Get-ChildItem -LiteralPath $root -Force | ForEach-Object Name | Sort-Object
Get-ChildItem -LiteralPath $root -Recurse -Force -File | ForEach-Object {{ 'FILE ' + $_.FullName.Substring($_.FullName.IndexOf('\\eb\\') + 4) }} | Sort-Object
$target = Join-Path (Split-Path -Parent $root) 'target'
if (Test-Path -LiteralPath $target) {{ 'TARGET ' + ((Get-ChildItem -LiteralPath $target -Force | ForEach-Object Name | Sort-Object) -join ' ') }}
",
        literal(&runner.display().to_string()),
        literal(id)
    ));
    let output = run(&script, "none", None);
    assert_eq!(output.status.code(), Some(0), "{}", shown(&output));
    let (mut left, mut at_first_pause, mut target, mut files) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for line in String::from_utf8_lossy(&output.stdout).lines().map(str::trim) {
        if let Some(names) = line.strip_prefix("PAUSE") {
            at_first_pause = names.split_whitespace().map(str::to_owned).collect();
        } else if let Some(names) = line.strip_prefix("TARGET") {
            target = names.split_whitespace().map(str::to_owned).collect();
        } else if let Some(file) = line.strip_prefix("FILE ") {
            files.push(file.to_owned());
        } else {
            left.push(line.to_owned());
        }
    }
    RunnerRun {
        left,
        at_first_pause,
        target,
        files,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// [`run_runner`] with nothing held: the names left in the root.
fn after_runner(helper: &NativeHelper, id: &str, requests: &[(&str, Caller, &[&str])]) -> Vec<String> {
    run_runner(helper, id, requests, None).left
}

#[skuld::test]
fn the_runners_sweep_removes_requests_and_unpublished_requests_whose_caller_ended_and_no_runner_holds(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let left = after_runner(
        helper,
        NO_REQUEST,
        &[
            ("ended", Caller::Ended, &["script.ps1"]),
            ("ended.tmp", Caller::Ended, &["script.ps1"]),
            // What a caller's withdrawal leaves when it dies: its own claim, which nothing holds.
            ("withdrawn", Caller::Ended, &["script.ps1", "claim"]),
            ("alive", Caller::Alive, &["script.ps1"]),
            ("alive.tmp", Caller::Alive, &["script.ps1"]),
            // Made but not yet given its caller: a caller still building it, or one that died in between, which nothing
            // tells apart.
            ("building.tmp", Caller::Missing, &["script.ps1"]),
        ],
    );
    assert_eq!(left, ["alive", "alive.tmp", "building.tmp"]);
}

#[skuld::test]
fn the_runner_removes_the_request_it_served_as_its_last_act(#[fixture(native_helper)] helper: &NativeHelper) {
    // The caller ended, so the runner serves nothing and answers nobody: it claims the request and removes it.
    assert_eq!(
        after_runner(
            helper,
            REQUEST,
            &[(REQUEST, Caller::Ended, &["script.ps1"]), ("alive", Caller::Alive, &[])]
        ),
        ["alive"]
    );
}

#[skuld::test]
fn the_sweep_takes_a_published_request_whose_caller_file_is_gone(#[fixture(native_helper)] helper: &NativeHelper) {
    // What a removal that stopped part way leaves: no caller file reads as an ended caller.
    let left = after_runner(
        helper,
        NO_REQUEST,
        &[
            ("partly", Caller::Missing, &["script.ps1", "stdout", "claim"]),
            ("emptied", Caller::Missing, &[]),
        ],
    );
    assert_eq!(left, Vec::<String>::new());
}

#[skuld::test]
fn a_late_runner_on_a_request_whose_caller_and_claim_are_gone_removes_it_and_does_not_wait(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    // The state a removal leaves just before it ends the directory: the runner has no caller to wait on.
    assert_eq!(
        after_runner(helper, REQUEST, &[(REQUEST, Caller::Missing, &["script.ps1"])]),
        Vec::<String>::new()
    );
}

#[skuld::test]
fn a_late_runner_on_a_request_whose_claim_is_there_leaves_it(#[fixture(native_helper)] helper: &NativeHelper) {
    // The claim a caller made to withdraw the request, or a runner's: the request is not this runner's.
    assert_eq!(
        after_runner(helper, REQUEST, &[(REQUEST, Caller::Alive, &["script.ps1", "claim"])]),
        [REQUEST]
    );
}

#[skuld::test]
fn the_sweep_tries_a_held_request_once_and_leaves_it_for_the_next_sweep(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let run = run_runner(
        helper,
        NO_REQUEST,
        &[(
            "swept",
            Caller::Ended,
            &["claim", "done", "exit", "read", "script.ps1", "stdout"],
        )],
        Some(Held {
            request: "swept",
            file: "stdout",
        }),
    );
    // The sweep tries once and does not wait on another request: what is left is the next sweep's.
    assert_eq!(run.at_first_pause, Vec::<String>::new());
    assert_eq!(run.left, ["swept"]);
}

#[skuld::test]
fn the_runners_last_removal_removes_the_caller_and_the_claim_after_every_other_file(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let run = run_runner(
        helper,
        REQUEST,
        &[(
            REQUEST,
            Caller::Ended,
            &["done", "exit", "read", "script.ps1", "stdout"],
        )],
        Some(Held {
            request: REQUEST,
            file: "stdout",
        }),
    );
    // The runner makes its own claim and closes it before the removal.
    assert_eq!(run.at_first_pause, ["caller", "claim", "stdout"]);
    assert_eq!(run.left, Vec::<String>::new());
}

/// A runner started for `id` over `requests`, with [`LINK_TARGET`] and then `setup` run once they are made.
fn run_runner_with_target(
    helper: &NativeHelper,
    id: &str,
    requests: &[(&str, Caller, &[&str])],
    setup: &str,
) -> RunnerRun {
    run_runner_with(helper, id, requests, None, &format!("{LINK_TARGET}{setup}"), "")
}

/// The request `ended`: its caller has ended, and it holds a claim nobody holds.
const ENDED_REQUEST: [(&str, Caller, &[&str]); 1] = [("ended", Caller::Ended, &["script.ps1", "claim"])];

#[skuld::test]
fn the_sweep_unlinks_a_junction_in_the_root_and_leaves_its_target_alone(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let run = run_runner_with_target(helper, NO_REQUEST, &ENDED_REQUEST, "Link (Join-Path $root 'linked')");
    assert_eq!(run.left, Vec::<String>::new());
    assert_eq!(run.target, ["precious"]);
}

#[skuld::test]
fn the_sweep_unlinks_a_junction_inside_a_request_and_leaves_its_target_alone(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let run = run_runner_with_target(
        helper,
        NO_REQUEST,
        &ENDED_REQUEST,
        "Link (Join-Path $root 'ended/link')",
    );
    assert_eq!(run.left, Vec::<String>::new());
    assert_eq!(run.target, ["precious"]);
}

#[skuld::test]
fn the_runners_last_removal_unlinks_a_junction_in_its_request_and_leaves_its_target_alone(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    let run = run_runner_with_target(
        helper,
        REQUEST,
        &[(REQUEST, Caller::Ended, &["script.ps1"])],
        &format!("Link (Join-Path $root '{REQUEST}/link')"),
    );
    assert_eq!(run.left, Vec::<String>::new());
    assert_eq!(run.target, ["precious"]);
}

#[skuld::test]
fn the_sweep_removes_what_is_in_the_root_but_a_request_a_file_and_a_name_windows_normalizes(
    #[fixture(native_helper)] helper: &NativeHelper,
    #[fixture(ntfs_names)] _names: &Group,
) {
    // Made under `\\?\`, where a trailing dot exists.
    let run = run_runner_with_target(
        helper,
        NO_REQUEST,
        &[("alive", Caller::Alive, &["script.ps1"])],
        r#"[IO.File]::WriteAllText((Join-Path $root 'stray'), '')
[IO.File]::WriteAllText('\\?\' + (Join-Path $root 'foo.'), '')
[void][IO.Directory]::CreateDirectory('\\?\' + (Join-Path $root 'ended.'))
[IO.File]::WriteAllText('\\?\' + (Join-Path $root 'ended.\caller'), "$($self.Id) 1")
[IO.File]::WriteAllText('\\?\' + (Join-Path $root 'ended.\con'), '')"#,
    );
    assert_eq!(run.left, ["alive"]);
}

#[skuld::test]
fn the_sweep_unlinks_a_file_link_in_the_root_and_leaves_its_target_alone(
    #[fixture(native_helper)] helper: &NativeHelper,
    #[fixture(symlinks)] _group: &Group,
) {
    let run = run_runner_with_target(
        helper,
        NO_REQUEST,
        &ENDED_REQUEST,
        "New-Item -ItemType SymbolicLink -Path (Join-Path $root 'filelink') -Target (Join-Path $target 'precious') | Out-Null",
    );
    assert_eq!(run.left, Vec::<String>::new());
    assert_eq!(run.target, ["precious"]);
}

#[skuld::test]
fn the_sweep_leaves_a_request_whose_claim_is_held_by_a_runner(#[fixture(native_helper)] helper: &NativeHelper) {
    let run = run_runner(
        helper,
        NO_REQUEST,
        &[("served", Caller::Ended, &["script.ps1", "claim"])],
        Some(Held {
            request: "served",
            file: "claim",
        }),
    );
    // Not even the files before the claim are removed: nothing of a served request is touched.
    assert_eq!(run.files, [r"served\caller", r"served\claim", r"served\script.ps1"]);
    assert_eq!(run.left, ["served"]);
}

#[skuld::test]
fn a_request_the_runner_may_not_delete_is_a_warning_and_the_runner_still_ends_well(
    #[fixture(native_helper)] helper: &NativeHelper,
) {
    // A real denial: `script.ps1` and the request's directory deny deleting to the user, which is how a file the user may
    // not delete looks to the runner.
    let sid = r#"$sid = '*' + [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$request = Join-Path $root 'abcdefabcdefabcdefabcdefabcdefab'"#;
    let run = run_runner_with(
        helper,
        REQUEST,
        &[(REQUEST, Caller::Ended, &["script.ps1"])],
        None,
        &format!(
            r#"{sid}
icacls (Join-Path $request 'script.ps1') /deny "${{sid}}:(DE)" | Out-Null
icacls $request /deny "${{sid}}:(DC)" | Out-Null"#
        ),
        &format!(
            r#"{sid}
icacls (Join-Path $request 'script.ps1') /remove:d $sid | Out-Null
icacls $request /remove:d $sid | Out-Null"#
        ),
    );
    assert!(
        run.stderr.contains("devvm: the elevated runner could not remove") && run.stderr.contains("denied"),
        "{}",
        run.stderr
    );
    assert_eq!(run.left, [REQUEST]);
    assert!(
        run.files.iter().any(|file| file.ends_with("script.ps1")),
        "{:?}",
        run.files
    );
}
