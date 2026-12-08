//! Files the helper makes in a bundle.

use std::io::Write;
use std::path::Path;

#[cfg(unix)]
#[path = "file/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "file/windows.rs"]
mod platform;

#[cfg(test)]
#[path = "file_tests.rs"]
mod file_tests;

/// Writes `bytes` to `path`, which must not exist yet (`AlreadyExists` if it does). The file appears whole or not at
/// all, and durably: it is written to a file of its own beside `path`, moved into place without replacing anything, and
/// the directory is flushed. On failure nothing is left beside `path`, nor at it.
pub fn create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().expect("a file in a bundle has a directory");
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(path).map_err(|failed| failed.error)?;
    platform::sync_dir(dir).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}
