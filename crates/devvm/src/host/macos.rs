//! What a macOS host does in its own way: HVF, a session of its own for a VM, the volume's name rules, APFS clones and
//! the OS version.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::names::NameFolding;
use super::{Accel, Unavailable, failed};
use crate::Arch;

#[cfg(test)]
#[path = "macos_tests.rs"]
mod macos_tests;

/// HVF runs arm64 guests; amd64 guests are emulated.
pub(super) fn accelerator(arch: Arch) -> Result<Accel, Unavailable> {
    match arch {
        Arch::Arm64 => hvf(hv_support()),
        Arch::Amd64 => Ok(Accel::Tcg),
    }
}

/// HVF, on a Mac whose `kern.hv_support` reads `support`.
fn hvf(support: io::Result<bool>) -> Result<Accel, Unavailable> {
    match support {
        Ok(true) => Ok(Accel::Hvf),
        Ok(false) => Err(Unavailable {
            missing: "this Mac has no Hypervisor.framework support (kern.hv_support is 0)".to_owned(),
        }),
        Err(e) => Err(Unavailable {
            missing: format!("cannot read kern.hv_support: {e}"),
        }),
    }
}

fn hv_support() -> io::Result<bool> {
    let mut value: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated, `value` is a `c_int` of `size` bytes, and no new value is given.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.hv_support".as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value != 0)
}

/// cosca's `Session` containment `setsid`s the child (its default puts the child in a process group of its own inside
/// devvm's session). cosca contains the session leader by the inherited-fd marker; one whose marker it could not
/// install it contains by the session, which the process can leave, so the marker is required.
pub(super) fn detach(cmd: &mut cosca::Command) -> Option<cosca::Containment> {
    cmd.contain_with(cosca::ContainMode::Session);
    Some(cosca::Containment::FdMarker)
}

/// APFS compares names normalized and HFS+ stores them decomposed, so every volume ignores normalization; only case
/// is asked.
pub(super) fn name_folding(existing: &Path) -> io::Result<NameFolding> {
    let path = c_path(existing)?;
    // `pathconf` returns -1 without setting `errno` for a value the volume does not have, so `errno` starts at 0.
    // SAFETY: `__error` is this thread's `errno`.
    unsafe { *libc::__error() = 0 };
    // SAFETY: the path is NUL-terminated.
    let answer = unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    let errno = io::Error::last_os_error();
    Ok(NameFolding {
        case: ignores_case(answer, errno)?,
        normalization: true,
    })
}

/// Whether a volume ignores case, from `pathconf(_PC_CASE_SENSITIVE)`'s `answer` and the `errno` after it. A volume
/// that does not say (-1 with `errno` unset, or `EINVAL`) ignores case: refusing twins is the safe side.
fn ignores_case(answer: libc::c_long, errno: io::Error) -> io::Result<bool> {
    match (answer, errno.raw_os_error()) {
        (-1, Some(0 | libc::EINVAL)) => Ok(true),
        (-1, _) => Err(errno),
        (0, _) => Ok(true),
        _ => Ok(false),
    }
}

/// `<sys/clonefile.h>`; the `libc` crate does not have it.
const CLONE_NOFOLLOW: u32 = 0x0001;

/// `clonefile` with `CLONE_NOFOLLOW`.
pub(super) fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    let paths = c_path(from).and_then(|source| Ok((source, c_path(to)?)));
    let cloned = paths.and_then(|(source, target)| {
        // SAFETY: both paths are NUL-terminated.
        match unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), CLONE_NOFOLLOW) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    });
    cloned.map_err(|e| clone_error(from, to, e))
}

/// The failure `e` of a clone of `from` to `to`, naming both.
fn clone_error(from: &Path, to: &Path, e: io::Error) -> io::Error {
    let why = match e.raw_os_error() {
        Some(libc::EXDEV) => ": they are on different volumes",
        Some(libc::ENOTSUP) => ": the volume cannot clone files",
        _ => "",
    };
    failed(
        format_args!("cannot clone {} to {}{why}", from.display(), to.display()),
        e,
    )
}

pub(super) fn macos_version() -> Option<(u32, u32)> {
    major_minor(&product_version().ok()?)
}

/// `kern.osproductversion`, such as `27.2.1`.
fn product_version() -> io::Result<String> {
    let name = c"kern.osproductversion";
    let mut size = 0;
    // SAFETY: the name is NUL-terminated; a null buffer asks for the size alone.
    let asked = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut bytes = vec![0u8; size];
    // SAFETY: `bytes` holds `size` bytes, and no new value is given.
    let read = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(size);
    let text = CStr::from_bytes_until_nul(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(text.to_string_lossy().into_owned())
}

/// The major and minor numbers of a product version: `27.2.1` is `(27, 2)`, `27` is `(27, 0)`.
fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(minor) => minor.parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}
