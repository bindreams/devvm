use quick_xml::Reader;
use quick_xml::events::Event;

use super::{
    ANSWER_FILE, AnswerInputs, DEVVM_DIR, DRIVE_LETTERS, DRIVE_LOGS, NATIVE_DLL, NATIVE_SOURCE, TEMPLATES,
    WINPE_FAILED, answer_disk_files, answer_file, definition_hash, definition_hash_of, disk_files, log_files,
    probe_inputs, render, template, values,
};
use crate::backend::VIRTIO_SERIAL_PORT;
use crate::guest::GuestOs;
use crate::guest::windows::WindowsGuest;
use crate::guest::windows::elevate::{self, caller_script};
use crate::guest::windows::pins::{Pin, VIRTIO_WIN, all, tools};
use crate::guest::windows::seed;
use crate::guest::windows::wrap::{BROKER_EXE, PWSH_EXE, literal};
use crate::media::SeedFile;
use crate::media::archive::MARKER;
use crate::recipe::ProductKey;
use crate::{Arch, ErrorKind};

const PASSWORD: &str = "SENTINEL-Pw-1";

/// The bootstrap's call of `install`, whose warning gate `templates_pwsh_tests.rs` runs.
const INSTALL: &str = "Install-Broker \"$work\\ssh-broker.exe\"";

pub(super) fn inputs() -> AnswerInputs<'static> {
    AnswerInputs {
        arch: Arch::Amd64,
        password: PASSWORD,
        image_index: 2,
        language: "de-DE",
        time_zone: "UTC",
        evaluation: true,
        product_key: None,
    }
}

/// The raw text of a template, as the repository holds it.
fn raw(name: &str) -> &'static str {
    TEMPLATES
        .iter()
        .find(|(template, _)| *template == name)
        .unwrap_or_else(|| panic!("no template {name}"))
        .1
}

/// The text of a file of the answer disk.
fn rendered(name: &str) -> String {
    rendered_with(name, &inputs())
}

/// [`rendered`] for other inputs.
fn rendered_with(name: &str, inputs: &AnswerInputs) -> String {
    let files = answer_disk_files(inputs).unwrap();
    let file = files
        .iter()
        .find(|file| file.name == name)
        .unwrap_or_else(|| panic!("the answer disk has no {name}"));
    String::from_utf8(file.bytes.clone()).unwrap()
}

