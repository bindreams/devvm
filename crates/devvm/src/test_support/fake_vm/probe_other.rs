//! What the fake VM reports about itself off Windows: it has no job and no console.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub fn kill_on_close() -> &'static str {
    "n/a"
}

pub fn console_processes() -> String {
    "n/a".to_owned()
}

pub fn console_window() -> &'static str {
    "n/a"
}

/// Holds an inheritable pipe's write end while `spawn` runs, then closes it and reports the read end: `broken` when
/// nothing else holds the write end, `open` when something does, as a process that inherited it would. `spawn`'s
/// result lives until the report, so a process it started is still there and the answer cannot change.
pub fn pipe_after<T>(spawn: impl FnOnce() -> T) -> &'static str {
    let mut ends = [0; 2];
    // SAFETY: `ends` has room for both descriptors. `pipe`, unlike std's pipes, leaves them inheritable.
    let created = unsafe { libc::pipe(ends.as_mut_ptr()) };
    assert_eq!(created, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `pipe` returned both descriptors, and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    let spawned = spawn();
    drop(write);
    // SAFETY: plain `fcntl` on an open descriptor.
    let nonblocking = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    assert_ne!(nonblocking, -1, "{}", std::io::Error::last_os_error());
    let mut byte = [0u8; 1];
    // SAFETY: `byte` has room for the one byte asked for.
    let got = unsafe { libc::read(read.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
    let error = std::io::Error::last_os_error();
    drop(spawned);
    match got {
        // End of file: no writer is left.
        0 => "broken",
        -1 if error.kind() == std::io::ErrorKind::WouldBlock => "open",
        other => panic!("reading the pipe gave {other}: {error}"),
    }
}
