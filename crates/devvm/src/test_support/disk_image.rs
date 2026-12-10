//! Disk images attached with hdiutil, macOS only: an HFS+ volume other than the one the tests' files are on, and a raw
//! image attached unmounted.

use std::io::Write;
use std::os::unix::fs::MetadataExt;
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
    let path = dir.path().join("hfs.dmg");
    hdiutil(
        &[
            "create", "-quiet", "-size", "8m", "-fs", "HFS+", "-volname", "devvm", "-layout", "NONE",
        ],
        Some(&path),
    )?;
    let mount = dir.path().join(MOUNT);
    std::fs::create_dir(&mount).map_err(|e| format!("cannot make the mount point: {e}"))?;
    let mount = mount.to_str().ok_or("the mount point is not UTF-8")?;
    hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", mount], Some(&path))?;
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
        // By its mount point, a directory of this volume's own, which no other disk is mounted on. Not a panic: a
        // test's own failure is the one to report. Said, so an image left attached is explained.
        if let Err(e) = hdiutil(&["detach", "-quiet"], Some(&self.root())) {
            eprintln!("{e}");
        }
    }
}

/// A raw disk image attached as a disk with its volume left unmounted, detached when dropped unless something
/// ejected it first.
///
/// Its disk is named only by the /dev/diskN a lookup just made, as nothing else names it: hdiutil detaches by device
/// alone, and diskutil knows no UUID of the disk, only the volume's, which comes from the FAT serial every devvm seed
/// shares (`diskutil eject` by it picked one of two such disks). So if the disk is ejected and another attached
/// between a lookup and its use, that other disk is the one detached or mounted. A limit of this attended test code:
/// it takes a person ejecting and attaching disks during the run, as the scripts under test have exited by then.
pub struct AttachedDisk {
    image: Image,
}

/// Attaches the raw image `path` (a seed devvm writes) without mounting it, and returns once Disk Arbitration names its
/// volume CIDATA, the name the seed daemon looks for. Needs the `disk_image` group.
pub fn attach_raw(path: &Path) -> Result<AttachedDisk, String> {
    let image = Image::of(path)?;
    hdiutil(
        &["attach", "-nomount", "-imagekey", "diskimage-class=CRawDiskImage"],
        Some(path),
    )?;
    // Built at once, so every error below detaches the image as the disk drops.
    let disk = AttachedDisk { image };
    let device = disk
        .device()?
        .ok_or_else(|| format!("hdiutil info does not list {} as attached", path.display()))?;
    wait_for_cidata(&disk.image, &device)?;
    Ok(disk)
}

impl AttachedDisk {
    /// Whether the image is still attached.
    pub fn attached(&self) -> bool {
        self.device().unwrap().is_some()
    }

    /// The disk's device while the image is attached.
    pub fn device(&self) -> Result<Option<String>, String> {
        self.image.device()
    }

    /// Mounts the disk's volume at `point`, an existing directory.
    pub fn mount(&self, point: &Path, read_only: bool) -> Result<(), String> {
        let device = self
            .device()?
            .ok_or_else(|| format!("{} is not attached", self.image.path.display()))?;
        let mut command = Command::new("diskutil");
        command.arg("mount");
        if read_only {
            command.arg("readOnly");
        }
        printed(command.arg("-mountPoint").arg(point).arg(&device)).map(drop)
    }
}

impl Drop for AttachedDisk {
    fn drop(&mut self) {
        self.image.detach();
    }
}

/// An image file, known by its device and inode: hdiutil may name it by another spelling, and macOS gives a detached
/// disk's /dev/diskN to the next disk, so a device is good only as long as the lookup that found it.
struct Image {
    path: PathBuf,
    file: (u64, u64),
}