/// Where `needle` is in `text`; the test fails naming both when it is not.
fn at(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` is not in:\n{text}"))
}

fn assert_before(text: &str, first: &str, second: &str) {
    assert!(
        at(text, first) < at(text, second),
        "`{first}` must come before `{second}`"
    );
}

/// The lines of a batch file that run something: its `rem` lines say things, they do not do them.
fn commands(batch: &str) -> String {
    batch
        .lines()
        .filter(|line| !line.starts_with("rem "))
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

fn section<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = at(text, from);
    let rest = &text[start..];
    &rest[..rest[from.len()..].find(to).map_or(rest.len(), |end| end + from.len())]
}

// The answer file =====================================================================================================

#[skuld::test]
fn the_answer_file_renders_deterministically_and_escapes_xml() {
    let hostile = AnswerInputs {
        arch: Arch::Amd64,
        password: "a<b>&\"c'd]]>",
        image_index: 3,
        language: "x<y",
        time_zone: "t&z",
        evaluation: false,
        product_key: None,
    };
    let text = answer_file(&hostile).unwrap();
    assert_eq!(
        text,
        answer_file(&hostile).unwrap(),
        "the same inputs render the same file"
    );
    assert_eq!(
        text.matches("a&lt;b&gt;&amp;&quot;c&apos;d]]&gt;").count(),
        2,
        "user and autologon"
    );
    assert!(!text.contains("a<b>"), "the password is escaped");
    assert!(text.contains("<UILanguage>x&lt;y</UILanguage>"));
    assert!(text.contains("<TimeZone>t&amp;z</TimeZone>"));
    // The computer name is not the answer file's: the boot task names each instance at its first boot.
    assert!(!text.contains("ComputerName"));
    assert!(text.contains("<Key>/IMAGE/INDEX</Key>") && text.contains("<Value>3</Value>"));
    assert!(!text.contains("@@"), "every placeholder is filled");

    // The result is well-formed XML.
    let mut reader = Reader::from_str(&text);
    loop {
        match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => panic!("the answer file is not XML: {e}\n{text}"),
        }
    }
}

const KEY: &str = "AB12C-DE34F-GH56J-KL78M-NP90Q";

#[skuld::test]
fn a_keyed_edition_has_a_product_key_that_setup_never_asks_for_and_an_evaluation_has_none() {
    let key = ProductKey::parse(KEY).unwrap();
    let keyed = AnswerInputs {
        evaluation: false,
        product_key: Some(&key),
        ..inputs()
    };
    let text = answer_file(&keyed).unwrap();
    let windows_pe = section(&text, "pass=\"windowsPE\"", "<settings");
    let user_data = section(windows_pe, "<UserData>", "</UserData>");
    assert!(
        user_data.contains("<ProductKey>"),
        "the key is in the windowsPE UserData: {user_data}"
    );
    let product_key = section(user_data, "<ProductKey>", "</ProductKey>");
    assert!(product_key.contains(&format!("<Key>{KEY}</Key>")), "{product_key}");
    assert!(product_key.contains("<WillShowUI>Never</WillShowUI>"), "{product_key}");
    assert!(user_data.contains("<AcceptEula>true</AcceptEula>"));
    assert_eq!(text.matches(KEY).count(), 1, "nowhere else");
    assert!(!text.contains("@@"));
    let mut reader = Reader::from_str(&text);
    while !matches!(reader.read_event(), Ok(Event::Eof)) {}

    let text = answer_file(&inputs()).unwrap();
    assert!(
        !text.contains("ProductKey"),
        "an evaluation edition has no ProductKey: {text}"
    );
    assert!(!text.contains(KEY));
}

#[skuld::test]
fn the_product_key_is_written_to_the_answer_file_and_to_no_other_file_of_the_answer_disk() {
    let key = ProductKey::parse(KEY).unwrap();
    let files = answer_disk_files(&AnswerInputs {
        evaluation: false,
        product_key: Some(&key),
        ..inputs()
    })
    .unwrap();
    let holders: Vec<&str> = files
        .iter()
        .filter(|file| String::from_utf8_lossy(&file.bytes).contains(KEY))
        .map(|file| file.name.as_str())
        .collect();
    assert_eq!(holders, [ANSWER_FILE]);
}

#[skuld::test]
fn the_answer_file_names_no_disk_id_and_no_windowspe_driver_paths_and_offline_servicing_has_them() {
    let text = answer_file(&inputs()).unwrap();
    assert!(
        !text.contains("DiskID") && !text.contains("DiskConfiguration"),
        "Windows numbers the disks"
    );
    let windows_pe = section(&text, "pass=\"windowsPE\"", "<settings");
    assert!(
        !windows_pe.contains("DriverPaths") && !windows_pe.contains("PnpCustomizationsWinPE"),
        "with drvload they fail Setup"
    );
    let offline = section(&text, "pass=\"offlineServicing\"", "<settings");
    assert!(offline.contains("PnpCustomizationsNonWinPE"));
    assert!(offline.contains(r"viostor\w11\amd64") && offline.contains(r"NetKVM\w11\amd64"));
    let specialize = section(&text, "pass=\"specialize\"", "<settings");
    assert!(specialize.contains(r"NetKVM\w11\amd64"), "and the specialize pass");
    assert!(text.contains("<InstallToAvailablePartition>true</InstallToAvailablePartition>"));
}

#[skuld::test]
fn the_windows_partition_of_winpe_cmd_takes_the_rest_of_the_disk() {
    let winpe = commands(&rendered("winpe.cmd"));
    let layout: Vec<&str> = winpe.lines().filter(|line| line.contains("create partition")).collect();
    assert_eq!(layout.len(), 3, "{layout:?}");
    assert!(layout[0].contains("efi") && layout[1].contains("msr"));
    assert!(
        layout[2].starts_with("echo create partition primary>>") && !layout[2].contains("size"),
        "the Windows partition takes the rest of the disk"
    );
}

#[skuld::test]
fn the_answer_file_logs_on_the_account_without_a_logon_count() {
    let text = answer_file(&inputs()).unwrap();
    assert!(!text.contains("LogonCount"));
    assert_eq!(text.matches("<Group>Administrators</Group>").count(), 1);
    assert!(text.contains("<Name>user</Name>"));
}

#[skuld::test]
fn the_specialize_marker_goes_to_the_com1_device_not_to_a_path_in_the_drive_root() {
    let text = answer_file(&inputs()).unwrap();
    assert!(text.contains(r"echo DEVVM-PROGRESS=specialize)&gt;\\.\COM1"), "{text}");
    assert!(
        !text.contains(r"&gt;\.\COM1"),
        "the device is written with two leading backslashes: one names a file in the root of the current drive"
    );
}

#[skuld::test]
fn every_serial_marker_starts_with_a_line_end_so_that_bytes_before_it_are_not_its_line() {
    let text = answer_file(&inputs()).unwrap();
    assert!(text.contains("(echo.&amp;echo DEVVM-PROGRESS=specialize)"), "{text}");
    assert!(rendered("lib.ps1").contains(r#"$com.Write("`n" + $line + "`n")"#));
}

#[skuld::test]
fn the_driver_paths_name_the_virtio_cd_on_every_letter_in_both_passes() {
    let text = answer_file(&inputs()).unwrap();
    for pass in ["offlineServicing", "specialize"] {
        let paths = section(&text, &format!("pass=\"{pass}\""), "<settings");
        for letter in DRIVE_LETTERS.chars() {
            for driver in ["viostor", "NetKVM"] {
                let path = format!("<Path>{letter}:\\{driver}\\w11\\amd64</Path>");
                assert!(paths.contains(&path), "{pass}: {path}");
            }
        }
        let keys: Vec<&str> = paths
            .split("wcm:keyValue=\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(keys.len(), DRIVE_LETTERS.len() * 2, "{pass}");
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len(), "{pass}: a key names one path");
    }
}

// winpe.cmd ===========================================================================================================

#[skuld::test]
fn winpe_cmd_finds_the_answer_disk_and_the_virtio_cd_by_file_not_by_letter_and_picks_the_system_disk_without_reading_diskpart_text()
 {
    let winpe = rendered("winpe.cmd");
    // The virtio CD is found by a file it holds, over every letter that can be a volume; WinPE can give the answer disk C:.
    assert!(winpe.contains(r"if exist %%d:\viostor\w11\amd64\viostor.inf set VIRTIO=%%d:"));
    assert!(winpe.contains("for %%d in (C D E F G H I J K"));
    // The answer disk is where the script is, and the answer file finds the script by itself.
    assert!(winpe.contains("%~dp0logs"));
    let answer = answer_file(&inputs()).unwrap();
    assert!(answer.contains(r"if exist %d:\winpe.cmd call %d:\winpe.cmd"));
    // The system disk is the first disk that does not hold the answer disk's volume label; no word or unit of diskpart's
    // is read, and no tool WinPE lacks.
    assert!(winpe.contains("detail disk") && winpe.contains("CIDATA"));
    let ran = commands(&winpe);
    assert!(!ran.contains("findstr") && !ran.contains(" GB") && !ran.contains("Disk 1"));
    // No drive letter is a literal: the volumes are found, never assumed.
    for forbidden in ["D:\\", "E:\\", "F:\\", "set DISK=1", "select disk 1"] {
        assert!(!ran.contains(forbidden), "{forbidden}");
    }
    // The partition is made before Setup looks, and the loop that waits for the disk ends only when it shows.
    assert_before(&winpe, "drvload", "create partition efi");
    assert!(!winpe.contains("TRIES% GTR") && !winpe.contains("TRIES% EQU"));
}

#[skuld::test]
fn winpe_cmd_is_written_with_crlf_and_names_the_logs_the_host_reads() {
    let winpe = rendered("winpe.cmd");
    assert!(
        !winpe.replace("\r\n", "").contains('\n'),
        "a bare line feed breaks cmd's labels"
    );
    assert!(winpe.contains("\r\n"));
    // Named files only: the main log goes to the folder the host reads.
    assert!(winpe.contains(r"logs\winpe.log"));
    assert!(log_files().contains(&"logs/winpe.log".to_owned()));
}

#[skuld::test]
fn every_drive_has_its_own_log_names_so_that_no_copy_overwrites_another() {
    let winpe = rendered("winpe.cmd");
    // The copy goes to `<letter>-<name>`: WinPE's own setupapi.dev.log (on X:) and the installed image's (on C:) are two
    // files, and the host can read both.
    for log in DRIVE_LOGS {
        assert!(winpe.contains(&format!(" %1-{log}\r\n")), "{log}");
        assert!(
            !winpe.contains(&format!(" {log}\r\n")),
            "{log} is copied to a name that every drive shares"
        );
    }
    let names = log_files();
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len());
    for letter in std::iter::once('X').chain(DRIVE_LETTERS.chars()) {
        for log in DRIVE_LOGS {
            let name = format!("logs/{letter}-{log}");
            assert!(names.contains(&name), "{name}");
        }
    }
    assert_eq!(names.len(), 1 + (1 + DRIVE_LETTERS.len()) * DRIVE_LOGS.len());
}

#[skuld::test]
fn winpe_cmd_stops_with_a_named_marker_when_drvload_or_diskpart_fails() {
    let winpe = rendered("winpe.cmd");
    let lines: Vec<&str> = winpe.lines().collect();
    let next_after = |prefix: &str| {
        let at = lines
            .iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` in:\n{winpe}"));
        lines[at + 1]
    };
    // The status, never drvload's or diskpart's text (it is localized).
    assert_eq!(next_after("drvload %VIRTIO%"), "if errorlevel 1 goto drvloadfailed");
    assert_eq!(
        next_after(r"diskpart /s %W%\devvm-part.txt"),
        "if errorlevel 1 goto partitionfailed"
    );
    assert_before(&winpe, "if errorlevel 1 goto partitionfailed", "winpe.cmd done");
    for (label, what) in [
        (":drvloadfailed", "drvload"),
        (":partitionfailed", "diskpart"),
        (":novirtio", "no virtio CD"),
    ] {
        let body = section(&winpe, label, "exit /b");
        assert!(body.contains(&format!("{WINPE_FAILED}={what}")), "{label}: {body}");
        assert!(body.contains(r#">> "%LOG%""#), "{label} logs where the host reads");
        assert!(
            winpe[at(&winpe, label) + body.len()..].starts_with("exit /b 1"),
            "{label} ends the script with a failure"
        );
    }
}

#[skuld::test]
fn one_drive_letter_constant_fills_every_list_of_letters() {
    assert!(!DRIVE_LETTERS.contains('X'), "X is WinPE's own drive");
    assert!(DRIVE_LETTERS.chars().all(|letter| letter.is_ascii_uppercase()));
    assert!(DRIVE_LETTERS.starts_with('C'), "A and B are floppies");
    let spaced = DRIVE_LETTERS.chars().map(String::from).collect::<Vec<_>>().join(" ");
    let winpe = rendered("winpe.cmd");
    assert!(winpe.contains(&format!("for %%d in ({spaced}) do if exist %%d:\\viostor")));
    assert!(winpe.contains(&format!("for %%d in (X {spaced}) do call :drive %%d")));
    assert!(
        answer_file(&inputs())
            .unwrap()
            .contains(&format!("for %d in ({spaced}) do @if exist"))
    );
    // No template holds a list of its own.
    for (name, text) in TEMPLATES {
        assert!(!text.contains("C D E F"), "{name}");
    }
}

// The scripts =========================================================================================================

#[skuld::test]
fn every_template_is_ascii_and_every_placeholder_is_filled() {
    for (name, text) in TEMPLATES {
        assert!(
            text.is_ascii(),
            "{name}: Windows PowerShell reads a file without a byte order mark as ANSI"
        );
        assert!(!text.contains('\r'), "{name}: templates are LF files");
        assert!(!text.is_empty());
    }
    for file in answer_disk_files(&inputs()).unwrap() {
        let text = String::from_utf8(file.bytes).unwrap();
        assert!(!text.contains("@@"), "{}", file.name);
    }
}

#[skuld::test]
fn the_answer_disk_holds_one_file_per_template() {
    let files = answer_disk_files(&inputs()).unwrap();
    let mut names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    names.sort_unstable();
    let mut wanted: Vec<&str> = TEMPLATES.iter().map(|(name, _)| *name).collect();
    wanted.sort_unstable();
    assert_eq!(names, wanted);
    assert_eq!(
        wanted,
        [
            "Autounattend.xml",
            "Devvm.cs",
            "boot-task.ps1",
            "bootstrap.ps1",
            "broker-config.yaml",
            "eb-runner.ps1",
            "lib.ps1",
            "sshd_config",
            "winpe.cmd"
        ]
    );
}

#[skuld::test]
fn no_template_embeds_a_secret_but_the_per_build_password() {
    let files = answer_disk_files(&inputs()).unwrap();
    for file in &files {
        let text = String::from_utf8(file.bytes.clone()).unwrap();
        let count = text.matches(PASSWORD).count();
        if file.name == "Autounattend.xml" {
            assert_eq!(count, 2, "the account and the autologon");
        } else {
            assert_eq!(count, 0, "{}", file.name);
        }
    }
    for (name, text) in TEMPLATES {
        assert!(!text.contains("PRIVATE KEY"), "{name}");
        assert_eq!(
            text.matches("@@PASSWORD@@").count(),
            if *name == "Autounattend.xml" { 2 } else { 0 },
            "{name}"
        );
        assert_eq!(text.contains("PlainText"), *name == "Autounattend.xml", "{name}");
    }
}

#[skuld::test]
fn the_bootstrap_sets_password_never_expires_and_no_logon_count() {
    let bootstrap = rendered("bootstrap.ps1");
    assert!(bootstrap.contains("Set-LocalUser -Name 'user' -PasswordNeverExpires $true"));
    assert!(bootstrap.contains("net.exe accounts /maxpwage:unlimited"));
    // `PasswordNeverExpires` is no property of LocalUser: the check reads the CIM class's `PasswordExpires`.
    assert!(bootstrap.contains("Win32_UserAccount") && bootstrap.contains(".PasswordExpires -ne $false"));
    assert!(!bootstrap.contains("(Get-LocalUser -Name 'user').PasswordNeverExpires"));
    assert!(bootstrap.contains("Remove-ItemProperty -Path $winlogon -Name AutoLogonCount"));
    assert!(!bootstrap.contains("Set-ItemProperty -Path $winlogon -Name AutoLogonCount"));
}

#[skuld::test]
fn every_powercfg_call_is_followed_by_a_check_of_its_status() {
    let bootstrap = rendered("bootstrap.ps1");
    let lines: Vec<&str> = bootstrap.lines().collect();
    let calls: Vec<usize> = (0..lines.len())
        .filter(|&at| lines[at].trim_start().starts_with("powercfg.exe"))
        .collect();
    assert_eq!(
        calls.len(),
        5,
        "hibernation, standby, monitor, power button, activation"
    );
    for at in calls {
        // A failed native command does not stop the script by itself.
        assert!(
            lines[at + 1].trim_start().starts_with("Assert-Exit 'powercfg"),
            "{} is not checked",
            lines[at]
        );
    }
}

#[skuld::test]
fn the_bootstrap_resets_the_openssh_acl_after_install() {
    let bootstrap = rendered("bootstrap.ps1");
    assert_before(&bootstrap, "install-sshd.ps1", "icacls.exe $sshd /reset /T");
    assert_before(&bootstrap, "Move-Item", "install-sshd.ps1");
}

#[skuld::test]
fn the_bootstrap_removes_the_recovery_partitions_behind_c_and_fails_when_any_partition_still_follows_it() {
    let bootstrap = rendered("bootstrap.ps1");
    let lines: Vec<&str> = bootstrap.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.contains("reagentc.exe /disable"))
        .unwrap();
    assert!(
        lines[at + 1].contains("$LASTEXITCODE") && !lines[at + 1].contains("Assert-Exit"),
        "the exit code of reagentc is logged, not asserted"
    );
    let removal = section(&bootstrap, "reagentc.exe /disable", "Remove-Item -LiteralPath $work");
    assert!(
        removal.contains("{de94bba4-06d1-4d40-a16a-bfd50179d6ac}"),
        "the partition type of Recovery"
    );
    assert!(
        removal.contains("Get-Partition")
            && removal.contains("Remove-Partition")
            && removal.contains("-Confirm:$false"),
        "the Storage cmdlets, never diskpart's localized text"
    );
    assert!(!removal.contains("diskpart"));
    // The partitions that are left behind C: fail the build, naming the type and the size.
    let check = section(
        removal, "throw", "
",
    );
    assert!(check.contains("GptType") && check.contains("Size"), "{check}");
    assert_before(&bootstrap, INSTALL, "reagentc.exe /disable");
    assert_before(&bootstrap, "reagentc.exe /disable", "Send-Line \"DEVVM-LICENSE=");
    assert!(
        !bootstrap.contains("Resize-Partition"),
        "the boot task's resize is the one copy that claims the space"
    );
}

