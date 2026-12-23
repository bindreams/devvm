//! A hold on Windows: the file open with share mode 0, or, for a shared hold, one that lets others only read.
//!
//! A final name is never delete-pending from our deletes (the rename away comes before the mark), so no call here looks
//! for that.

use std::fs::File;
use std::mem::{offset_of, size_of};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use cosca::identity::ProcessId;
use windows_sys::Win32::Foundation::{DuplicateHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo,
    FileDispositionInfoEx, FileRenameInfo, FileRenameInfoEx, OPEN_ALWAYS, OPEN_EXISTING, SetFileInformationByHandle,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};
use windows_sys::Win32::System::WindowsProgramming::FILE_RENAME_FLAG_POSIX_SEMANTICS;

use super::create_file::{Failure, open};
use super::file_id;
use super::wide;
use crate::host::{DELETING_DRAW_BYTES, FileId, HeldFile, Hold, HoldOutcome, deleting_name, is_a_link, is_absent};
use crate::random;

/// Marks `file`, open with `DELETE` access, for deletion: `FileDispositionInfoEx` with `FILE_DISPOSITION_FLAG_DELETE`
/// and `flags`. POSIX semantics unlink the name when the file object closes, whoever else has the file open. Where the
/// file system or Windows has no `*Ex` form, `FileDispositionInfo` deletes the file when the last handle closes
/// (`std`'s `win32_delete`), and `flags` do not apply.
fn mark_deleted(file: &File, flags: u32) -> Result<(), Failure> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | flags,
    };
    // SAFETY: the handle is open with `DELETE` access, and the buffer is a `FILE_DISPOSITION_INFO_EX` of the size
    // passed.
    let marked = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if marked != 0 {
        return Ok(());
    }
    let failure = Failure::last();
    if !failure.is_unsupported() {
        return Err(failure);
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: as above, with a `FILE_DISPOSITION_INFO`.
    let marked = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if marked == 0 {
        return Err(Failure::last());
    }
    Ok(())
}

/// A file open with the share mode of a hold, exclusive or shared.
#[derive(Debug)]
struct SharingFile(File);

/// The exclusive hold.
#[derive(Debug)]
pub(super) struct WindowsHold {
    held: SharingFile,
    /// Where the file was taken, absolute: the directory it is renamed in before it is deleted.
    path: PathBuf,
}

impl WindowsHold {
    /// `path` is absolute.
    fn of(file: File, path: PathBuf) -> WindowsHold {
        WindowsHold {
            held: SharingFile(file),
            path,
        }
    }

    /// Renames the file through its handle to its deleting name ([`deleting_name`]) for the digits `draw` gives, with
    /// POSIX semantics, which let the rename go through while somebody has the file open (`FileRenameInfoEx`); where
    /// the file system has none, `FileRenameInfo`. The name is drawn for this delete alone, so it is never one that
    /// another delete, a duplicate of another file or a scanner still has. The name the file had is free from here on,
    /// though the file keeps existing until every handle to it is closed.
    ///
    /// Falls back where [`Failure::is_unsupported`], and returns the fallback's error when it fails too. A name that is
    /// taken is not replaced: the digits are drawn again, with no limit on the draws. Taken is a file there
    /// (`AlreadyExists`), or a file there whose deletion is pending (a delete between its mark and the close of its file
    /// object), which some Windows builds refuse with `ERROR_ACCESS_DENIED` ([`Failure::is_delete_pending`]) and others
    /// with `AlreadyExists`.
    fn rename_away_with(&self, draw: &mut dyn FnMut() -> [u8; DELETING_DRAW_BYTES]) -> std::io::Result<()> {
        loop {
            let name = wide(&deleting_name(&self.path, draw()))?;
            match self.rename_to(&name) {
                Err(failure)
                    if failure.error.kind() == std::io::ErrorKind::AlreadyExists || failure.is_delete_pending() =>
                {
                    continue;
                }
                renamed => return Ok(renamed?),
            }
        }
    }

    /// Renames the file to `name`, a NUL-terminated wide path, which is not replaced if it exists.
    fn rename_to(&self, name: &[u16]) -> Result<(), Failure> {
        let name = &name[..name.len() - 1]; // the NUL: the name's length is stated, not terminated
        let name_bytes = std::mem::size_of_val(name);
        // `u64` units give the buffer the alignment of `FILE_RENAME_INFO`.
        let mut buffer =
            vec![0u64; (offset_of!(FILE_RENAME_INFO, FileName) + name_bytes).div_ceil(size_of::<u64>()) + 1];
        let size = (buffer.len() * size_of::<u64>()) as u32;
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the buffer is zeroed, aligned for `FILE_RENAME_INFO` and holds the header and the name, whose
        // characters are copied to where `FileName` begins.
        unsafe {
            (*info).FileNameLength = name_bytes as u32;
            std::ptr::copy_nonoverlapping(name.as_ptr(), (&raw mut (*info).FileName).cast::<u16>(), name.len());
            (*info).Anonymous.Flags = FILE_RENAME_FLAG_POSIX_SEMANTICS;
        }
        // SAFETY: the handle is open with `DELETE` access, and the buffer is a `FILE_RENAME_INFO` of the size passed.
        let renamed =
            unsafe { SetFileInformationByHandle(self.held.0.as_raw_handle(), FileRenameInfoEx, info.cast(), size) };
        if renamed != 0 {
            return Ok(());
        }
        let failure = Failure::last();
        if !failure.is_unsupported() {
            return Err(failure);
        }
        // SAFETY: as above; the union's `Flags` are cleared, so its `ReplaceIfExists` is false.
        let renamed = unsafe {
            (*info).Anonymous.Flags = 0;
            SetFileInformationByHandle(self.held.0.as_raw_handle(), FileRenameInfo, info.cast(), size)
        };
        if renamed == 0 {
            return Err(Failure::last());
        }
        Ok(())
    }

