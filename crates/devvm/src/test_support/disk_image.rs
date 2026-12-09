//! A volume other than the one the tests' files are on. macOS only: an HFS+ disk image attached with hdiutil.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::test_groups::{Group, disk_image};

/// The name of the mount point in the volume's directory.
const MOUNT: &str = "mnt";

/// An HFS+ volume, which cannot clone files, mounted in a temporary directory and detached when dropped.
pub struct HfsVolume {
    dir: tempfile::TempDir,
}

/// An HFS+ volume of its own for one test.
#[skuld::fixture]
pub fn hfs_volume(#[fixture(disk_image)] _group: &Group) -> Result<HfsVolume, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("cannot make a directory for the disk image: {e}"))?;
    let image = dir.path().join("hfs.dmg");
    hdiutil(
        &[
            "create", "-quiet", "-size", "8m", "-fs", "HFS+", "-volname", "devvm", "-layout", "NONE",
        ],
        &image,
    )?;
    let mount = dir.path().join(MOUNT);
    std::fs::create_dir(&mount).map_err(|e| format!("cannot make the mount point: {e}"))?;
    let mount = mount.to_str().ok_or("the mount point is not UTF-8")?;
    hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", mount], &image)?;
    Ok(HfsVolume { dir })
}

impl HfsVolume {
    /// Where the volume is mounted.
    pub fn root(&self) -> PathBuf {
        self.dir.path().join(MOUNT)
    }
}

impl Drop for HfsVolume {
    fn drop(&mut self) {
        // Not a panic: a test's own failure is the one to report. Said, so an image left attached is explained.
        if let Err(e) = hdiutil(&["detach", "-quiet"], &self.root()) {
            eprintln!("{e}");
        }
    }
}

/// Runs `hdiutil <args> <path>`, which must succeed.
fn hdiutil(args: &[&str], path: &Path) -> Result<(), String> {
    let output = Command::new("hdiutil")
        .args(args)
        .arg(path)
        .output()
        .map_err(|e| format!("cannot run hdiutil {args:?}: {e}"))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(format!(
            "hdiutil {args:?} {} ended with {}: {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}
