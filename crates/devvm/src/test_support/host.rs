//! Hosts for the tests: one whose accelerator always works, and one that has none.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cosca::identity::ProcessId;

use crate::exit::ExitWidth;
use crate::host::{
    self, Accel, ChangeDirModeError, Entry, FileId, HeldFile, Hold, HoldOutcome, Host, MakePrivateError,
    MakePrivateOutcome, ProcessWatch, SystemDirs, Unavailable, names,
};
use crate::{Arch, Result};

/// Reports TCG as the accelerator and delegates everything else to the real host, so the real `detach` is the one the
/// tests exercise.
pub struct TestHost;

impl Host for TestHost {
    fn accelerator(&self, _arch: Arch) -> std::result::Result<Accel, Unavailable> {
        Ok(Accel::Tcg)
    }

    fn guest_reset(&self, arch: Arch) -> std::result::Result<(), Unavailable> {
        host::current().guest_reset(arch)
    }

    fn socket_path_max(&self) -> usize {
        host::current().socket_path_max()
    }

    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        host::current().run_dir_default(var)
    }

    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>> {
        host::current().watch_process(id)
    }

    fn ansi_code_page(&self) -> Option<u32> {
        host::current().ansi_code_page()
    }

    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>> {
        host::current().detach(cmd)
    }

    fn exit_width(&self) -> ExitWidth {
        host::current().exit_width()
    }

    fn quiet(&self, cmd: &mut std::process::Command) {
        host::current().quiet(cmd)
    }

    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String> {
        host::current().env_name_strip_prefix(name, prefix)
    }

    fn system_dirs(&self) -> Option<SystemDirs> {
        host::current().system_dirs()
    }

    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
        host::current().write_private(path, bytes)
    }

    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError> {
        host::current().make_private(path)
    }

    fn unix_mode(&self, metadata: &std::fs::Metadata) -> Option<u32> {
        host::current().unix_mode(metadata)
    }

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File> {
        host::current().create_new_with_mode(path, mode)
    }

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        host::current().create_dir_with_mode(path, mode)
    }

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        host::current().change_dir_mode(path, mode)
    }

    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        host::current().set_mtime(path, seconds)
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        host::current().file_name_problem(name)
    }

    fn cannot_hold_path(&self, rel: &str) -> bool {
        host::current().cannot_hold_path(rel)
    }

    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().replace_file(from, to)
    }

    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().publish_dir(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().sync_dir(dir)
    }

    fn read_link(&self, path: &Path) -> std::io::Result<String> {
        host::current().read_link(path)
    }

    fn symlinks_have_kinds(&self) -> bool {
        host::current().symlinks_have_kinds()
    }

    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
        host::current().make_symlink(target, link, to_dir)
    }

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry> {
        host::current().open_entry(root, rel)
    }

    fn free_space(&self, dir: &Path) -> std::io::Result<u64> {
        host::current().free_space(dir)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().clone_file(from, to)
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        host::current().macos_version()
    }

    fn runs_macos_guests(&self) -> bool {
        host::current().runs_macos_guests()
    }

    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().create_runtime_dir(dir)
    }

    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().accept_runtime_dir(dir)
    }

    fn file_id(&self, path: &Path) -> std::io::Result<FileId> {
        host::current().file_id(path)
    }

    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId> {
        host::current().file_id_of_open(file)
    }

    fn volume_has_posix_unlink_rename(&self, file: &File) -> std::io::Result<bool> {
        host::current().volume_has_posix_unlink_rename(file)
    }

    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>> {
        host::current().hold_new(path)
    }

    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File> {
        host::current().open_lock_file(path, create)
    }

    fn open_held_read(&self, path: &Path) -> std::io::Result<File> {
        host::current().open_held_read(path)
    }

    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf> {
        host::current().final_path_of_open(file, opened_by)
    }

    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome> {
        host::current().hold_existing(path)
    }

    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
        host::current().hold_shared(path)
    }

    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
        host::current().hold_shared_existing(path)
    }

    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()> {
        host::current().remove_deleting_name(path)
    }
}

/// What [`NoAccelHost`] says is missing.
pub const NO_ACCELERATOR: &str = "the test host has no hypervisor";

/// A host without a hypervisor, otherwise like [`TestHost`].
pub struct NoAccelHost;

impl Host for NoAccelHost {
    fn accelerator(&self, _arch: Arch) -> std::result::Result<Accel, Unavailable> {
        Err(Unavailable {
            missing: NO_ACCELERATOR.to_owned(),
        })
    }

