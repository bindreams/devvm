//! An exFAT volume for the tests that need one. Windows only: it is attached with diskpart.

use std::path::{Path, PathBuf};

use crate::host;
use crate::test_groups::{Group, exfat_volume};
use crate::test_harness::EXFAT_VOLUME;

/// The drive letter of the volume. The facts spike used the same one on the runner.
const LETTER: &str = "R";

/// A virtual disk formatted exFAT and mounted at `R:`, detached when dropped.
pub struct ExfatVolume {
    script_dir: tempfile::TempDir,
    file: PathBuf,
}

/// The exFAT volume of one test. Every test that takes it holds the drive letter, so they run one at a time (`serial`
/// with the group's label). CI only: it attaches a disk to the machine it runs on.
#[skuld::fixture(scope = test, serial = EXFAT_VOLUME)]
pub fn exfat_drive(#[fixture(exfat_volume)] _group: &Group) -> Result<ExfatVolume, String> {
    Ok(ExfatVolume::attach())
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
        // Made before the script runs, so a step failing after `attach vdisk` still detaches the disk; the detach of a
        // disk never attached fails quietly.
        let volume = ExfatVolume { script_dir, file };
        diskpart(
            volume.script_dir.path(),
            &[
                format!(
                    "create vdisk file=\"{}\" maximum=256 type=expandable",
                    volume.file.display()
                ),
                "attach vdisk".to_owned(),
                "create partition primary".to_owned(),
                "format fs=exfat quick label=devvm".to_owned(),
                format!("assign letter={LETTER}"),
            ],
        );
        volume
    }

    pub fn root(&self) -> PathBuf {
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
