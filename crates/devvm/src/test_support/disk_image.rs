//! A volume other than the one the tests' files are on. macOS only: an HFS+ disk image attached with hdiutil.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
/// ejected it first. Known by its image, not its /dev/diskN: macOS gives a detached disk's node to the next disk.
pub struct AttachedDisk {
    image: PathBuf,
}

/// Attaches the raw image `image` (a seed devvm writes) without mounting it. Needs the `disk_image` group.
pub fn attach_raw(image: &Path) -> Result<AttachedDisk, String> {
    hdiutil(
        &["attach", "-nomount", "-imagekey", "diskimage-class=CRawDiskImage"],
        image,
    )?;
    let disk = AttachedDisk {
        image: image.to_owned(),
    };
    match disk.device()? {
        Some(_) => Ok(disk),
        None => Err(format!("hdiutil info does not list {} as attached", image.display())),
    }
}

impl AttachedDisk {
    /// Whether the image is still attached.
    pub fn attached(&self) -> bool {
        self.device().unwrap().is_some()
    }

    /// The disk's device while the image is attached.
    pub fn device(&self) -> Result<Option<String>, String> {
        let images = attached_images()?;
        let images = images["images"]
            .as_array()
            .ok_or("hdiutil info has no list of images")?;
        let Some(image) = images
            .iter()
            .find(|image| image["image-path"].as_str() == self.image.to_str())
        else {
            return Ok(None);
        };
        image["system-entities"][0]["dev-entry"]
            .as_str()
            .map(|device| Some(device.to_owned()))
            .ok_or_else(|| format!("hdiutil info lists no device for {}", self.image.display()))
    }
}

impl Drop for AttachedDisk {
    fn drop(&mut self) {
        let detached = self.device().and_then(|device| match device {
            Some(device) => hdiutil(&["detach", "-quiet"], Path::new(&device)),
            None => Ok(()),
        });
        // Not a panic: a test's own failure is the one to report.
        if let Err(e) = detached {
            eprintln!("{e}");
        }
    }
}

/// `hdiutil info -plist`, as JSON.
fn attached_images() -> Result<serde_json::Value, String> {
    let mut info = Command::new("hdiutil")
        .args(["info", "-plist"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run hdiutil info: {e}"))?;
    let json = Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(info.stdout.take().expect("stdout is piped"))
        .output()
        .map_err(|e| format!("cannot run plutil: {e}"))?;
    let status = info.wait().map_err(|e| format!("cannot wait for hdiutil info: {e}"))?;
    if !status.success() {
        return Err(format!("hdiutil info ended with {status}"));
    }
    if !json.status.success() {
        return Err(format!(
            "plutil -convert json ended with {}: {}",
            json.status,
            String::from_utf8_lossy(&json.stderr)
        ));
    }
    serde_json::from_slice(&json.stdout).map_err(|e| format!("plutil printed no JSON: {e}"))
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