    fn guest_reset(&self, arch: Arch) -> std::result::Result<(), Unavailable> {
        TestHost.guest_reset(arch)
    }

    fn socket_path_max(&self) -> usize {
        TestHost.socket_path_max()
    }

    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        TestHost.run_dir_default(var)
    }

    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>> {
        TestHost.watch_process(id)
    }

    fn ansi_code_page(&self) -> Option<u32> {
        TestHost.ansi_code_page()
    }

    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>> {
        TestHost.detach(cmd)
    }

    fn exit_width(&self) -> ExitWidth {
        TestHost.exit_width()
    }

    fn quiet(&self, cmd: &mut std::process::Command) {
        TestHost.quiet(cmd)
    }

    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String> {
        TestHost.env_name_strip_prefix(name, prefix)
    }

    fn system_dirs(&self) -> Option<SystemDirs> {
        TestHost.system_dirs()
    }

    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
        TestHost.write_private(path, bytes)
    }

    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError> {
        TestHost.make_private(path)
    }

    fn unix_mode(&self, metadata: &std::fs::Metadata) -> Option<u32> {
        TestHost.unix_mode(metadata)
    }

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File> {
        TestHost.create_new_with_mode(path, mode)
    }

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        TestHost.create_dir_with_mode(path, mode)
    }

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        TestHost.change_dir_mode(path, mode)
    }

    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        TestHost.set_mtime(path, seconds)
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        TestHost.file_name_problem(name)
    }

    fn cannot_hold_path(&self, rel: &str) -> bool {
        TestHost.cannot_hold_path(rel)
    }

    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        TestHost.replace_file(from, to)
    }

    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        TestHost.publish_dir(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        TestHost.sync_dir(dir)
    }

    fn read_link(&self, path: &Path) -> std::io::Result<String> {
        TestHost.read_link(path)
    }

    fn symlinks_have_kinds(&self) -> bool {
        TestHost.symlinks_have_kinds()
    }

    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
        TestHost.make_symlink(target, link, to_dir)
    }

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry> {
        TestHost.open_entry(root, rel)
    }

    fn free_space(&self, dir: &Path) -> std::io::Result<u64> {
        TestHost.free_space(dir)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        TestHost.clone_file(from, to)
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        TestHost.macos_version()
    }

    fn runs_macos_guests(&self) -> bool {
        TestHost.runs_macos_guests()
    }

    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        TestHost.create_runtime_dir(dir)
    }

    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        TestHost.accept_runtime_dir(dir)
    }

    fn file_id(&self, path: &Path) -> std::io::Result<FileId> {
        TestHost.file_id(path)
    }

    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId> {
        TestHost.file_id_of_open(file)
    }

    fn volume_has_posix_unlink_rename(&self, file: &File) -> std::io::Result<bool> {
        TestHost.volume_has_posix_unlink_rename(file)
    }

    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>> {
        TestHost.hold_new(path)
    }

    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File> {
        TestHost.open_lock_file(path, create)
    }

    fn open_held_read(&self, path: &Path) -> std::io::Result<File> {
        TestHost.open_held_read(path)
    }

    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf> {
        TestHost.final_path_of_open(file, opened_by)
    }

    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome> {
        TestHost.hold_existing(path)
    }

    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
        TestHost.hold_shared(path)
    }

    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
        TestHost.hold_shared_existing(path)
    }

    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()> {
        TestHost.remove_deleting_name(path)
    }
}

