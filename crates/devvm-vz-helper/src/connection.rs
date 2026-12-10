//! What the helper holds for the control connection it serves, within [`CONNECTION_BOUND`]. One measure,
//! [`Connection::room`], decides both whether the helper reads from the connection and whether it drops it.

use std::collections::VecDeque;

use crate::protocol::CONNECTION_BOUND;

#[cfg(test)]
#[path = "connection_tests.rs"]
mod connection_tests;

#[derive(Default)]
pub struct Connection {
    /// Whole lines not yet written.
    out: VecDeque<u8>,
    /// The bytes of the requests handed on and not yet carried out.
    in_flight: usize,
    /// The bytes read of a request line not yet ended.
    partial: usize,
    /// The serving thread closes it.
    dropped: bool,
}

impl Connection {
    /// The bytes the helper may still take for the connection; none once it is dropped. The serving thread reads at
    /// most this many.
    pub fn room(&self) -> usize {
        if self.dropped {
            return 0;
        }
        CONNECTION_BOUND - (self.partial + self.in_flight + self.out.len())
    }

    /// Whether the serving thread reads from it.
    pub fn readable(&self) -> bool {
        self.room() > 0
    }

    /// Whether the serving thread closes it.
    pub fn dropped(&self) -> bool {
        self.dropped
    }

    /// Queues `line`, a whole line, or drops the connection if `line` does not fit; whether either happened.
    pub fn queue(&mut self, line: &str) -> bool {
        if self.dropped {
            return false;
        }
        if line.len() > self.room() {
            self.drop_now();
        } else {
            self.out.extend(line.as_bytes());
            self.settle();
        }
        true
    }

    /// The serving thread read `lines` bytes of whole requests, which it hands on, and holds `partial` bytes of the next
    /// line. It read at most the room the connection has.
    pub fn received(&mut self, lines: usize, partial: usize) {
        if self.dropped {
            return;
        }
        debug_assert!(lines + partial <= self.partial + self.room());
        self.in_flight += lines;
        self.partial = partial;
        self.settle();
    }

    /// `bytes` of the requests handed on are carried out.
    pub fn carried_out(&mut self, bytes: usize) {
        if !self.dropped {
            self.in_flight -= bytes;
        }
    }

    /// The lines not yet written, from the first.
    pub fn unsent(&self) -> &[u8] {
        self.out.as_slices().0
    }

    /// The first `n` bytes of [`Connection::unsent`] are written.
    pub fn sent(&mut self, n: usize) {
        self.out.drain(..n);
    }

    /// Whether every line queued is written, or the connection is dropped.
    pub fn flushed(&self) -> bool {
        self.dropped || self.out.is_empty()
    }

    /// Drops a connection that can make no progress: no room, and neither a request in flight nor an event to write,
    /// either of which makes room or drops the connection when its answer does not fit.
    fn settle(&mut self) {
        if !self.readable() && self.in_flight == 0 && self.out.is_empty() {
            self.drop_now();
        }
    }

    fn drop_now(&mut self) {
        self.dropped = true;
        self.out = VecDeque::new();
    }
}
