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

/// A raw disk image attached as a disk with its volume left unmounted, detached when dropped unless something
/// ejected it first.
pub struct AttachedDisk {
    device: PathBuf,
}

/// Attaches the raw image `image` (a seed devvm writes) without mounting it. Needs the `disk_image` group.
pub fn attach_raw(image: &Path) -> Result<AttachedDisk, String> {
    let stdout = hdiutil(
        &["attach", "-nomount", "-imagekey", "diskimage-class=CRawDiskImage"],
        image,
    )?;
    let device = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("hdiutil attach printed no device for {}", image.display()))?;
    Ok(AttachedDisk {
        device: PathBuf::from(device),
    })
}

impl AttachedDisk {
    /// Whether the disk is still attached.
    pub fn attached(&self) -> bool {
        self.device.exists()
    }
}

impl Drop for AttachedDisk {
    fn drop(&mut self) {
        if self.attached()
            && let Err(e) = hdiutil(&["detach", "-quiet"], &self.device)
        {
            eprintln!("{e}");
        }
    }
}

/// Runs `hdiutil <args> <path>`, which must succeed, and returns its stdout.
fn hdiutil(args: &[&str], path: &Path) -> Result<String, String> {
    let output = Command::new("hdiutil")
        .args(args)
        .arg(path)
        .output()
        .map_err(|e| format!("cannot run hdiutil {args:?}: {e}"))?;
    match output.status.success() {
        true => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        false => Err(format!(
            "hdiutil {args:?} {} ended with {}: {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}