/// [`TestHost`] that records the file-permission calls and can be told to fail a private write or to apply a Windows
/// host's file-name rules, so code that goes through [`Host`] can be tested on every OS.
#[derive(Default)]
pub struct RecordingHost {
    windows_names: bool,
    no_symlinks: bool,
    no_posix_unlink: bool,
    /// What `symlinks_have_kinds` answers; the real host's answer when unset.
    link_kinds: Option<bool>,
    /// The `to_dir` of every `make_symlink` call, in call order, failed calls included.
    symlinks_made: Mutex<Vec<bool>>,
    private_writes: Mutex<Vec<PathBuf>>,
    fail_private_write_at: Mutex<Option<usize>>,
    fail_make_private: AtomicBool,
    /// What the next `change_dir_mode` answers.
    change_dir_mode_answer: Mutex<Option<std::result::Result<Option<u32>, ChangeDirModeError>>>,
    /// What the next `create_dir_with_mode` answers.
    create_dir_with_mode_answer: Mutex<Option<std::io::Result<()>>>,
    fail_set_mtime: AtomicBool,
    /// `create_runtime_dir` removes the directory it has just made, as a user or a cleaner may between two calls.
    remove_runtime_dirs: AtomicBool,
    /// Every `file_id` fails: a test that needs the identity of a held file to come from the hold, not from its name.
    fail_file_id: AtomicBool,
    /// Every `final_path_of_open` fails, as on a volume that has no DOS path.
    fail_final_path: AtomicBool,
    /// The paths given to `hold_new`, in call order, failed calls included.
    holds_made: Mutex<Vec<PathBuf>>,
    directory_calls: Mutex<Vec<DirectoryCall>>,
    fail_sync_dir_of: Mutex<Option<PathBuf>>,
    /// What `free_space` answers for a directory; the real host answers for any other.
    free_space: Mutex<HashMap<PathBuf, std::result::Result<u64, String>>>,
    /// The containment `detach` says a VM must have, in place of the real host's answer.
    detach_requires: Option<cosca::Containment>,
    /// The macOS version `macos_version` answers, in place of the real host's.
    macos: Option<(u32, u32)>,
}

/// What [`RecordingHost`] saw done to directories, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectoryCall {
    Sync(PathBuf),
    Publish { from: PathBuf, to: PathBuf },
}

impl RecordingHost {
    pub fn new() -> RecordingHost {
        RecordingHost::default()
    }

    /// A host whose file names follow the rules of Windows (forbidden characters, the length limit), whatever OS the
    /// test runs on.
    pub fn with_windows_names() -> RecordingHost {
        RecordingHost {
            windows_names: true,
            ..RecordingHost::default()
        }
    }

    /// A host that cannot make symlinks, as a Windows host without the privilege: `make_symlink` fails with
    /// `PermissionDenied`.
    pub fn without_symlinks() -> RecordingHost {
        RecordingHost {
            no_symlinks: true,
            ..RecordingHost::default()
        }
    }

    /// A host that says it runs macOS `major.minor`, whatever OS the test runs on.
    pub fn on_macos(major: u32, minor: u32) -> RecordingHost {
        RecordingHost {
            macos: Some((major, minor)),
            ..RecordingHost::default()
        }
    }

    /// A host whose volumes have no POSIX unlink and rename, as a Windows host with the state directory on exFAT.
    pub fn without_posix_unlink() -> RecordingHost {
        RecordingHost {
            no_posix_unlink: true,
            ..RecordingHost::default()
        }
    }

    /// A host that says it makes the two kinds of symlink differently (`kinds`, as Windows does) or not (as Unix does),
    /// whatever OS the test runs on.
    pub fn with_link_kinds(kinds: bool) -> RecordingHost {
        RecordingHost {
            link_kinds: Some(kinds),
            ..RecordingHost::default()
        }
    }

