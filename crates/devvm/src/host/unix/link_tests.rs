//! The link against a peer end held by the test: no process, so its deadline is all there is to end a wait.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use crate::backend::qemu::uds::{UnixListener, UnixStream};
use crate::test_support::manual_exit::ManualExit;
use crate::test_support::qemu::Sock;

/// A connection: the end the link wraps, and the peer's end.
fn pair() -> (Sock, UnixStream, UnixStream) {
    let sock = Sock::new();
    let listener = UnixListener::bind(sock.endpoint.path()).unwrap();
    let client = UnixStream::connect(sock.endpoint.path()).unwrap();
    let (peer, _) = listener.accept().unwrap();
    (sock, client, peer)
}

#[skuld::test]
fn a_read_with_nothing_to_read_times_out_at_its_deadline_and_reads_on_without_one() {
    let exit = ManualExit::new();
    let (_sock, client, mut peer) = pair();
    let mut link = exit.watch().link(client).unwrap();
    let mut buffer = [0u8; 8];

    link.set_deadline(Some(Instant::now()));
    assert_eq!(link.read(&mut buffer).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    link.set_deadline(Some(Instant::now() + Duration::from_millis(50)));
    assert_eq!(link.read(&mut buffer).unwrap_err().kind(), std::io::ErrorKind::TimedOut);

    link.set_deadline(None);
    peer.write_all(b"late").unwrap();
    assert_eq!(link.read(&mut buffer).unwrap(), 4);
    assert_eq!(&buffer[..4], b"late");
}

#[skuld::test]
fn a_read_after_its_deadline_returns_what_has_arrived() {
    let exit = ManualExit::new();
    let (_sock, client, mut peer) = pair();
    let mut link = exit.watch().link(client).unwrap();
    peer.write_all(b"there").unwrap();
    let mut buffer = [0u8; 8];

    // One byte read without a deadline: the rest is in the socket too.
    assert_eq!(link.read(&mut buffer[..1]).unwrap(), 1);
    link.set_deadline(Some(Instant::now()));

    assert_eq!(link.read(&mut buffer).unwrap(), 4);
}

#[skuld::test]
fn a_write_the_peer_does_not_take_times_out_at_its_deadline() {
    let exit = ManualExit::new();
    let (_sock, client, _peer) = pair();
    let mut link = exit.watch().link(client).unwrap();
    link.set_deadline(Some(Instant::now()));

    let chunk = [b'x'; 64 * 1024];
    let error = loop {
        if let Err(error) = link.write_all(&chunk) {
            break error;
        }
    };

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
}

#[skuld::test]
fn a_read_of_a_closed_connection_is_its_end_with_a_deadline_and_without() {
    for deadline in [None, Some(Instant::now())] {
        let exit = ManualExit::new();
        let (_sock, client, peer) = pair();
        let mut link = exit.watch().link(client).unwrap();
        link.set_deadline(deadline);
        drop(peer);

        assert_eq!(link.read(&mut [0u8; 8]).unwrap(), 0, "{deadline:?}");
    }
}
