//! A connection whose reads and writes can be given a deadline.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use crate::backend::qemu::uds::UnixStream;
use crate::host::Link;

#[cfg(test)]
#[path = "link_tests.rs"]
mod link_tests;

/// `poll` takes its timeout as a C `int` of milliseconds on some systems. A longer wait is several of these.
const LONGEST_POLL: Duration = Duration::from_secs(24 * 60 * 60);

/// The stream is non-blocking and every wait is a `poll`, so a wait can end at the deadline. (A socket timeout
/// cannot be set on macOS once the peer has closed.)
pub(crate) struct PollLink {
    stream: UnixStream,
    deadline: Option<Instant>,
}

impl PollLink {
    pub(crate) fn new(stream: UnixStream) -> std::io::Result<PollLink> {
        stream.set_nonblocking(true)?;
        Ok(PollLink { stream, deadline: None })
    }

    /// Returns when the stream may be ready for `events`: the caller tries again. `TimedOut` once the deadline has
    /// passed.
    fn wait(&self, events: PollFlags) -> std::io::Result<()> {
        let timeout = match self.deadline {
            None => None,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                Some(Timespec::try_from(left.min(LONGEST_POLL)).expect("a day fits"))
            }
        };
        match poll(&mut [PollFd::new(&self.stream, events)], timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

impl Link for PollLink {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
}

impl Read for PollLink {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.stream.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.wait(PollFlags::IN)?,
                other => return other,
            }
        }
    }
}

impl Write for PollLink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.stream.write(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.wait(PollFlags::OUT)?,
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}