    /// A host whose `detach` detaches as the real one does and then says a VM must be contained by `containment`.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn requiring_containment(containment: cosca::Containment) -> RecordingHost {
        RecordingHost {
            detach_requires: Some(containment),
            ..RecordingHost::default()
        }
    }

    /// The `to_dir` of every `make_symlink` call, in call order. A copy makes a link under a temporary name, so the
    /// order is how a call is told from another.
    pub fn symlinks_made(&self) -> Vec<bool> {
        self.symlinks_made.lock().unwrap().clone()
    }

    /// Makes the `index`-th (from 0) call of `write_private` fail.
    pub fn fail_private_write(&self, index: usize) {
        *self.fail_private_write_at.lock().unwrap() = Some(index);
    }

    /// Makes `sync_dir` fail for `dir`.
    pub fn fail_sync_dir(&self, dir: &Path) {
        *self.fail_sync_dir_of.lock().unwrap() = Some(dir.to_owned());
    }

    /// Makes every `make_private` fail.
    pub fn fail_make_private(&self) {
        self.fail_make_private.store(true, Ordering::SeqCst);
    }

    /// Makes the next `change_dir_mode` answer `answer`, without changing anything.
    pub fn answer_change_dir_mode(&self, answer: std::result::Result<Option<u32>, ChangeDirModeError>) {
        *self.change_dir_mode_answer.lock().unwrap() = Some(answer);
    }

    /// Makes the next `create_dir_with_mode` answer `answer`, without making anything.
    pub fn answer_create_dir_with_mode(&self, answer: std::io::Result<()>) {
        *self.create_dir_with_mode_answer.lock().unwrap() = Some(answer);
    }

    /// Makes every `set_mtime` fail.
    pub fn fail_set_mtime(&self) {
        self.fail_set_mtime.store(true, Ordering::SeqCst);
    }

    /// Makes `create_runtime_dir` remove the directory right after making it.
    pub fn remove_runtime_dirs_after_making_them(&self) {
        self.remove_runtime_dirs.store(true, Ordering::SeqCst);
    }

    /// Makes every `file_id` fail.
    pub fn fail_file_id(&self) {
        self.fail_file_id.store(true, Ordering::SeqCst);
    }

    /// Makes every `final_path_of_open` fail.
    pub fn fail_final_path(&self) {
        self.fail_final_path.store(true, Ordering::SeqCst);
    }

    /// The paths given to `hold_new`, in call order.
    pub fn holds_made(&self) -> Vec<PathBuf> {
        self.holds_made.lock().unwrap().clone()
    }

    /// Makes `free_space` of exactly `dir` answer `answer`: the bytes, or the text of the failure.
    pub fn tell_free_space(&self, dir: &Path, answer: std::result::Result<u64, &str>) {
        self.free_space
            .lock()
            .unwrap()
            .insert(dir.to_owned(), answer.map_err(str::to_owned));
    }

    /// The paths given to `write_private`, in call order, failed calls included.
    pub fn private_writes(&self) -> Vec<PathBuf> {
        self.private_writes.lock().unwrap().clone()
    }

    /// The `sync_dir` and `publish_dir` calls, in call order.
    pub fn directory_calls(&self) -> Vec<DirectoryCall> {
        self.directory_calls.lock().unwrap().clone()
    }
}

impl Host for RecordingHost {
    fn accelerator(&self, arch: Arch) -> std::result::Result<Accel, Unavailable> {
        TestHost.accelerator(arch)
    }

    fn guest_reset(&self, arch: Arch) -> std::result::Result<(), Unavailable> {
        TestHost.guest_reset(arch)
    }

