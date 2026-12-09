//! Files the helper makes in a bundle.

use std::io::Write;
use std::path::Path;

#[cfg(test)]
#[path = "file_tests.rs"]
mod file_tests;

/// Why [`create_new`] failed.
#[derive(Debug)]
pub enum CreateError {
    /// Nothing this call made is left; a file already at the path is untouched.
    Io(std::io::Error),
    /// The file was in place when making it durable failed, and removing it failed too: it is left at the path.
    Left {
        sync: std::io::Error,
        removal: std::io::Error,
    },
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CreateError::Io(error) => error.fmt(f),
            CreateError::Left { sync, removal } => {
                write!(f, "{sync}; the file is left, as removing it failed: {removal}")
            }
        }
    }
}

impl std::error::Error for CreateError {}

/// Writes `bytes` to `path`, which must not exist yet (`AlreadyExists` if it does). The file appears whole or not at
/// all, and durably: it is written to a file of its own beside `path`, moved into place without replacing anything, and
/// `sync_dir` makes the directory's entries durable. On failure nothing is left beside `path`, nor at it unless the
/// error says so.
pub fn create_new(
    path: &Path,
    bytes: &[u8],
    sync_dir: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), CreateError> {
    let dir = path.parent().expect("a file in a bundle has a directory");
    let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(CreateError::Io)?;
    staged.write_all(bytes).map_err(CreateError::Io)?;
    staged.as_file().sync_all().map_err(CreateError::Io)?;
    staged
        .persist_noclobber(path)
        .map_err(|failed| CreateError::Io(failed.error))?;
    sync_dir(dir).map_err(|sync| match std::fs::remove_file(path) {
        Ok(()) => CreateError::Io(sync),
        Err(removal) => CreateError::Left { sync, removal },
    })
}