#[skuld::test]
fn the_bootstrap_catches_and_writes_the_failed_marker_before_shutdown() {
    let bootstrap = rendered("bootstrap.ps1");
    assert_before(&bootstrap, "} catch {", "DEVVM-BASE-FAILED=");
    assert_before(&bootstrap, "DEVVM-BASE-FAILED=", "shutdown.exe /s");
    assert_before(&bootstrap, "Send-Line 'DEVVM-BASE-DONE'", "shutdown.exe /s");
    assert_eq!(
        bootstrap.matches("shutdown.exe").count(),
        1,
        "one shutdown, whatever happened"
    );
    assert!(
        bootstrap.contains("if (-not $failed) { Send-Line 'DEVVM-BASE-DONE' }"),
        "done only without a failure"
    );
    assert_before(&bootstrap, "Send-Line \"DEVVM-LICENSE=", "Send-Line 'DEVVM-BASE-DONE'");
}

#[skuld::test]
fn a_read_with_no_licensed_product_is_sent_as_null_not_thrown() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    assert!(
        !read.contains("throw") && !bootstrap.contains("no licensed Windows product"),
        "a retail install with no key has no row, and the host decides what that means"
    );
    assert!(read.contains("'null'"), "{read}");
}

// A fresh evaluation reads "grace time expired" until Windows activates it (vm-windows run 43545384836: 5/0 at first
// logon, 1/129600 a minute later), so the read follows a synchronous activation whose account is sent, never thrown.
#[skuld::test]
fn an_evaluation_that_is_not_licensed_is_activated_before_its_license_is_read() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    assert_before(read, "-MethodName Activate", "ConvertTo-Json");
    assert!(
        read.contains("} catch {") && read.contains("n = 'ActivationOutcome'"),
        "a failed activation is sent: {read}"
    );
}

#[skuld::test]
fn the_guest_activates_an_unlicensed_product_when_the_host_or_its_license_family_says_evaluation() {
    for evaluation in [true, false] {
        let bootstrap = rendered_with("bootstrap.ps1", &AnswerInputs { evaluation, ..inputs() });
        let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
        let value = if evaluation { "$true" } else { "$false" };
        assert!(
            read.contains(&format!(
                "if ($product -and $product.LicenseStatus -ne 1 -and ({value} -or $product.LicenseFamily -like '*Eval')) {{"
            )),
            "{evaluation}: {read}"
        );
        assert!(
            !bootstrap.contains("ProductKeyChannel") && !bootstrap.contains("TB:Eval"),
            "the guest does not judge the image itself"
        );
    }
}

#[skuld::test]
fn the_license_is_read_after_the_installs_and_the_tasks_and_before_the_work_directory_goes() {
    let bootstrap = rendered("bootstrap.ps1");
    let tasks = "-Principal (New-ScheduledTaskPrincipal -UserId $userSid";
    assert_before(&bootstrap, INSTALL, "$filter = ");
    assert_before(&bootstrap, tasks, "$filter = ");
    assert_before(&bootstrap, "$filter = ", "Remove-Item -LiteralPath $work");
    assert_before(&bootstrap, "Send-Line \"DEVVM-LICENSE=", "Send-Line 'DEVVM-BASE-DONE'");
}

#[skuld::test]
fn nothing_the_base_records_carries_the_computers_name_at_the_build() {
    let bootstrap = rendered("bootstrap.ps1");
    // Each instance renames the computer at its first boot. Autologon's domain is the local machine, so the logon that
    // follows the restart does not look for an account of the old name.
    assert!(bootstrap.contains("Set-ItemProperty -Path $winlogon -Name DefaultDomainName -Value '.'"));
    assert_before(&bootstrap, "-Name AutoAdminLogon", "-Name DefaultDomainName");
    // The elevated runner's task is `user`'s by its SID, which no rename changes; a name would record the old computer.
    assert_before(
        &bootstrap,
        "$userSid = ([Security.Principal.NTAccount]::new('user')).Translate(",
        "-UserId $userSid",
    );
    assert!(!bootstrap.contains("-UserId 'user'"));
    let code = bootstrap.to_lowercase();
    for name in [
        "computername",
        "machinename",
        "rename-computer",
        "hostname",
        "userdomain",
        "win32_computersystem",
    ] {
        assert!(!code.contains(name), "the base records the computer's name ({name})");
    }
}

#[skuld::test]
fn a_failed_activation_is_sent_on_one_line_with_its_codes_not_a_generic_hresult() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    let catch = section(read, "} catch {", "$product = Get-CimInstance");
    assert!(
        catch.contains(r"-replace '[\r\n]', ' '") && catch.contains(".Trim()"),
        "the message is one trimmed line: {catch}"
    );
    assert!(
        catch.contains("NativeErrorCode") && catch.contains("StatusCode"),
        "the CIM exception's codes are sent: {catch}"
    );
    assert!(
        !catch.contains("HResult"),
        "a CimException's HResult is a generic .NET code: {catch}"
    );
    assert!(
        !read.contains("'failed: "),
        "the account is fields, not a prefixed string: {read}"
    );
}

// Windows PowerShell 5.1's ConvertTo-Json does not yield plain scalars for a nested [ordered] table.
#[skuld::test]
fn the_activation_is_sent_as_flat_scalar_fields_of_the_read() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    for name in [
        "ActivationOutcome",
        "ActivationMessage",
        "ActivationNativeErrorCode",
        "ActivationStatusCode",
        "ActivationReturnValue",
    ] {
        assert!(read.contains(&format!("n = '{name}'")), "{name}: {read}");
    }
    assert!(
        !read.contains("[ordered]") && !read.contains("n = 'Activation'"),
        "no nested table: {read}"
    );
}

#[skuld::test]
fn an_activation_that_returns_nonzero_is_a_failure_carrying_the_return_value() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    let call = section(read, "-MethodName Activate", "} catch {");
    assert!(
        call.contains(".ReturnValue") && call.contains("$returned -eq 0") && call.contains("'failed'"),
        "a non-zero ReturnValue is not a success: {call}"
    );
    assert_before(call, "if ($null -eq $returned)", "$outcome = 'succeeded'");
    assert!(
        section(call, "if ($null -eq $returned)", "} elseif").contains("'failed'"),
        "a missing ReturnValue is not a success: {call}"
    );
}

#[skuld::test]
fn the_activation_is_announced_before_it_is_called_and_only_when_it_is_called() {
    let bootstrap = rendered("bootstrap.ps1");
    let read = section(&bootstrap, "$filter = ", "Send-Line \"DEVVM-LICENSE=");
    assert_before(
        read,
        "Send-Line 'DEVVM-PROGRESS=activating Windows'",
        "-MethodName Activate",
    );
    assert_before(
        read,
        "$product.LicenseStatus -ne 1",
        "Send-Line 'DEVVM-PROGRESS=activating Windows'",
    );
    assert_eq!(read.matches("activating Windows").count(), 1, "{read}");
}