    fn socket_path_max(&self) -> usize {
        TestHost.socket_path_max()
    }

    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        TestHost.run_dir_default(var)
    }

    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>> {
        TestHost.watch_process(id)
    }

    fn ansi_code_page(&self) -> Option<u32> {
        TestHost.ansi_code_page()
    }

    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>> {
        let real = TestHost.detach(cmd)?;
        Ok(self.detach_requires.or(real))
    }

    fn exit_width(&self) -> ExitWidth {
        TestHost.exit_width()
    }

    fn quiet(&self, cmd: &mut std::process::Command) {
        TestHost.quiet(cmd)
    }

    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String> {
        TestHost.env_name_strip_prefix(name, prefix)
    }

    fn system_dirs(&self) -> Option<SystemDirs> {
        TestHost.system_dirs()
    }

    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
        let index = {
            let mut writes = self.private_writes.lock().unwrap();
            writes.push(path.to_owned());
            writes.len() - 1
        };
        if *self.fail_private_write_at.lock().unwrap() == Some(index) {
            return Err(std::io::Error::other("the test made this private write fail"));
        }
        TestHost.write_private(path, bytes)
    }

    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError> {
        if self.fail_make_private.load(Ordering::SeqCst) {
            return Err(MakePrivateError::Change(std::io::Error::other(
                "the test made this make_private fail",
            )));
        }
        TestHost.make_private(path)
    }

    fn unix_mode(&self, metadata: &std::fs::Metadata) -> Option<u32> {
        TestHost.unix_mode(metadata)
    }

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File> {
        TestHost.create_new_with_mode(path, mode)
    }

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        if let Some(answer) = self.create_dir_with_mode_answer.lock().unwrap().take() {
            return answer;
        }
        TestHost.create_dir_with_mode(path, mode)
    }

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        if let Some(answer) = self.change_dir_mode_answer.lock().unwrap().take() {
            return answer;
        }
        TestHost.change_dir_mode(path, mode)
    }

    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        if self.fail_set_mtime.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the test made this set_mtime fail"));
        }
        TestHost.set_mtime(path, seconds)
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        if self.windows_names {
            return names::windows_problem(name);
        }
        TestHost.file_name_problem(name)
    }

    fn cannot_hold_path(&self, rel: &str) -> bool {
        TestHost.cannot_hold_path(rel)
    }

    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        TestHost.replace_file(from, to)
    }

    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.directory_calls.lock().unwrap().push(DirectoryCall::Publish {
            from: from.to_owned(),
            to: to.to_owned(),
        });
        TestHost.publish_dir(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.directory_calls
            .lock()
            .unwrap()
            .push(DirectoryCall::Sync(dir.to_owned()));
        if self.fail_sync_dir_of.lock().unwrap().as_deref() == Some(dir) {
            return Err(std::io::Error::other("the test made this sync_dir fail"));
        }
        TestHost.sync_dir(dir)
    }

    fn read_link(&self, path: &Path) -> std::io::Result<String> {
        TestHost.read_link(path)
    }

    fn symlinks_have_kinds(&self) -> bool {
        self.link_kinds.unwrap_or_else(|| TestHost.symlinks_have_kinds())
    }

    /// Records the call, then fails or makes a real symlink through [`TestHost`]: a test that lets it reach `TestHost`
    /// joins the `symlinks` group.
    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
        self.symlinks_made.lock().unwrap().push(to_dir);
        if self.no_symlinks {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the test host cannot make symlinks",
            ));
        }
        TestHost.make_symlink(target, link, to_dir)
    }

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry> {
        TestHost.open_entry(root, rel)
    }

    fn free_space(&self, dir: &Path) -> std::io::Result<u64> {
        match self.free_space.lock().unwrap().get(dir) {
            Some(Ok(bytes)) => Ok(*bytes),
            Some(Err(why)) => Err(std::io::Error::other(why.clone())),
            None => TestHost.free_space(dir),
        }
    }

    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        TestHost.clone_file(from, to)
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        match self.macos {
            Some(version) => Ok(Some(version)),
            None => TestHost.macos_version(),
        }
    }

    fn runs_macos_guests(&self) -> bool {
        TestHost.runs_macos_guests()
    }

    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        TestHost.create_runtime_dir(dir)?;
        if self.remove_runtime_dirs.load(Ordering::SeqCst) {
            std::fs::remove_dir(dir)?;
        }
        Ok(())
    }

    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        TestHost.accept_runtime_dir(dir)
    }

    fn file_id(&self, path: &Path) -> std::io::Result<FileId> {
        if self.fail_file_id.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the test host looks up no file by name"));
        }
        TestHost.file_id(path)
    }

    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId> {
        TestHost.file_id_of_open(file)
    }

    fn volume_has_posix_unlink_rename(&self, file: &File) -> std::io::Result<bool> {
        if self.no_posix_unlink {
            return Ok(false);
        }
        TestHost.volume_has_posix_unlink_rename(file)
    }

    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>> {
        self.holds_made.lock().unwrap().push(path.to_owned());
        TestHost.hold_new(path)
    }

    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File> {
        TestHost.open_lock_file(path, create)
    }

    fn open_held_read(&self, path: &Path) -> std::io::Result<File> {
        TestHost.open_held_read(path)
    }

    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf> {
        if self.fail_final_path.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the volume has no DOS path"));
        }
        TestHost.final_path_of_open(file, opened_by)
    }

    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome> {
        TestHost.hold_existing(path)
    }

    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
        TestHost.hold_shared(path)
    }

    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
        TestHost.hold_shared_existing(path)
    }

    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()> {
        TestHost.remove_deleting_name(path)
    }
}

/// What [`NoGuestReset`] says is missing.
pub const WINDOWS_11: &str =
    "rebooting a guest needs Windows 11 or later (this host's WinHvPlatform.dll has no WHvResetPartition)";

/// A host like the real one that cannot reset a running guest (Windows 10).
pub struct NoGuestReset;

pub static NO_GUEST_RESET: NoGuestReset = NoGuestReset;

impl Host for NoGuestReset {
    fn accelerator(&self, arch: Arch) -> std::result::Result<Accel, Unavailable> {
        host::current().accelerator(arch)
    }

    fn guest_reset(&self, _arch: Arch) -> std::result::Result<(), Unavailable> {
        Err(Unavailable {
            missing: WINDOWS_11.to_owned(),
        })
    }

    fn socket_path_max(&self) -> usize {
        host::current().socket_path_max()
    }

    fn run_dir_default(&self, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        host::current().run_dir_default(var)
    }

    fn watch_process(&self, id: ProcessId) -> Result<Arc<dyn ProcessWatch>> {
        host::current().watch_process(id)
    }

    fn ansi_code_page(&self) -> Option<u32> {
        host::current().ansi_code_page()
    }

