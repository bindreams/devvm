//! Files the helper makes in a bundle.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use tempfile::TempPath;

#[cfg(test)]
#[path = "file_tests.rs"]
mod file_tests;

/// Why [`create_new`] failed.
#[derive(Debug)]
pub enum CreateError {
    /// Nothing this call made is left; a file already at the path is untouched.
    Io(std::io::Error),
    /// Writing the file beside the path, or moving it into place, failed, and removing it failed too: it is left at
    /// `staged`.
    Staged {
        error: std::io::Error,
        staged: PathBuf,
        removal: std::io::Error,
    },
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
            CreateError::Staged { error, staged, removal } => write!(
                f,
                "{error}; {} is left, as removing it failed: {removal}",
                staged.display()
            ),
            CreateError::Left { sync, removal } => {
                write!(f, "{sync}; the file is left, as removing it failed: {removal}")
            }
        }
    }
}

impl std::error::Error for CreateError {}

/// Writes `bytes` to `path`, which must not exist yet (`AlreadyExists` if it does). The file appears whole or not at
/// all, and durably: it is written to a file of its own beside `path`, which `sync_file` makes durable, moved into place
/// without replacing anything, and `sync_dir` makes the directory's entries durable. On failure nothing is left beside
/// `path` or at it unless the error says so.
pub fn create_new(
    path: &Path,
    bytes: &[u8],
    sync_file: impl FnOnce(&File) -> std::io::Result<()>,
    sync_dir: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), CreateError> {
    let dir = path.parent().expect("a file in a bundle has a directory");
    let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(CreateError::Io)?;
    if let Err(error) = staged.write_all(bytes).and_then(|()| sync_file(staged.as_file())) {
        return Err(discard(staged.into_temp_path(), error));
    }
    staged
        .persist_noclobber(path)
        .map_err(|failed| discard(failed.file.into_temp_path(), failed.error))?;
    sync_dir(dir).map_err(|sync| match remove(path) {
        Ok(()) => CreateError::Io(sync),
        Err(removal) => CreateError::Left { sync, removal },
    })
}

/// Removes the staged file after `error`: the error, saying whether the file is left.
fn discard(mut staged: TempPath, error: std::io::Error) -> CreateError {
    // `TempPath`'s drop ignores a failed removal.
    staged.disable_cleanup(true);
    match remove(&staged) {
        Ok(()) => CreateError::Io(error),
        Err(removal) => CreateError::Staged {
            error,
            staged: staged.to_path_buf(),
            removal,
        },
    }
}

/// Removes the file at `path`; one already gone counts as removed.
fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}