#[skuld::test]
fn the_native_helper_is_compiled_once_by_the_bootstrap_and_only_loaded_by_the_scripts_that_use_it() {
    assert!(TEMPLATES.iter().any(|(name, _)| *name == NATIVE_SOURCE));
    let bootstrap = rendered("bootstrap.ps1");
    assert!(bootstrap.contains(&format!("(Join-Path $PSScriptRoot {})", literal(NATIVE_SOURCE))));
    assert!(bootstrap.contains("Add-Type -TypeDefinition") && bootstrap.contains("-OutputAssembly"));
    assert!(bootstrap.contains(&format!("(Join-Path $scripts {})", literal(NATIVE_DLL))));
    assert_before(&bootstrap, "-OutputAssembly", "Register-ScheduledTask");
    let load = format!(
        "Add-Type -LiteralPath (Join-Path $PSScriptRoot {})",
        literal(NATIVE_DLL)
    );
    for inputs in [inputs(), arm64_inputs()] {
        for name in ["eb-runner.ps1", "boot-task.ps1"] {
            let script = rendered_with(name, &inputs);
            for compile in ["-TypeDefinition", "-MemberDefinition"] {
                assert!(
                    !script.contains(compile),
                    "{name} ({:?}) compiles at every start",
                    inputs.arch
                );
            }
            assert!(script.contains(&load), "{name}");
            // lib.ps1 compiles its own port writer only where Devvm.dll is not loaded.
            if let Some(first_line) = script.find("Send-Line ") {
                assert!(
                    at(&script, &load) < first_line,
                    "{name} sends a marker before it loads {NATIVE_DLL}"
                );
            }
        }
    }
}

/// Only the first-logon script, which sends markers before Devvm.dll exists, carries its own port writer.
#[skuld::test]
fn an_arm64_marker_goes_through_the_native_helper_once_it_is_loaded() {
    let source = rendered_with(NATIVE_SOURCE, &arm64_inputs());
    assert!(source.contains("public static class Serial"), "{source}");
    let lib = rendered_with("lib.ps1", &arm64_inputs());
    let send = section(&lib, "function Send-Line", "\n}");
    assert_before(send, "if ('Devvm.Serial' -as [type]) {", "[Devvm.Serial]::Write(");
    assert_before(send, "[Devvm.Serial]::Write(", "} else {");
    assert_before(send, "} else {", "-MemberDefinition");
    assert!(
        !rendered(NATIVE_SOURCE).contains("class Serial"),
        "x64 writes COM1 with .NET's SerialPort"
    );
}

#[skuld::test]
fn every_download_is_checked_against_its_pin_before_it_is_used() {
    let bootstrap = rendered("bootstrap.ps1");
    // The host fetches virtio-win; the guest downloads every other pin.
    for pin in all(Arch::Amd64).into_iter().filter(|pin| pin.url != VIRTIO_WIN.url) {
        assert!(
            bootstrap.contains(&format!("Get-Pinned {} {}", literal(pin.url), literal(pin.sha256))),
            "{}",
            pin.what
        );
    }
    // A truncated exe started from a console never returns.
    assert_before(
        &bootstrap,
        &format!(
            "Get-Pinned {} {} \"$work\\ssh-broker.exe\"",
            literal(tools(Arch::Amd64).ssh_broker.url),
            literal(tools(Arch::Amd64).ssh_broker.sha256)
        ),
        INSTALL,
    );
    assert_before(
        &bootstrap,
        "Get-FileHash",
        "throw \"sha256 of $Url is $actual, expected $Sha256\"",
    );
    assert!(
        bootstrap.contains("expected $Sha256"),
        "the failure names the URL, the expected and the actual"
    );
}

#[skuld::test]
fn user_scripts_never_get_volume_and_the_serial_mutex_has_an_everyone_acl() {
    for (name, text) in TEMPLATES {
        assert!(!text.contains("Get-Volume"), "{name}");
    }
    let lib = rendered("lib.ps1");
    // The mutex is made by whichever process is first, SYSTEM or `user`, under one name.
    assert!(lib.contains("S-1-1-0") && lib.contains("MutexAccessRule") && lib.contains("'Global\\devvm-serial'"));
    assert!(lib.contains("MutexAcl]::Create") && lib.contains("Mutex]::new($false, $name, [ref]$created, $security)"));
    assert!(lib.contains("COM1") && lib.contains("UTF8"));
}

/// The answer disk may show after first logon starts: the command waits for it, with no count or clock (the host's Setup
/// bound ends a build that never gets there), then runs bootstrap.ps1 from it. The XML escapes `&`.
#[skuld::test]
fn the_first_logon_command_waits_for_the_answer_disk_with_no_cap() {
    let answer = answer_file(&inputs()).unwrap();
    assert!(
        answer.contains(concat!(
        "-Command \"while (-not ($d = [IO.DriveInfo]::GetDrives() | Where-Object { $_.IsReady -and $_.VolumeLabel -eq ",
        "'CIDATA' } | Select-Object -First 1)) { Start-Sleep -Milliseconds 200 }; &amp; (Join-Path ",
        "$d.RootDirectory.FullName 'bootstrap.ps1')\"</CommandLine>"
        )),
        "{answer}"
    );
}

#[skuld::test]
fn sshd_config_names_only_the_seeded_ed25519_host_key_and_sshd_is_manual() {
    let config = rendered("sshd_config");
    let host_keys: Vec<&str> = config
        .lines()
        .filter(|line| line.trim_start().starts_with("HostKey"))
        .collect();
    assert_eq!(host_keys, ["HostKey __PROGRAMDATA__/ssh/ssh_host_ed25519_key"]);
    for other in ["rsa", "ecdsa", "dsa", "mldsa"] {
        assert!(!config.contains(&format!("ssh_host_{other}")), "{other}");
    }
    assert!(config.contains("PasswordAuthentication no") && config.contains("PubkeyAuthentication yes"));
    assert!(config.contains("administrators_authorized_keys"));
    let bootstrap = rendered("bootstrap.ps1");
    assert!(bootstrap.contains("Set-Service -Name sshd -StartupType Manual"));
    assert!(
        !bootstrap.contains("Start-Service"),
        "the boot task starts sshd, never the base build"
    );
    // The config is protected like the keys.
    assert!(bootstrap.contains("Protect-File \"$ssh\\sshd_config\""));
}

/// ssh-broker's `doctor` reads `sshd -T`; the variable must be accepted for every account.
#[skuld::test]
fn sshd_config_accepts_ssh_broker_elevation_above_the_first_match() {
    let config = rendered("sshd_config");
    let lines: Vec<&str> = config.lines().map(str::trim).collect();
    let accept = lines
        .iter()
        .position(|line| *line == "AcceptEnv SSH_BROKER_ELEVATION")
        .unwrap_or_else(|| panic!("sshd_config does not accept SSH_BROKER_ELEVATION:\n{config}"));
    let first_match = lines.iter().position(|line| line.starts_with("Match ")).unwrap();
    assert!(accept < first_match, "the AcceptEnv is inside a Match block:\n{config}");
}

/// `install`'s sshd step asks `sshd -T`, which exits when sshd has no host key. The base keeps no key: the instance's
/// comes from its seed.
#[skuld::test]
fn the_bootstrap_gives_install_a_host_key_and_the_base_keeps_none() {
    let bootstrap = rendered("bootstrap.ps1");
    let removal = "Get-ChildItem -LiteralPath $ssh -Filter 'ssh_host_*' -Force | Remove-Item -Force";
    let protect = "Protect-HostKey \"$ssh\\ssh_host_ed25519_key\"";
    assert_before(&bootstrap, "Protect-File \"$ssh\\sshd_config\"", "ssh-keygen.exe\" -A");
    assert_before(&bootstrap, "ssh-keygen.exe\" -A", protect);
    assert_before(&bootstrap, protect, INSTALL);
    let function = section(&bootstrap, "function Protect-HostKey", "\n}\n");
    assert_before(
        function,
        "$security = New-ProtectedFileSecurity",
        "$security.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))",
    );
    assert_before(function, "SetOwner(", "[IO.File]::SetAccessControl($Path, $security)");
    assert!(
        !bootstrap.contains("Protect-File \"$ssh\\ssh_host_ed25519_key\""),
        "{bootstrap}"
    );
    assert_before(&bootstrap, INSTALL, removal);
    assert_eq!(bootstrap.matches(removal).count(), 1, "{bootstrap}");
    assert_before(&bootstrap, removal, "Send-Line 'DEVVM-BASE-DONE'");
}

#[skuld::test]
fn the_bootstrap_puts_the_pwsh_directory_on_the_machine_path() {
    let bootstrap = rendered("bootstrap.ps1");
    assert!(bootstrap.contains("$pwshDir = Split-Path -Parent $pwsh"));
    assert!(bootstrap.contains(&format!("$pwsh = {}", literal(PWSH_EXE))));
    assert!(bootstrap.contains("GetEnvironmentVariable('Path', 'Machine')"));
    assert!(bootstrap.contains("SetEnvironmentVariable('Path', \"$machinePath;$pwshDir\", 'Machine')"));
    // Before the broker starts the agent that the commands run under.
    assert_before(&bootstrap, "SetEnvironmentVariable", INSTALL);
}

#[skuld::test]
fn the_broker_config_is_yaml_whose_shell_is_the_pwsh_constant_even_when_the_path_holds_a_quote() {
    let config: yaml_serde::Value = yaml_serde::from_str(&rendered("broker-config.yaml")).unwrap();
    assert_eq!(config["shell"]["start"][0].as_str(), Some(PWSH_EXE));
    assert_eq!(config["shell"]["append"]["with-command"][0].as_str(), Some("-c"));
    assert_eq!(config["shell"]["escaping"].as_str(), Some("msvc"));

    let hostile = r"C:\it's: a #path\pwsh.exe";
    let mut changed = values(&inputs());
    changed.iter_mut().find(|(name, _)| *name == "PWSH_EXE").unwrap().1 = hostile.to_owned();
    let files = disk_files(&[("broker-config.yaml", raw("broker-config.yaml"))], &changed).unwrap();
    let config: yaml_serde::Value = yaml_serde::from_slice(&files[0].bytes).unwrap();
    assert_eq!(config["shell"]["start"][0].as_str(), Some(hostile));
}