    /// [`Hold::delete`] with the digits of the deleting name drawn by `draw`.
    fn delete_with(self, draw: &mut dyn FnMut() -> [u8; DELETING_DRAW_BYTES]) -> std::io::Result<()> {
        self.rename_away_with(draw)?;
        Ok(mark_deleted(&self.held.0, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS)?)
    }
}

/// [`Host::remove_deleting_name`](crate::host::Host::remove_deleting_name): the name is opened once, for `DELETE`
/// (`FILE_FLAG_OPEN_REPARSE_POINT`: a link is removed, not followed), and marked for deletion through that handle as
/// `std`'s `unlink` does for a read-only file (`posix_delete`), with no second look-up of the name that could find
/// another file. A file that is held (`ERROR_SHARING_VIOLATION`) is somebody else's to finish, and so is one whose
/// deletion is pending ([`Failure::is_delete_pending`]: a `.del` is pending from the mark of its delete to the close of
/// its file object, so a sweep can meet it). Any other failure, `NotFound` included, is the system's error as it is: a
/// directory's `ERROR_ACCESS_DENIED` carries another status.
pub(super) fn remove_deleting_name(path: &Path) -> std::io::Result<()> {
    let marked = open(
        path,
        DELETE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
        None,
    )
    .and_then(|file| {
        mark_deleted(
            &file,
            FILE_DISPOSITION_FLAG_POSIX_SEMANTICS | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        )
    });
    match marked {
        Ok(()) => Ok(()),
        Err(failure) if failure.is_sharing_violation() || failure.is_delete_pending() => Ok(()),
        Err(failure) => Err(failure.into()),
    }
}

/// Opens `path` as a hold: share mode 0 refuses every other open of the file, including `DELETE`, for as long as any
/// handle to this open file exists, a duplicate in another process too. `DELETE` access is for [`Hold::delete`]. A link
/// at the name is opened itself, not followed: [`LINK_OPEN`].
fn open_hold(path: &Path, creation: u32) -> Result<File, Failure> {
    open(
        path,
        DELETE | FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        0,
        creation,
        LINK_OPEN,
        None,
    )
}

/// Creates `path`, which must not exist, and holds it. A name that is taken is `AlreadyExists`.
///
/// Nothing that can fail comes after the file exists, so no failure leaves one behind.
pub(super) fn new(path: &Path) -> std::io::Result<WindowsHold> {
    let path = std::path::absolute(path)?;
    let file = open_hold(&path, CREATE_NEW)?;
    Ok(WindowsHold::of(file, path))
}

/// The flags that open the link at a name itself, never what it leads to: a directory link (junction, directory
/// symlink) opens only with `FILE_FLAG_BACKUP_SEMANTICS`, and without it fails with access denied. The handle then may
/// be a directory, so [`refuse_link`] follows every open.
pub(super) const LINK_OPEN: u32 = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;

/// `InvalidInput` "is a link" if `file` is a name-surrogate reparse point (std's `is_symlink`); `IsADirectory` for a
/// directory, which [`LINK_OPEN`] lets open but a lock or hold is not on.
pub(super) fn refuse_link(file: &File, path: &Path) -> std::io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.file_type().is_symlink() {
        return Err(is_a_link(path));
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("{} is a directory", path.display()),
        ));
    }
    Ok(())
}

/// [`Host::open_lock_file`](crate::host::Host::open_lock_file): opened with [`LINK_OPEN`], so the link check on the
/// handle is what refuses a link.
pub(super) fn open_lock_file(path: &Path, create: bool) -> std::io::Result<File> {
    let creation = if create { OPEN_ALWAYS } else { OPEN_EXISTING };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let access = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
    let file = open(path, access, share, creation, LINK_OPEN, None)?;
    refuse_link(&file, path)?;
    Ok(file)
}

