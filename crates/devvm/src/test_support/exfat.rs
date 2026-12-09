//! An exFAT volume for the tests that need one. Windows only: it is attached with diskpart.

use std::path::{Path, PathBuf};

use crate::host;
use crate::test_groups::{Group, exfat_volume};
use crate::test_harness::EXFAT_VOLUME;

/// The drive letter of the volume.
const LETTER: &str = "R";

/// A virtual disk formatted exFAT and mounted at `R:`, detached when dropped.
pub struct ExfatVolume {
    script_dir: tempfile::TempDir,
    file: PathBuf,
}

/// The exFAT volume, attached once per test process and detached when its tests end. An attach takes the drive letter,
/// which a detach is not known to have given back by the time diskpart returns, so one test process never attaches
/// twice: a failed attach is kept, and every test that needs the volume fails naming it. CI only: it attaches a disk to
/// the machine it runs on.
#[skuld::fixture(scope = process, serial = EXFAT_VOLUME)]
fn exfat_volume_attached(#[fixture(exfat_volume)] _group: &Group) -> Result<Result<ExfatVolume, String>, String> {
    Ok(ExfatVolume::attach())
}

/// A new, empty directory on the exFAT volume for one test, removed after it. The tests that take one run one at a
/// time (`serial` with the group's label).
#[skuld::fixture(deref, serial = EXFAT_VOLUME)]
pub fn exfat_dir(
    #[fixture(exfat_volume_attached)] attached: &Result<ExfatVolume, String>,
) -> Result<skuld::TempDir, String> {
    let volume = attached
        .as_ref()
        .map_err(|e| format!("the exFAT volume could not be attached in this test process: {e}"))?;
    skuld::TempDir::new_in(volume.root()).map_err(|e| format!("cannot create a directory on the exFAT volume: {e}"))
}

/// Runs the diskpart script `lines`, which must succeed.
fn diskpart(script_dir: &Path, lines: &[String]) -> Result<(), String> {
    let script = script_dir.join("script.txt");
    std::fs::write(&script, lines.join("\r\n")).map_err(|e| format!("cannot write {}: {e}", script.display()))?;
    let mut cmd = std::process::Command::new("diskpart");
    cmd.arg("/s").arg(&script);
    host::current().quiet(&mut cmd);
    let output = cmd.output().map_err(|e| format!("cannot run diskpart: {e}"))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(format!(
            "diskpart {lines:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}

impl ExfatVolume {
    fn attach() -> Result<ExfatVolume, String> {
        let script_dir = tempfile::tempdir().map_err(|e| format!("cannot make a directory for diskpart: {e}"))?;
        let file = script_dir.path().join("exfat.vhd");
        // Made before the script runs, so a step failing after `attach vdisk` still detaches the disk; the detach of a
        // disk never attached fails, and is only said.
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
        )?;
        Ok(volume)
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
        // Not a panic: a test's own failure is the one to report, and the runner is thrown away. Said, so a disk left
        // attached is explained.
        let script = self.script_dir.path().join("detach.txt");
        let _ = std::fs::write(&script, lines.join("\r\n"));
        let mut cmd = std::process::Command::new("diskpart");
        cmd.arg("/s").arg(&script);
        host::current().quiet(&mut cmd);
        match cmd.output() {
            Ok(output) if output.status.success() => {}
            Ok(output) => eprintln!(
                "detaching the exFAT virtual disk {} failed: {}",
                self.file.display(),
                String::from_utf8_lossy(&output.stdout)
            ),
            Err(e) => eprintln!("cannot run diskpart to detach {}: {e}", self.file.display()),
        }
    }
}
