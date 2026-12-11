//! What the tests ask macOS about a process they did not write.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::Mutex;

/// A kqueue armed on one process's exit, which keeps its wait status after the process is gone (a PID alone cannot).
/// XNU reports the status of a process that is not this one's child too.
pub struct Watch {
    queue: OwnedFd,
    /// Kept because `EV_ONESHOT` delivers the exit only once.
    status: Mutex<Option<ExitStatus>>,
}

impl Watch {
    /// Arms the watch on `pid` while it runs. Fails when the process is gone or cannot be watched.
    pub fn new(pid: u32) -> std::io::Result<Option<Watch>> {
        // SAFETY: creates a kqueue, owned below.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let change = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change from a valid `kevent`, no events asked for.
        let armed = unsafe { libc::kevent(queue.as_raw_fd(), &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if armed != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some(Watch {
            queue,
            status: Mutex::new(None),
        }))
    }

    /// Waits for the process to exit and returns how it ended.
    ///
    /// Panics when the queue cannot be read.
    pub fn exit_status(&self) -> ExitStatus {
        let mut status = self.status.lock().unwrap();
        if let Some(status) = *status {
            return status;
        }
        // SAFETY: an all-zero `kevent` is a valid out value.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: room for one event in `event`; no timeout, so the call returns with the event or an error.
            let read = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    &mut event,
                    1,
                    std::ptr::null(),
                )
            };
            if read == 1 {
                break;
            }
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::Interrupted,
                "cannot read the exit of a watched process: {error}"
            );
        }
        debug_assert!(
            event.fflags & libc::NOTE_EXIT != 0,
            "the queue is armed on the exit only"
        );
        // `data` is the wait status, as `waitpid` gives it (`NOTE_EXITSTATUS`).
        let ended = ExitStatus::from_raw(event.data as i32);
        *status = Some(ended);
        ended
    }
}