    fn detach(&self, cmd: &mut cosca::Command) -> Result<Option<cosca::Containment>> {
        host::current().detach(cmd)
    }

    fn exit_width(&self) -> crate::exit::ExitWidth {
        host::current().exit_width()
    }

    fn quiet(&self, cmd: &mut std::process::Command) {
        host::current().quiet(cmd)
    }

    fn env_name_strip_prefix(&self, name: &OsStr, prefix: &str) -> Option<String> {
        host::current().env_name_strip_prefix(name, prefix)
    }

    fn system_dirs(&self) -> Option<SystemDirs> {
        host::current().system_dirs()
    }

    fn write_private(&self, path: &Path, bytes: &[u8]) -> std::io::Result<File> {
        host::current().write_private(path, bytes)
    }

    fn make_private(&self, path: &Path) -> std::result::Result<MakePrivateOutcome, MakePrivateError> {
        host::current().make_private(path)
    }

    fn unix_mode(&self, metadata: &std::fs::Metadata) -> Option<u32> {
        host::current().unix_mode(metadata)
    }

    fn create_new_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<File> {
        host::current().create_new_with_mode(path, mode)
    }

    fn create_dir_with_mode(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        host::current().create_dir_with_mode(path, mode)
    }

    fn change_dir_mode(
        &self,
        path: &Path,
        mode: &dyn Fn(u32) -> u32,
    ) -> std::result::Result<Option<u32>, ChangeDirModeError> {
        host::current().change_dir_mode(path, mode)
    }

    fn set_mtime(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        host::current().set_mtime(path, seconds)
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        host::current().file_name_problem(name)
    }

    fn cannot_hold_path(&self, rel: &str) -> bool {
        host::current().cannot_hold_path(rel)
    }

    fn replace_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().replace_file(from, to)
    }

    fn publish_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().publish_dir(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().sync_dir(dir)
    }

    fn read_link(&self, path: &Path) -> std::io::Result<String> {
        host::current().read_link(path)
    }

    fn symlinks_have_kinds(&self) -> bool {
        host::current().symlinks_have_kinds()
    }

    fn make_symlink(&self, target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
        host::current().make_symlink(target, link, to_dir)
    }

    fn open_entry(&self, root: &Path, rel: &str) -> std::io::Result<Entry> {
        host::current().open_entry(root, rel)
    }

    fn free_space(&self, dir: &Path) -> std::io::Result<u64> {
        host::current().free_space(dir)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        host::current().clone_file(from, to)
    }

    fn macos_version(&self) -> std::io::Result<Option<(u32, u32)>> {
        host::current().macos_version()
    }

    fn runs_macos_guests(&self) -> bool {
        host::current().runs_macos_guests()
    }

    fn create_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().create_runtime_dir(dir)
    }

    fn accept_runtime_dir(&self, dir: &Path) -> std::io::Result<()> {
        host::current().accept_runtime_dir(dir)
    }

    fn file_id(&self, path: &Path) -> std::io::Result<FileId> {
        host::current().file_id(path)
    }

    fn file_id_of_open(&self, file: &File) -> std::io::Result<FileId> {
        host::current().file_id_of_open(file)
    }

    fn volume_has_posix_unlink_rename(&self, file: &File) -> std::io::Result<bool> {
        host::current().volume_has_posix_unlink_rename(file)
    }

    fn hold_new(&self, path: &Path) -> std::io::Result<Box<dyn Hold>> {
        host::current().hold_new(path)
    }

    fn open_lock_file(&self, path: &Path, create: bool) -> std::io::Result<File> {
        host::current().open_lock_file(path, create)
    }

    fn open_held_read(&self, path: &Path) -> std::io::Result<File> {
        host::current().open_held_read(path)
    }

    fn final_path_of_open(&self, file: &File, opened_by: &Path) -> std::io::Result<PathBuf> {
        host::current().final_path_of_open(file, opened_by)
    }

    fn hold_existing(&self, path: &Path) -> std::io::Result<HoldOutcome> {
        host::current().hold_existing(path)
    }

    fn hold_shared(&self, path: &Path) -> std::io::Result<Option<Box<dyn HeldFile>>> {
        host::current().hold_shared(path)
    }

    fn hold_shared_existing(&self, path: &Path) -> std::io::Result<HoldOutcome<dyn HeldFile>> {
        host::current().hold_shared_existing(path)
    }

    fn remove_deleting_name(&self, path: &Path) -> std::io::Result<()> {
        host::current().remove_deleting_name(path)
    }
}
