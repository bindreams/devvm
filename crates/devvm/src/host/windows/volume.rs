//! What the volume of a file, or a directory of it, can do, and how much room it has.

use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use crate::host::names::NameFolding;

use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileCaseSensitiveInfo, GetDiskFreeSpaceExW, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW,
};
use windows_sys::Win32::System::SystemServices::{FILE_CS_FLAG_CASE_SENSITIVE_DIR, FILE_SUPPORTS_POSIX_UNLINK_RENAME};

#[cfg(test)]
#[path = "volume_tests.rs"]
mod volume_tests;

/// [`Host::volume_has_posix_unlink_rename`](crate::host::Host::volume_has_posix_unlink_rename).
pub(super) fn has_posix_unlink_rename(file: &File) -> std::io::Result<bool> {
    let mut flags = 0u32;
    // SAFETY: the handle is open; the out pointer is a `u32`, and the other out pointers and buffers are null with
    // size 0.
    let read = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if read == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(flags & FILE_SUPPORTS_POSIX_UNLINK_RENAME != 0)
}

/// [`Host::name_folding`](crate::host::Host::name_folding) of `existing`, a directory that is there: NTFS keeps names
/// as they are spelled, and Win32 opens a name ignoring case unless the directory has the case-sensitivity flag. A
/// link to a directory is followed.
pub(super) fn name_folding(existing: &Path) -> std::io::Result<NameFolding> {
    Ok(NameFolding {
        case: ignores_case(case_flags(existing))?,
        normalization: false,
    })
}

/// Whether a directory with the case-sensitivity `flags` ignores case. A volume with no such flag (FAT32, exFAT, SMB,
/// Windows before 1803) refuses the query with `ERROR_INVALID_PARAMETER` or `ERROR_NOT_SUPPORTED`, and Win32 opens
/// names ignoring case there.
fn ignores_case(flags: std::io::Result<u32>) -> std::io::Result<bool> {
    const NO_FLAG: [i32; 2] = [ERROR_INVALID_PARAMETER as i32, ERROR_NOT_SUPPORTED as i32];
    match flags {
        Ok(flags) => Ok(flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR == 0),
        Err(e) if e.raw_os_error().is_some_and(|code| NO_FLAG.contains(&code)) => Ok(true),
        Err(e) => Err(e),
    }
}

/// The case-sensitivity flags of the directory `existing` (`FileCaseSensitiveInfo`).
fn case_flags(existing: &Path) -> std::io::Result<u32> {
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(existing)?;
    let mut info = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
    // SAFETY: the handle is open, and the buffer is a `FILE_CASE_SENSITIVE_INFO` of the size passed.
    let read = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw mut info).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    if read == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.Flags)
}

/// [`Host::free_space`](crate::host::Host::free_space) of `existing`, a directory that is there: the bytes free to the
/// caller, which a quota can make fewer than the volume has.
pub(super) fn free_bytes(existing: &Path) -> std::io::Result<u64> {
    let path = super::wide(existing)?;
    let mut free = 0u64;
    // SAFETY: `path` is NUL-terminated; the out pointer is a `u64`, and the other two out pointers are null, which
    // the call allows.
    let read = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &raw mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    if read == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(free)
}