impl Image {
    fn of(path: &Path) -> Result<Image, String> {
        let file = file_identity(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Ok(Image {
            path: path.to_owned(),
            file,
        })
    }

    /// The device of the disk this image is attached as, if it is.
    fn device(&self) -> Result<Option<String>, String> {
        let images = plist_json(&hdiutil(&["info", "-plist"], None)?)?;
        let images = images["images"]
            .as_array()
            .ok_or("hdiutil info has no list of images")?;
        // An image whose file is gone or unreadable is not this one, whose file is in place.
        let Some(attached) = images.iter().find(|attached| {
            attached["image-path"]
                .as_str()
                .is_some_and(|path| file_identity(Path::new(path)).is_ok_and(|identity| identity == self.file))
        }) else {
            return Ok(None);
        };
        attached["system-entities"][0]["dev-entry"]
            .as_str()
            .map(|device| Some(device.to_owned()))
            .ok_or_else(|| format!("hdiutil info lists no device for {}", self.path.display()))
    }

    /// Detaches the image if it is attached, by the device a lookup made just now names. Not a panic: a test's own failure is the one to report. Said, so an image left attached is
    /// explained.
    fn detach(&self) {
        let detached = match self.device() {
            Ok(Some(device)) => hdiutil(&["detach", "-quiet"], Some(Path::new(&device))).map(drop),
            Ok(None) => Ok(()),
            Err(e) => Err(format!(
                "cannot tell whether {} is still attached: {e}; detach it with `hdiutil detach` and the device \
                 `hdiutil info` lists for it",
                self.path.display()
            )),
        };
        if let Err(e) = detached {
            eprintln!("{e}");
        }
    }
}

/// Returns once `diskutil info` names the volume on `device` CIDATA. Disk Arbitration may probe the disk after hdiutil
/// returns, and till then the seed daemon finds no seed and says it waits. `diskutil info` not knowing the disk is an
/// error only once `image` is no longer attached on `device`.
fn wait_for_cidata(image: &Image, device: &str) -> Result<(), String> {
    loop {
        // With -plist, diskutil prints its error as a property list on stdout and exits 1.
        let output = Command::new("diskutil")
            .args(["info", "-plist", device])
            .output()
            .map_err(|e| format!("cannot run diskutil info: {e}"))?;
        let info = plist_json(&output.stdout)?;
        if output.status.success() {
            if info["VolumeName"] == "CIDATA" {
                return Ok(());
            }
        } else {
            // diskutil gives no error number, only `ExitCode` 1 as for every failure; the message is a literal in
            // the binary, not localized.
            let message = info["ErrorMessage"].as_str().unwrap_or_default();
            if !message.starts_with("Could not find disk") || image.device()?.as_deref() != Some(device) {
                return Err(format!(
                    "diskutil info {device} ended with {}: {message}",
                    output.status
                ));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The device and inode of the file at `path`.
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// The property list `plist` as JSON, converted by plutil.
fn plist_json(plist: &[u8]) -> Result<serde_json::Value, String> {
    let mut plutil = Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run plutil: {e}"))?;
    let mut stdin = plutil.stdin.take().expect("stdin is piped");
    // Written beside the read of plutil's output, so neither pipe can fill while the other waits.
    let json = std::thread::scope(|scope| {
        let written = scope.spawn(move || stdin.write_all(plist));
        let json = plutil.wait_with_output();
        (written.join().expect("the write to plutil does not panic"), json)
    });
    let json = match json {
        (Err(e), _) => return Err(format!("cannot write to plutil: {e}")),
        (Ok(()), Err(e)) => return Err(format!("cannot wait for plutil: {e}")),
        (Ok(()), Ok(json)) => json,
    };
    if !json.status.success() {
        return Err(format!(
            "plutil -convert json ended with {}: {}",
            json.status,
            String::from_utf8_lossy(&json.stderr)
        ));
    }
    serde_json::from_slice(&json.stdout).map_err(|e| format!("plutil printed no JSON: {e}"))
}

/// Runs `hdiutil <args> [<path>]`, which must succeed, and returns what it printed.
fn hdiutil(args: &[&str], path: Option<&Path>) -> Result<Vec<u8>, String> {
    printed(Command::new("hdiutil").args(args).args(path))
}

/// Runs `command`, which must succeed, and returns what it printed.
fn printed(command: &mut Command) -> Result<Vec<u8>, String> {
    let output = command.output().map_err(|e| format!("cannot run {command:?}: {e}"))?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(format!(
            "{command:?} ended with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}