#[skuld::test]
fn the_templates_and_wrap_share_the_pwsh_and_broker_path_constants() {
    let bootstrap = rendered("bootstrap.ps1");
    assert!(bootstrap.contains(&format!("$brokerExe = {}", literal(BROKER_EXE))));
    assert!(rendered("broker-config.yaml").contains(&format!("start: ['{PWSH_EXE}']")));
    assert!(rendered("eb-runner.ps1").contains(&format!("$pwsh = {}", literal(PWSH_EXE))));
    for (name, text) in TEMPLATES {
        assert!(
            !text.contains("PowerShell\\7") && !text.contains("ProgramData\\ssh-broker"),
            "{name} copies a path"
        );
    }
}

// The boot task =======================================================================================================

#[skuld::test]
fn the_boot_task_starts_sshd_last_after_the_agent() {
    let task = rendered("boot-task.ps1");
    assert_before(&task, "DEVVM-SEED-WRITTEN", "Write-Whole $bootIdFile");
    assert_before(&task, "Write-Whole $bootIdFile", "Resize-Partition");
    assert_before(&task, "Resize-Partition", "Test-AgentSocket $sid");
    assert_before(&task, "Test-AgentSocket $sid", "Start-Service -Name sshd");
    assert_eq!(task.matches("Start-Service").count(), 1);
    let after = &task[at(&task, "Start-Service -Name sshd")..];
    assert!(after.trim_end().ends_with('}') && !after.contains("Resize") && !after.contains("Send-Line \"DEVVM-SEED"));
}

// What the boot task's functions decide is run in `templates_pwsh_tests.rs`; these pin where the boot calls them.

#[skuld::test]
fn the_boot_task_names_the_computer_from_the_seed_and_restarts_before_anything_else_of_the_boot() {
    let task = rendered("boot-task.ps1");
    let call = "$restarting = Set-ComputerNameFromSeed $files['meta.json'] $renamedFile";
    assert_before(&task, "Read-Seed $seedNames", call);
    assert_before(&task, call, "DEVVM-SEED-WRITTEN");
    assert_before(&task, call, "Start-Service");
    // Inside the try: a failure of the rename is sent.
    assert_before(
        &task,
        "try {
    Remove-StaleRequests $root",
        call,
    );
    assert_before(&task, call, "\n} catch {");
    assert_before(&task, "\n} catch {", "Send-Failure ($_ | Out-String)");
    // The answer is checked as the one bool it is before it ends the boot.
    assert_before(&task, call, "if ($restarting -isnot [bool])");
    assert_before(&task, "if ($restarting -isnot [bool])", "if ($restarting) { exit 0 }");
    assert_before(&task, "if ($restarting) { exit 0 }", "DEVVM-SEED-WRITTEN");
    // One call, not counting a comment's mention of it.
    let calls = task
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && line.contains("Rename-Computer "))
        .count();
    assert_eq!(calls, 1);
    assert!(
        task.contains(&format!("$renamedFile = Join-Path '{DEVVM_DIR}' 'renamed-to'")),
        "{task}"
    );
}

#[skuld::test]
fn the_boot_task_restarts_with_no_cap_and_in_one_place() {
    let task = rendered("boot-task.ps1");
    let restart = section(
        &task,
        "function Restart-Now",
        "
}
",
    );
    assert!(
        restart.contains("while ($true)") && restart.contains("shutdown.exe /r /f /t 0"),
        "{restart}"
    );
    for bound in ["$tries", "$attempt", "-lt ", "-gt ", "Stopwatch", "Get-Date", "timeout"] {
        assert!(!restart.contains(bound), "the retry has no cap ({bound}): {restart}");
    }
    assert_eq!(task.matches("shutdown.exe /r /f /t 0").count(), 1);
    assert!(!task.contains("Restart-Computer"));
}

#[skuld::test]
fn the_boot_task_opens_the_computer_name_key_read_only_to_flush_it() {
    let task = rendered("boot-task.ps1");
    let save = section(
        &task,
        "function Save-ComputerName",
        "
}
",
    );
    assert!(save.contains(r"Control\ComputerName\ComputerName')"), "{save}");
    assert!(!save.contains(r"ComputerName', $true)"), "{save}");
    assert!(save.contains(".Flush()"), "{save}");
}

#[skuld::test]
fn the_boot_task_does_not_read_a_write_back_in_the_same_boot() {
    // The page cache would answer with the bytes just written, so a torn write could not show; the next boot rewrites the
    // seed anyway.
    let task = rendered("boot-task.ps1");
    assert!(!task.contains("ReadAllBytes($target)"));
    assert!(!task.contains("-cne") && !task.contains("differs from the seed"));
}

#[skuld::test]
fn the_boot_task_writes_a_seed_marker_after_each_rename_and_a_fresh_boot_id_before_sshd() {
    let task = rendered("boot-task.ps1");
    // A temp file, flushed to the disk, renamed over the target, and the directory flushed; the marker follows each
    // file's write.
    assert_before(&task, "Flush($true)", "[IO.File]::Move($temp, $Target, $true)");
    assert_before(
        &task,
        "[IO.File]::Move($temp, $Target, $true)",
        "[Devvm.Disk]::FlushDirectory(",
    );
    assert_before(&task, "Write-Whole $target", "DEVVM-SEED-WRITTEN=$name");
    assert!(
        task.contains("; 'authorized_keys' = 'administrators_authorized_keys' }"),
        "{task}"
    );
    // The boot id is random and fresh at every boot, in the file `boot_id_command` reads, readable by `Users`.
    assert!(task.contains("RandomNumberGenerator]::Fill($bytes)"));
    assert!(task.contains(&format!("$bootIdFile = {}", literal(super::super::BOOT_ID_FILE))));
    assert!(task.contains("@('S-1-5-32-545')"));
    assert_before(&task, "Write-Whole $bootIdFile", "Start-Service");
}

#[skuld::test]
fn the_boot_task_creates_each_file_with_its_acl_before_any_byte_is_written() {
    let task = rendered("boot-task.ps1");
    let write = section(
        &task,
        "function Write-Whole",
        "
}
",
    );
    // The descriptor is given to the create call: no moment exists in which the file is readable by anyone else.
    assert!(write.contains("[IO.FileSystemAclExtensions]::Create("), "{write}");
    assert_before(
        write,
        "$security = New-ProtectedFileSecurity $ReadSids",
        "[IO.FileSystemAclExtensions]::Create(",
    );
    assert_before(write, "[IO.FileSystemAclExtensions]::Create(", "$stream.Write(");
    assert_before(
        write,
        "[IO.File]::Delete($temp)",
        "[IO.FileSystemAclExtensions]::Create(",
    );
    assert!(
        write.contains("[IO.FileMode]::CreateNew"),
        "a leftover file is never reused with its old ACL"
    );
    // The descriptor is lib.ps1's, which the bootstrap gives its host key too.
    let lib = rendered("lib.ps1");
    let descriptor = section(
        &lib,
        "function New-ProtectedFileSecurity",
        "
}
",
    );
    assert!(
        descriptor.contains("SetAccessRuleProtection($true, $false)"),
        "{descriptor}"
    );
    for sid in ["'S-1-5-18'", "'S-1-5-32-544'"] {
        assert!(descriptor.contains(sid), "{sid}");
    }
    assert!(!task.contains("SetAccessRuleProtection"), "one descriptor, in lib.ps1");
    // No write opens the file without a descriptor, and no icacls runs after the bytes are on the disk.
    assert!(!task.contains("icacls") && !write.contains("[IO.File]::Open("));
}

#[skuld::test]
fn the_boot_task_fails_closed_on_a_failed_boot_id_write_or_resize() {
    let task = rendered("boot-task.ps1");
    let body = &task[at(
        &task, "
try {",
    )..at(&task, "\n} catch {")];
    for step in ["Write-Whole $bootIdFile", "Resize-Partition", "Start-Service"] {
        assert!(body.contains(step), "{step} is inside the try");
    }
    let handler = &task[at(&task, "\n} catch {")..];
    assert!(handler.contains("Send-Failure ($_ | Out-String)"));
    assert!(!handler.contains("Start-Service"), "a failed boot never starts sshd");
    assert!(handler.contains("exit 1"));
    assert!(task.contains("$ErrorActionPreference = 'Stop'"));
}

#[skuld::test]
fn the_boot_task_waits_for_a_connect_to_the_agent_socket_not_for_a_process() {
    let task = rendered("boot-task.ps1");
    assert!(task.contains("UnixDomainSocketEndPoint") && task.contains(".Connect("));
    // An administrator's agent runs at High and binds in the elevated folder; the plain one holds only `request.sock`.
    assert!(task.contains(r"AppData\Local\ssh-broker-elevated\agent.sock"));
    assert!(task.contains("ProfileList\\$Sid"), "the profile is found by SID");
    assert!(!task.contains("Get-Process") && !task.contains("Wait-Process") && !task.contains("Get-ScheduledTask"));
    // A condition re-checked until it holds: no count, no time bound.
    assert!(task.contains("while (-not (Test-AgentSocket $sid)) { Start-Sleep -Milliseconds 200 }"));
    for bound in ["-Timeout", "$tries", "$attempt", "Stopwatch", "Get-Date"] {
        assert!(!task.contains(bound), "{bound}");
    }
}

#[skuld::test]
fn the_boot_task_waits_for_the_seed_disk_with_no_cap() {
    let task = rendered("boot-task.ps1");
    // The disk may appear after the boot has started; the host's boot bound ends a wait that never gets there.
    assert!(task.contains("while (-not ($files = Read-Seed $seedNames $unread)) { Start-Sleep -Milliseconds 200 }"));
}

/// The seed's files are read from the raw disk into memory and written only to their targets.
#[skuld::test]
fn the_boot_task_finds_the_seed_by_the_archive_marker_and_keeps_its_files_in_memory() {
    let task = rendered("boot-task.ps1");
    let find = section(
        &task,
        "function Read-Seed(",
        "
}
",
    );
    assert!(find.contains(&format!("$marker = {}", literal(MARKER))), "{find}");
    assert!(find.contains("Get-Disk -ErrorAction Stop"), "{find}");
    let boot = &task[task.find("Remove-StaleRequests $root").unwrap()..];
    let uses = [
        "while (-not ($files = Read-Seed $seedNames $unread))".to_owned(),
        format!("Set-ComputerNameFromSeed $files[{}] $renamedFile", literal(seed::META)),
        "Write-Whole $target $files[$name]".to_owned(),
    ];
    for used in &uses {
        assert!(boot.contains(used), "{used}: {boot}");
    }
    assert_eq!(boot.matches("$files").count(), uses.len(), "{boot}");
    for volume in [
        "CIDATA",
        "DriveInfo",
        "Find-VolumeRoot",
        "ExtractToDirectory",
        "ReadAllBytes(",
    ] {
        assert!(!task.contains(volume), "{volume}");
    }
    assert!(!rendered("lib.ps1").contains("Find-VolumeRoot"));
}

