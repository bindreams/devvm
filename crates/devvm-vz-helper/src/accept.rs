//! Accepting connections on a listener whose `accept` may fail for a while, such as when the process is out of
//! descriptors.

use std::io;
use std::time::Duration;

#[cfg(test)]
#[path = "accept_tests.rs"]
mod accept_tests;

/// The pause between two tries of an `accept` that failed. It paces the tries; nothing is inferred from it.
const RETRY_PAUSE: Duration = Duration::from_millis(100);

/// The next connection `accept` gives, tried until it gives one. `listener` names it in the log line of a run of
/// failures.
pub fn next_connection<T>(listener: &str, mut accept: impl FnMut() -> io::Result<T>) -> T {
    let mut failing = false;
    loop {
        match accept() {
            Ok(connection) => return connection,
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
            Err(e) => {
                if !failing {
                    crate::log!("{listener}: accept failed: {e}");
                    failing = true;
                }
                std::thread::sleep(RETRY_PAUSE);
            }
        }
    }
}