/// [`Host::open_held_read`](crate::host::Host::open_held_read): read access and share mode `FILE_SHARE_READ`, so no other
/// open can write the file, delete it or rename it, whichever handle does. A file that someone has open for writing, or
/// refuses readers, is `ERROR_SHARING_VIOLATION`.
pub(super) fn open_held_read(path: &Path) -> std::io::Result<File> {
    open(path, FILE_GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, 0, None).map_err(|failure| {
        if failure.is_sharing_violation() {
            return std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                format!(
                    "another program has it open for writing, or does not let others read it ({})",
                    failure.error
                ),
            );
        }
        failure.into()
    })
}

/// Holds the file at `path` if nobody else does. A link at the name is refused. A file that is held
/// (`ERROR_SHARING_VIOLATION`) is `Busy`: somebody else has it, and it is not absent.
pub(super) fn existing(path: &Path) -> std::io::Result<HoldOutcome> {
    match open_hold(path, OPEN_EXISTING) {
        Ok(file) => {
            refuse_link(&file, path)?;
            Ok(HoldOutcome::Taken(Box::new(WindowsHold::of(
                file,
                std::path::absolute(path)?,
            ))))
        }
        Err(failure) if is_absent(&failure.error) => Ok(HoldOutcome::Absent),
        Err(failure) if failure.is_sharing_violation() => Ok(HoldOutcome::Busy),
        Err(failure) => Err(failure.into()),
    }
}

/// Holds the file at `path` shared, making it if it is missing; `None` while somebody holds it exclusively
/// (`ERROR_SHARING_VIOLATION`).
pub(super) fn shared(path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
    match open_shared(path, OPEN_ALWAYS) {
        Ok(file) => sharing(file, path).map(Some),
        Err(failure) if failure.is_sharing_violation() => Ok(None),
        Err(failure) => Err(failure.into()),
    }
}

/// Holds the file at `path` shared if it is there; `Busy` while somebody holds it exclusively.
pub(super) fn shared_existing(path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
    match open_shared(path, OPEN_EXISTING) {
        Ok(file) => sharing(file, path).map(HoldOutcome::Taken),
        Err(failure) if is_absent(&failure.error) => Ok(HoldOutcome::Absent),
        Err(failure) if failure.is_sharing_violation() => Ok(HoldOutcome::Busy),
        Err(failure) => Err(failure.into()),
    }
}

/// Opens `path` as a shared hold. The share mode lets others only read, so while one lasts nobody deletes the file
/// either: its name keeps leading to the file the holders hold.
fn open_shared(path: &Path, creation: u32) -> Result<File, Failure> {
    open(path, FILE_GENERIC_READ, FILE_SHARE_READ, creation, LINK_OPEN, None)
}

/// The shared hold that `file`, opened at `path` by [`open_shared`], is, unless it is a link.
fn sharing(file: File, path: &Path) -> std::io::Result<Box<dyn HeldFile>> {
    refuse_link(&file, path)?;
    Ok(Box::new(SharingFile(file)))
}

impl HeldFile for SharingFile {
    fn file(&self) -> &File {
        &self.0
    }

    /// Nothing: `share_with` gives the hold once the process exists.
    fn pass_to_spawn(&self, _cmd: &mut cosca::Command, _descriptor: i32) -> std::io::Result<()> {
        Ok(())
    }

    /// Duplicates the file's handle into `process` with access 0 and not inheritable: the hold belongs to the file
    /// object, so the duplicate keeps it, and `process` cannot write or delete the file.
    fn share_with(&self, process: ProcessId) -> std::io::Result<()> {
        // SAFETY: plain `OpenProcess`; no pointers.
        let raw = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, process.pid()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new handle that nothing else owns.
        let target = unsafe { OwnedHandle::from_raw_handle(raw as _) };
        let mut duplicate: HANDLE = std::ptr::null_mut();
        // SAFETY: both processes' handles and the source file handle are open for the call; `duplicate` is a valid
        // place for the new handle's value, which belongs to `target`'s process and is not used here.
        let duplicated = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.0.as_raw_handle() as HANDLE,
                target.as_raw_handle() as HANDLE,
                &mut duplicate,
                0,
                0,
                0,
            )
        };
        if duplicated == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl HeldFile for WindowsHold {
    fn file(&self) -> &File {
        self.held.file()
    }

    fn pass_to_spawn(&self, cmd: &mut cosca::Command, descriptor: i32) -> std::io::Result<()> {
        self.held.pass_to_spawn(cmd, descriptor)
    }

    fn share_with(&self, process: ProcessId) -> std::io::Result<()> {
        self.held.share_with(process)
    }
}

impl Hold for WindowsHold {
    fn id(&self) -> std::io::Result<FileId> {
        file_id::of_handle(&self.held.0)
    }

    /// Renames the file away through the handle, then marks it for deletion; no name is looked up again. The final name
    /// is free at once; the `.del` name goes when the file object closes (POSIX semantics) or the last handle closes.
    fn delete(self: Box<Self>) -> std::io::Result<()> {
        self.delete_with(&mut random::bytes::<DELETING_DRAW_BYTES>)
    }
}

#[cfg(test)]
#[path = "hold_tests.rs"]
mod hold_tests;