#[skuld::test]
fn the_boot_task_removes_leftover_requests_with_remove_request_once_each_and_before_the_seed() {
    let task = rendered("boot-task.ps1");
    // No plain removal: a held file under `Stop` ends the boot.
    assert_eq!(task.matches("Remove-Item").count(), 0, "{task}");
    assert!(task.contains(&elevate::remove_request()), "{task}");
    let sweep = section(
        &task,
        "function Remove-StaleRequests",
        "
}
",
    );
    assert!(sweep.contains("Remove-Request $leftover -Once"), "{sweep}");
    // Every entry of the root, files included: `pending()` of the VM suite counts them all.
    assert!(
        sweep.contains("[IO.Directory]::GetFileSystemEntries((Get-Verbatim $Root))"),
        "{sweep}"
    );
    assert!(!sweep.contains("GetDirectories("), "{sweep}");
    // A failure is a warning line, never the boot's.
    assert!(sweep.matches("Send-Line \"DEVVM-WARNING=").count() >= 2, "{sweep}");
    assert!(task.contains(&format!("$root = {}", literal(elevate::ROOT))));
    assert_before(&task, "Remove-StaleRequests $root", "DEVVM-SEED-WRITTEN");
}

// The elevated helper =================================================================================================

#[skuld::test]
fn the_eb_runner_serves_only_the_request_named_by_its_first_argument_and_claims_it_with_a_held_create_new() {
    let runner = rendered("eb-runner.ps1");
    assert!(runner.contains("param([string]$Id)") && runner.contains("'^[0-9a-f]{32}$'"));
    assert!(runner.contains("$dir = Join-Path $root $Id"));
    assert!(runner.contains("[IO.File]::Open((Join-Path $dir $claimName), 'CreateNew', 'Write', 'None')"));
    assert!(
        runner.contains("if ($null -eq $claim) { exit 0 }"),
        "a request with a claim, or none, is not served"
    );
    // The claim is held until the end, and the request goes after it is released.
    assert_before(&runner, "'CreateNew', 'Write', 'None')", "$claim.Dispose()");
    // The only walk over the other requests is the sweep, which never serves one; it lists every entry of the root.
    assert!(runner.contains("[IO.Directory]::GetFileSystemEntries((Get-Verbatim $root))"));
    assert_before(&runner, "foreach ($other in", "$dir = Join-Path $root $Id");
    let sweep = section(&runner, "foreach ($other in", "$dir = Join-Path");
    assert!(sweep.contains("$name -eq $Id") && !sweep.contains("Process]::Start"));
    // An `<id>.tmp` is swept by the same rule, unless it has no caller file: a caller building it has not written one.
    assert!(
        sweep.contains("$name.EndsWith('.tmp') -and -not [IO.File]::Exists([IO.Path]::Combine($other, $callerName))")
    );
    assert!(sweep.contains("Remove-RequestOrWarn $other"), "{sweep}");
    // A file or a link is removed as it is before anything is read through it.
    assert_before(
        sweep,
        "if ((Test-Link $other) -or -not [IO.Directory]::Exists($other)) { Remove-RequestOrWarn $other -Once; continue }",
        "Test-CallerEnded $other",
    );
}

#[skuld::test]
fn the_eb_runner_and_the_caller_remove_a_request_only_through_remove_request() {
    let runner = rendered("eb-runner.ps1");
    let caller = caller_script("inner");
    // One delete site for a file and one for a directory, both in `Remove-Entry`: a file deleted on its own is out of the
    // order of deletion.
    let function = elevate::remove_request();
    assert_eq!(function.matches("::Delete(").count(), 2, "{function}");
    assert_eq!(
        section(&function, "function Remove-Entry", "\n}\n")
            .matches("::Delete(")
            .count(),
        2
    );
    for (who, text) in [("runner", &runner), ("caller", &caller)] {
        assert!(text.contains(&function), "{who}: {text}");
        assert_eq!(text.matches("::Delete(").count(), 2, "{who}: {text}");
        assert!(!text.contains("Remove-Item"), "{who}: {text}");
    }
}

#[skuld::test]
fn the_eb_runner_removes_requests_whose_caller_ended_and_holds_no_claim() {
    let runner = rendered("eb-runner.ps1");
    // A request goes when its caller is gone (or its id now belongs to a process that started at another time) and no
    // runner holds its claim; the helper answers both from one handle.
    assert!(runner.contains("[Devvm.Caller]::Open("));
    assert!(runner.contains("(Test-Held ([IO.Path]::Combine($other, $claimName)))"));
    assert!(runner.contains("[IO.File]::Open($Path, 'Open', 'ReadWrite', 'None')"));
    // No time bound anywhere.
    for bound in ["-Timeout", "WaitForExit(", "Stopwatch", "Thread.Sleep"] {
        assert!(!runner.contains(bound), "{bound}");
        assert!(!raw(NATIVE_SOURCE).contains(bound), "{bound}");
    }
}

#[skuld::test]
fn only_a_caller_file_that_is_not_there_ends_its_request() {
    let runner = rendered("eb-runner.ps1");
    let ended = section(&runner, "function Test-CallerEnded", "# A claim file");
    // A read that fails for any other reason (a sharing violation, access denied) says nothing about the caller: its
    // request stays.
    assert!(
        ended.contains(
            "catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { return $true } catch { return $false }"
        ),
        "{ended}"
    );
    assert_before(
        ended,
        "[IO.File]::ReadAllText(",
        "catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException]",
    );
}

#[skuld::test]
fn only_a_missing_directory_or_an_existing_claim_means_the_request_is_not_this_runners() {
    let runner = rendered("eb-runner.ps1");
    let claiming = section(&runner, "$claim = $null", "if ($null -eq $claim)");
    assert!(
        claiming.contains("catch [IO.DirectoryNotFoundException] { }"),
        "{claiming}"
    );
    // An existing claim is a sharing violation (32) or, for CreateNew, a file that exists (80).
    assert!(
        claiming.contains("catch [IO.IOException] {") && claiming.contains("-notin 32, 80"),
        "{claiming}"
    );
    // Any other I/O error is answered on stderr with a failure status, and the request is left for the caller.
    assert!(claiming.contains("[Console]::Error.WriteLine("), "{claiming}");
    assert!(claiming.contains("exit 1"), "{claiming}");
    assert_before(claiming, "-notin 32, 80", "[Console]::Error.WriteLine(");
    assert!(
        !claiming.contains("catch [IO.IOException] { }"),
        "an I/O error is never swallowed"
    );
}

#[skuld::test]
fn the_runner_checks_its_caller_and_waits_for_it_on_one_handle_it_opened_once() {
    let runner = rendered("eb-runner.ps1");
    let native = raw(NATIVE_SOURCE);
    // PowerShell looks no process up: a second lookup could name a process that reused the id.
    for lookup in ["GetProcessById", "StartTime", "Get-Process"] {
        assert!(!runner.contains(lookup), "{lookup}");
        assert!(!native.contains(lookup), "{lookup}");
    }
    let caller = section(native, "public static Caller Open(", "public Task Exited");
    assert_eq!(caller.matches("OpenProcess(").count(), 1, "{caller}");
    assert_before(caller, "OpenProcess(", "GetProcessTimes(");
    assert_before(caller, "GetProcessTimes(", "new Watch(handle)");
    assert!(
        caller.contains("startTicks")
            && caller.contains("DateTime.FromFileTime(")
            && caller.contains(".ToUniversalTime().Ticks"),
        "the start time is compared in the ticks the caller wrote"
    );
    // The main path asks once and uses what it was given.
    let main = section(&runner, "# One handle on the caller", "$finished.Wait()");
    assert!(main.contains("$caller.Exited"), "{main}");
}

