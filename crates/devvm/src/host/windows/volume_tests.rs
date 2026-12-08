use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
use windows_sys::Win32::System::SystemServices::FILE_CS_FLAG_CASE_SENSITIVE_DIR;

use super::ignores_case;
use crate::ErrorKind;
use crate::host;
use crate::host::names::NameFolding;
use crate::instance::locks::Locks;
use crate::store::lock::FileLock;
use crate::test_groups::{Group, exfat_volume};

/// The drive letter of the volume. The facts spike used the same one on the runner.
const LETTER: &str = "R";

/// A virtual disk formatted exFAT and mounted at `R:`, detached when dropped.
struct ExfatVolume {
    script_dir: tempfile::TempDir,
    file: PathBuf,
}

/// Runs the diskpart script `lines`, which fails the test unless diskpart succeeds.
fn diskpart(script_dir: &Path, lines: &[String]) {
    let script = script_dir.join("script.txt");
    std::fs::write(&script, lines.join("\r\n")).unwrap();
    let mut cmd = std::process::Command::new("diskpart");
    cmd.arg("/s").arg(&script);
    host::current().quiet(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "diskpart {lines:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

impl ExfatVolume {
    fn attach() -> ExfatVolume {
        let script_dir = tempfile::tempdir().unwrap();
        let file = script_dir.path().join("exfat.vhd");
        diskpart(
            script_dir.path(),
            &[
                format!("create vdisk file=\"{}\" maximum=256 type=expandable", file.display()),
                "attach vdisk".to_owned(),
                "create partition primary".to_owned(),
                "format fs=exfat quick label=devvm".to_owned(),
                format!("assign letter={LETTER}"),
            ],
        );
        ExfatVolume { script_dir, file }
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!("{LETTER}:\\"))
    }
}

impl Drop for ExfatVolume {
    fn drop(&mut self) {
        let lines = [
            format!("select vdisk file=\"{}\"", self.file.display()),
            "detach vdisk".to_owned(),
        ];
        // Not a panic: the test's own failure is the one to report, and the runner is thrown away.
        let script = self.script_dir.path().join("detach.txt");
        let _ = std::fs::write(&script, lines.join("\r\n"));
        let mut cmd = std::process::Command::new("diskpart");
        cmd.arg("/s").arg(&script);
        host::current().quiet(&mut cmd);
        let _ = cmd.output();
    }
}

/// CI only: it attaches a disk to the machine it runs on.
#[skuld::test]
fn an_exfat_volume_has_no_posix_unlink_rename_and_a_lock_take_there_is_not_supported(
    #[fixture(exfat_volume)] _group: &Group,
) {
    let volume = ExfatVolume::attach();
    let state = volume.root().join("state");
    std::fs::create_dir(&state).unwrap();

    let lock = FileLock::open(&state.join("probe.lock")).unwrap();
    assert!(!lock.volume_has_posix_unlink_rename().unwrap());

    let locks = Locks::new(state.join("locks"), host::current());
    let error = locks.excluding_readers(&mut || {}, || ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
    assert!(error.message().contains("NTFS or ReFS"), "{}", error.message());
}

/// Whether the directory `dir` finds the file it was given as `made` by the name `asked`.
fn finds(dir: &Path, made: &str, asked: &str) -> bool {
    std::fs::write(dir.join(made), b"").unwrap();
    let found = dir.join(asked).exists();
    std::fs::remove_file(dir.join(made)).unwrap();
    found
}

/// A temporary directory finds a file by its other case but not by its decomposed name, as the host says.
#[skuld::test]
fn the_name_folding_of_a_temporary_directory_is_what_the_volume_does() {
    let dir = tempfile::tempdir().unwrap();
    let measured = NameFolding {
        case: finds(dir.path(), "x", "X"),
        normalization: finds(dir.path(), "caf\u{e9}", "cafe\u{301}"),
    };
    assert_eq!(
        measured,
        NameFolding {
            case: true,
            normalization: false
        }
    );
    assert_eq!(host::current().name_folding(dir.path()).unwrap(), measured);
}

/// A volume with no per-directory case flag refuses the query, and Win32 ignores case there.
#[skuld::test]
fn a_volume_that_refuses_the_case_query_ignores_case() {
    for code in [ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED] {
        assert!(ignores_case(Err(std::io::Error::from_raw_os_error(code as i32))).unwrap());
    }
    let denied = ignores_case(Err(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))).unwrap_err();
    assert_eq!(denied.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    assert!(ignores_case(Ok(0)).unwrap());
    assert!(!ignores_case(Ok(FILE_CS_FLAG_CASE_SENSITIVE_DIR)).unwrap());
}

/// CI only: it attaches a disk to the machine it runs on, at the drive letter the other exFAT test takes, so it runs
/// alone. exFAT has no case flag to read, and finds a file by its other case.
#[skuld::test(serial)]
fn an_exfat_volume_ignores_case_as_the_host_says(#[fixture(exfat_volume)] _group: &Group) {
    let volume = ExfatVolume::attach();
    let dir = volume.root().join("names");
    std::fs::create_dir(&dir).unwrap();

    assert!(finds(&dir, "x", "X"));
    assert!(host::current().name_folding(&dir).unwrap().case);
}
