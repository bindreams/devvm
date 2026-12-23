//! Following a guest's serial log while the guest writes it.

use std::path::{Path, PathBuf};

use crate::host::{is_absent, read_from};

#[cfg(test)]
#[path = "serial_log_tests.rs"]
pub(crate) mod serial_log_tests;

/// The characters that end a line of the serial log.
pub(crate) const LINE_ENDS: [char; 2] = ['\n', '\r'];

/// Reads a serial log as it grows: each call reads only the bytes past the ones it has, and a line the guest is still
/// writing is kept in memory until its line end comes.
#[derive(Debug)]
pub(crate) struct LogFollower {
    path: PathBuf,
    /// How many bytes of the file are taken in, the unfinished last line included.
    read: u64,
    /// The bytes after the last line end seen.
    unfinished: Vec<u8>,
}

impl LogFollower {
    /// Follows the log at `path` from its byte `from` on.
    pub(crate) fn new(path: &Path, from: u64) -> LogFollower {
        LogFollower {
            path: path.to_owned(),
            read: from,
            unfinished: Vec::new(),
        }
    }

    /// Takes in what was written since the last call and returns the lines that are finished now, with their line
    /// ends. A log that is not there yet is empty. After an error the next call reads the same bytes again.
    pub(crate) fn finished_lines(&mut self) -> std::io::Result<Vec<u8>> {
        let new = match read_from(&self.path, self.read) {
            Err(e) if is_absent(&e) => Vec::new(),
            other => other?,
        };
        self.read += new.len() as u64;
        // `unfinished` holds no line end, so the last one is in the new bytes if it is anywhere.
        let before = self.unfinished.len();
        self.unfinished.extend_from_slice(&new);
        let used = new
            .iter()
            .rposition(|byte| LINE_ENDS.contains(&char::from(*byte)))
            .map_or(0, |end| before + end + 1);
        Ok(self.unfinished.drain(..used).collect())
    }

    /// The line the guest was still writing at the last call.
    pub(crate) fn unfinished(&self) -> &[u8] {
        &self.unfinished
    }

    /// [`LogFollower::unfinished`], taken out: for a log nobody writes any more.
    pub(crate) fn take_unfinished(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.unfinished)
    }
}