#[skuld::test]
fn the_runner_starts_its_child_in_a_job_of_its_own_and_ends_the_tree_by_the_job_never_by_an_id() {
    let runner = rendered("eb-runner.ps1");
    let native = raw(NATIVE_SOURCE);
    // The child is born suspended, put in a kill-on-close job, and only then runs: no process of its tree is outside it.
    assert!(
        native.contains("const uint CreateSuspended = 0x4;") && native.contains("const int KillOnJobClose = 0x2000;")
    );
    assert!(native.contains("CreateSuspended |"));
    assert_before(
        native,
        "if (!Native.CreateProcessW(",
        "if (!Native.AssignProcessToJobObject(job, process))",
    );
    assert_before(
        native,
        "if (!Native.AssignProcessToJobObject(job, process))",
        "Native.ResumeThread(thread)",
    );
    // The tree ends with the job; no process is looked up by id to be ended, and the runner is not in the job.
    assert!(native.contains("Native.TerminateJobObject(job"));
    for by_id in [
        "Kill(",
        "KillOthers",
        "EnterOwnJob",
        "GetProcessById",
        "BasicProcessIdList",
    ] {
        assert!(!native.contains(by_id), "{by_id}");
        assert!(!runner.contains(by_id), "{by_id}");
    }
    assert!(
        !runner.contains("TerminateProcess("),
        "the runner ends nothing but through the helper"
    );
    assert!(runner.contains("[Devvm.Child]::Start(") && runner.contains(".Terminate()"));
    assert!(!runner.contains("Process]::Start") && !runner.contains("Add-Type -TypeDefinition"));
    // Whatever the runner leaves behind goes with the job when the runner ends, however it ends.
    assert!(runner.contains("$child.Dispose()"));
}

#[skuld::test]
fn a_child_that_never_reached_its_job_is_terminated_by_its_handle_when_creating_it_fails() {
    let native = raw(NATIVE_SOURCE);
    // Closing the job ends a process that is in it; a process that is not yet in it is ended by its own handle, which
    // the helper holds from CreateProcess on.
    assert!(native.contains("static extern bool TerminateProcess(IntPtr process, uint exitCode);"));
    assert_before(
        native,
        "if (!Native.AssignProcessToJobObject(job, process))",
        "inJob = true;",
    );
    assert_before(native, "inJob = true;", "watch = new Watch(process);");
    let dispose = section(native, "public sealed class Child", "public sealed class Disk");
    let dispose = &dispose[at(dispose, "// Closing the job ends whatever is still in it.")..];
    assert!(dispose.contains("if (process != IntPtr.Zero && !inJob) Native.TerminateProcess(process, 1);"));
    assert_before(
        dispose,
        "Native.TerminateProcess(process, 1)",
        "Native.Close(ref process)",
    );
    assert_before(dispose, "Native.TerminateProcess(process, 1)", "Native.Close(ref job)");
}

#[skuld::test]
fn the_eb_runner_writes_stdout_stderr_exit_and_done_in_that_order_and_removes_its_request_after_read() {
    let runner = rendered("eb-runner.ps1");
    // Output as the command makes it, unbuffered, shared for reading; then the status; `done` last.
    assert!(runner.contains("[IO.FileStream]::new((Join-Path $dir $stdoutName), 'Create', 'Write', 'Read', 1)"));
    assert!(runner.contains("[IO.FileStream]::new((Join-Path $dir $stderrName), 'Create', 'Write', 'Read', 1)"));
    assert_before(&runner, "CopyToAsync($out)", "$exitName), $exitCode");
    assert_before(
        &runner,
        "$exitName), $exitCode",
        "WriteAllText((Join-Path $dir $doneName)",
    );
    assert!(
        runner.contains("$exitCode.ToString([Globalization.CultureInfo]::InvariantCulture)"),
        "signed decimal"
    );
    // The child: PowerShell 7 with the file, input at end of file (the helper closes the write end of its input pipe).
    assert!(runner.contains("-NoProfile -NonInteractive -File"));
    assert!(raw(NATIVE_SOURCE).contains("Close(ref inWrite)"));
    assert!(runner.contains("$child.Output.CopyToAsync($out)") && runner.contains("$child.Error.CopyToAsync($err)"));
    // Then the wait for `read`, or for the caller's end, and the request goes last.
    assert_before(
        &runner,
        "WriteAllText((Join-Path $dir $doneName)",
        "Exists((Join-Path $dir $readName))",
    );
    assert_before(&runner, "Exists((Join-Path $dir $readName))", "$claim.Dispose()");
    assert_before(&runner, "$claim.Dispose()", "Remove-RequestOrWarn $dir");
    assert!(runner.trim_end().ends_with("Remove-RequestOrWarn $dir"));
    // The runner sets UTF-8 output, like every PowerShell devvm starts.
    assert!(runner.contains("[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)"));
}

#[skuld::test]
fn the_eb_task_is_registered_for_user_with_an_interactive_token_the_highest_run_level_parallel_instances_and_the_request_id_as_its_argument()
 {
    let bootstrap = rendered("bootstrap.ps1");
    let registration = section(&bootstrap, "$helperSettings", "Remove-Item -LiteralPath $work");
    assert!(registration.contains("-MultipleInstances Parallel"));
    assert!(
        registration.contains("eb-runner.ps1\" $(Arg0)'"),
        "the request id is the task's first argument"
    );
    assert!(registration.contains("-UserId $userSid -LogonType Interactive -RunLevel Highest"));
    assert!(registration.contains(&format!("Register-ScheduledTask -TaskName {}", literal(elevate::TASK))));
    assert!(
        !bootstrap.contains("S4U"),
        "a logon type that gives no interactive session"
    );
    // The boot task is SYSTEM's, at startup, with no time limit: it waits for the agent as long as it takes.
    assert!(bootstrap.contains("New-ScheduledTaskTrigger -AtStartup"));
    assert!(bootstrap.contains("-UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest"));
    assert_eq!(bootstrap.matches("-ExecutionTimeLimit ([TimeSpan]::Zero)").count(), 2);
    // Both run from a directory only administrators write.
    assert!(bootstrap.contains("$scripts = 'C:\\Program Files\\devvm'"));
}

#[skuld::test]
fn the_runner_and_the_callers_names_come_from_the_same_constants() {
    let runner = rendered("eb-runner.ps1");
    let task = rendered("boot-task.ps1");
    let bootstrap = rendered("bootstrap.ps1");
    let caller = caller_script("inner");
    for (variable, value) in [
        ("$root", elevate::ROOT),
        ("$scriptName", elevate::SCRIPT),
        ("$callerName", elevate::CALLER),
        ("$claimName", elevate::CLAIM),
        ("$stdoutName", elevate::STDOUT),
        ("$stderrName", elevate::STDERR),
        ("$exitName", elevate::EXIT),
        ("$doneName", elevate::DONE),
        ("$readName", elevate::READ),
    ] {
        assert!(
            runner.contains(&format!("{variable} = {}", literal(value))),
            "{variable}"
        );
        assert!(caller.contains(value), "the caller names {value}");
    }
    // The poll interval is the host's.
    assert!(runner.contains(&format!("$pause = {}", elevate::PAUSE_MILLISECONDS)));
    // One removal, the same text: a request is removed the same way by whoever removes it.
    assert!(runner.contains(&elevate::remove_request()) && caller.contains(&elevate::remove_request()));
    assert!(task.contains(&format!("$root = {}", literal(elevate::ROOT))));
    assert!(bootstrap.contains(&format!("-TaskName {}", literal(elevate::TASK))));
    assert!(caller.contains(&literal(elevate::TASK)));
    // The request directory is under the data directory; so is the boot id.
    assert!(elevate::ROOT.starts_with(&format!("{DEVVM_DIR}\\")));
    assert!(super::super::BOOT_ID_FILE.starts_with(&format!("{DEVVM_DIR}\\")));
    // Nothing in a raw template is a copy of them.
    for (name, text) in TEMPLATES {
        assert!(!text.contains("ProgramData\\devvm"), "{name}");
        assert!(!text.contains("devvm-eb"), "{name}");
    }
}

// Rendering ===========================================================================================================

#[skuld::test]
fn a_value_is_quoted_for_the_kind_of_file_it_lands_in_and_never_scanned_for_placeholders() {
    // A quote of every kind, a placeholder, an XML special and U+2018 (which PowerShell reads as a quote).
    let hostile = "it's @@X@@ & <b> \u{2018}";
    for (file, rendered) in [
        ("t.xml", "it&apos;s @@X@@ &amp; &lt;b&gt; \u{2018}"),
        ("t.ps1", "'it''s @@X@@ & <b> \u{2018}\u{2018}'"),
        ("t.yaml", "'it''s @@X@@ & <b> \u{2018}'"),
        ("t.cmd", hostile),
        ("t", hostile),
    ] {
        let out = render(file, "[@@V@@]", &[("V", hostile.to_owned())]).unwrap();
        assert_eq!(out, format!("[{rendered}]"), "{file}");
    }
}

#[skuld::test]
fn a_bang_placeholder_is_filled_verbatim_in_every_kind_of_file() {
    for file in ["t.xml", "t.ps1", "t.yaml", "t.cmd"] {
        let out = render(file, "[@@!V@@]", &[("V", "<a href='x'>".to_owned())]).unwrap();
        assert_eq!(out, "[<a href='x'>]", "{file}");
    }
}

#[skuld::test]
fn a_placeholder_without_a_value_or_without_its_end_is_an_internal_error_naming_the_template() {
    for (text, what) in [
        ("a @@NOPE@@ b", "NOPE"),
        ("a @@!NOPE@@ b", "NOPE"),
        ("a @@V@@ b @@ c", "never closed"),
        ("@@", "never closed"),
    ] {
        let error = render("t.ps1", text, &[("V", "v".to_owned())]).expect_err(text);
        assert_eq!(error.kind(), ErrorKind::Internal, "{text}");
        assert!(error.message().contains("t.ps1"), "{text}: {}", error.message());
        assert!(error.message().contains(what), "{text}: {}", error.message());
    }
}

#[skuld::test]
fn the_answer_file_is_the_template_of_that_name_wherever_it_is_listed() {
    assert_eq!(ANSWER_FILE, "Autounattend.xml");
    assert_eq!(template(ANSWER_FILE).unwrap(), raw(ANSWER_FILE));
    assert_eq!(answer_file(&inputs()).unwrap(), rendered(ANSWER_FILE));
    let error = template("no-such-template").expect_err("no such template");
    assert_eq!(error.kind(), ErrorKind::Internal);
    assert!(error.message().contains("no-such-template"), "{}", error.message());
}

// The definition hash =================================================================================================

fn file(name: &str, text: &str) -> SeedFile {
    SeedFile {
        name: name.to_owned(),
        bytes: text.as_bytes().to_vec(),
    }
}

fn copy(files: &[SeedFile]) -> Vec<SeedFile> {
    files
        .iter()
        .map(|file| SeedFile {
            name: file.name.clone(),
            bytes: file.bytes.clone(),
        })
        .collect()
}

fn every_file_and_pin_changes_the_hash_of(arch: Arch) {
    let version = WindowsGuest.semantics_version();
    let files = answer_disk_files(&probe_inputs(arch)).unwrap();
    let pins = all(arch);
    let base = definition_hash_of(&files, &pins, version);
    assert_eq!(base, definition_hash_of(&files, &pins, version), "a pure function");
    assert_eq!(
        base,
        definition_hash(arch),
        "the builder's hash is that of the rendered templates and the pins"
    );

    for at in 0..files.len() {
        let mut changed = copy(&files);
        changed[at].bytes.push(b'x');
        assert_ne!(
            base,
            definition_hash_of(&changed, &pins, version),
            "the text of {}",
            files[at].name
        );
        let mut changed = copy(&files);
        changed[at].name = "renamed".to_owned();
        assert_ne!(
            base,
            definition_hash_of(&changed, &pins, version),
            "the name of {}",
            files[at].name
        );
    }
    for at in 0..pins.len() {
        let other_hash = leak(format!("{}0", &pins[at].sha256[..63]));
        let other_url = leak(format!("{}x", pins[at].url));
        for changed in [
            Pin {
                what: pins[at].what,
                url: pins[at].url,
                sha256: other_hash,
            },
            Pin {
                what: pins[at].what,
                url: other_url,
                sha256: pins[at].sha256,
            },
            Pin {
                what: "another",
                url: pins[at].url,
                sha256: pins[at].sha256,
            },
        ] {
            let mut swapped: Vec<&Pin> = pins.to_vec();
            swapped[at] = &changed;
            assert_ne!(
                base,
                definition_hash_of(&files, &swapped, version),
                "the pin {}",
                pins[at].what
            );
        }
    }
    assert_ne!(
        base,
        definition_hash_of(&files, &pins, version + 1),
        "the semantics version"
    );
    assert_ne!(
        base,
        definition_hash_of(&files[1..], &pins, version),
        "a file taken away"
    );
}

#[skuld::test]
fn the_definition_hash_changes_with_each_file_and_each_pin() {
    every_file_and_pin_changes_the_hash_of(Arch::Amd64);
    every_file_and_pin_changes_the_hash_of(Arch::Arm64);
}

fn every_value_but_the_password_changes_the_hash_of(arch: Arch) {
    let version = WindowsGuest.semantics_version();
    let probe = probe_inputs(arch);
    let base = definition_hash(arch);
    let pins = all(arch);
    for (name, value) in values(&probe) {
        if name == "PASSWORD" {
            continue;
        }
        let mut changed = values(&probe);
        changed.iter_mut().find(|(known, _)| *known == name).unwrap().1 = format!("{value}x");
        let files = disk_files(TEMPLATES, &changed).unwrap();
        assert_ne!(base, definition_hash_of(&files, &pins, version), "{name}");
    }
}

#[skuld::test]
fn the_definition_hash_changes_with_every_value_the_templates_substitute_but_the_password() {
    every_value_but_the_password_changes_the_hash_of(Arch::Amd64);
    every_value_but_the_password_changes_the_hash_of(Arch::Arm64);
}

#[skuld::test]
fn the_definition_hash_does_not_collide_when_bytes_move_between_a_name_and_its_text() {
    let one = [file("ab", "c")];
    let other = [file("a", "bc")];
    assert_ne!(definition_hash_of(&one, &[], 1), definition_hash_of(&other, &[], 1));
}

#[skuld::test]
fn the_definition_hash_of_known_parts_is_pinned() {
    // Counts and fields in this order: a change to the layout is a change to every Windows base's key.
    let pin = Pin {
        what: "w",
        url: "u",
        sha256: "h",
    };
    assert_eq!(
        hex::encode(definition_hash_of(&[file("a", "b")], &[&pin], 1)),
        "424819f97ec7616b1476d1808e28db4c24f6df7d530231f4e7c667205060b63b"
    );
}

#[skuld::test]
fn the_x64_definition_hash_is_unchanged() {
    // Pinned: changing it rebuilds every existing x64 Windows base.
    assert_eq!(
        hex::encode(definition_hash(Arch::Amd64)),
        "ba0a4793b3866e1404a287eb9a5268de9533da4572d791c3ebb7630ee4ffef20"
    );
}

// arm64 ===============================================================================================================

pub(super) fn arm64_inputs() -> AnswerInputs<'static> {
    AnswerInputs {
        arch: Arch::Arm64,
        ..inputs()
    }
}

fn arm64_files() -> Vec<SeedFile> {
    answer_disk_files(&arm64_inputs()).unwrap()
}

#[skuld::test]
fn each_arch_hashes_only_its_own_pins_and_templates() {
    let version = WindowsGuest.semantics_version();
    let arm64 = answer_disk_files(&probe_inputs(Arch::Arm64)).unwrap();
    assert_eq!(
        definition_hash(Arch::Arm64),
        definition_hash_of(&arm64, &all(Arch::Arm64), version)
    );
    assert_ne!(definition_hash(Arch::Arm64), definition_hash(Arch::Amd64));
}

/// Measured with the arm64 ISO and virtio-win 0.1.302: Setup applies the components of the image's architecture only,
/// and the drivers are in `w11\ARM64`.
#[skuld::test]
fn an_arm64_answer_disk_names_arm64_components_and_the_arm64_driver_folders_and_nothing_of_amd64() {
    let answer = answer_file(&arm64_inputs()).unwrap();
    let components = answer.matches("<component ").count();
    assert!(components > 0);
    assert_eq!(
        answer.matches(r#"processorArchitecture="arm64""#).count(),
        components,
        "{answer}"
    );
    for pass in ["offlineServicing", "specialize"] {
        let paths = section(&answer, &format!("pass=\"{pass}\""), "<settings");
        for letter in DRIVE_LETTERS.chars() {
            for driver in ["viostor", "NetKVM", "vioserial"] {
                let path = format!("<Path>{letter}:\\{driver}\\w11\\ARM64</Path>");
                assert!(paths.contains(&path), "{pass}: {path}");
            }
        }
    }
    let winpe = rendered_with("winpe.cmd", &arm64_inputs());
    assert!(winpe.contains(r"\viostor\w11\ARM64\viostor.inf"), "{winpe}");
    for file in arm64_files() {
        let text = String::from_utf8(file.bytes).unwrap();
        assert!(!text.to_ascii_lowercase().contains("amd64"), "{}", file.name);
    }
}

/// An arm64 guest's markers go to the virtio-serial port, not COM1.
#[skuld::test]
fn an_arm64_guest_writes_its_markers_to_the_virtio_serial_port_and_never_to_com1() {
    let device = format!(r"\\.\Global\{VIRTIO_SERIAL_PORT}");
    let answer = answer_file(&arm64_inputs()).unwrap();
    assert!(
        answer.contains(&format!("(echo.&amp;echo DEVVM-PROGRESS=specialize)&gt;{device} ")),
        "{answer}"
    );
    let lib = rendered_with("lib.ps1", &arm64_inputs());
    assert!(lib.contains(&literal(&device)), "{lib}");
    assert!(lib.contains(r#"GetBytes("`n" + $line + "`n")"#), "{lib}");
    for file in arm64_files() {
        let text = String::from_utf8(file.bytes).unwrap();
        assert!(!text.contains("COM1") && !text.contains("SerialPort"), "{}", file.name);
    }
}

/// The specialize marker is rewritten, uncapped, until the virtio-serial port takes it.
#[skuld::test]
fn the_arm64_specialize_marker_is_written_again_until_the_port_takes_it() {
    let device = format!(r"\\.\Global\{VIRTIO_SERIAL_PORT}");
    let answer = answer_file(&arm64_inputs()).unwrap();
    let specialize = section(&answer, "pass=\"specialize\"", "<settings");
    let command = section(specialize, "<Order>2</Order>", "</Path>");
    assert!(command.contains("for /l %i in (0,0,1) do @("), "{command}");
    assert!(
        command.contains(&format!("&gt;{device} 2&gt;nul &amp;&amp; exit 0 || ")),
        "{command}"
    );
    assert!(
        !command.contains("exit /b 0"),
        "a failed write ends the command: {command}"
    );
}

#[skuld::test]
fn the_arm64_bootstrap_downloads_and_checks_the_arm64_tools() {
    let bootstrap = rendered_with("bootstrap.ps1", &arm64_inputs());
    let tools = tools(Arch::Arm64);
    for pin in [&tools.openssh, &tools.powershell, &tools.ssh_broker] {
        assert!(
            bootstrap.contains(&format!("Get-Pinned {} {}", literal(pin.url), literal(pin.sha256))),
            "{}",
            pin.what
        );
    }
}
