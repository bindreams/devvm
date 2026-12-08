use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use crate::mac::MacAddress;
use crate::relay::Relay;

/// The failure bound of a read that waits on the OS reporting a change to the lease file.
const NOTIFY_BOUND: Duration = Duration::from_secs(60);

fn guest_mac() -> MacAddress {
    MacAddress::from_str("02:0b:00:ee:07:81").unwrap()
}

fn lease(mac: &str) -> String {
    format!("{{\n\tname=guest\n\tip_address=127.0.0.1\n\thw_address=1,{mac}\n\tlease=0x6b13c6ec\n}}\n")
}

/// The guest's SSH port: echoes one connection until its client half-closes, then closes.
fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = stream.try_clone().unwrap();
        std::io::copy(&mut reader, &mut stream).unwrap();
    });
    port
}

fn connect(relay: &Relay) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", relay.port())).unwrap();
    stream.set_read_timeout(Some(NOTIFY_BOUND)).unwrap();
    stream
}

fn read_exactly(stream: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut buffer = vec![0; n];
    stream
        .read_exact(&mut buffer)
        .unwrap_or_else(|e| panic!("no {n} bytes through the relay within {NOTIFY_BOUND:?}: {e}"));
    buffer
}

fn leases_file(dir: &Path) -> PathBuf {
    dir.join("dhcpd_leases")
}

#[skuld::test]
fn a_connection_is_relayed_to_the_address_the_lease_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();
    let relay = Relay::start(&leases_file(dir.path()), guest_mac(), echo_server()).unwrap();

    let mut client = connect(&relay);
    client.write_all(b"SSH-2.0-test\r\n").unwrap();
    assert_eq!(read_exactly(&mut client, 14), b"SSH-2.0-test\r\n");
}

/// The three ways a writer can bring the lease: a file that did not exist, a rewrite in place, a replacing rename.
#[skuld::test]
fn a_connection_made_before_the_lease_is_relayed_once_the_lease_appears() {
    type Writer = fn(&Path, &str);
    let writers: [(&str, Writer, bool); 3] = [
        ("created", |file, text| std::fs::write(file, text).unwrap(), false),
        ("rewritten", |file, text| std::fs::write(file, text).unwrap(), true),
        (
            "renamed over",
            |file, text| {
                let next = file.with_extension("new");
                std::fs::write(&next, text).unwrap();
                std::fs::rename(&next, file).unwrap();
            },
            true,
        ),
    ];
    for (how, write, existed) in writers {
        let dir = tempfile::tempdir().unwrap();
        let file = leases_file(dir.path());
        if existed {
            std::fs::write(&file, lease("56:76:68:14:98:37")).unwrap();
        }
        let relay = Relay::start(&file, guest_mac(), echo_server()).unwrap();

        let mut client = connect(&relay);
        client.write_all(b"early").unwrap();
        write(
            &file,
            &format!("{}{}", lease("56:76:68:14:98:37"), lease("2:b:0:ee:7:81")),
        );
        assert_eq!(read_exactly(&mut client, 5), b"early", "lease file {how}");
    }
}

#[skuld::test]
fn a_half_close_reaches_the_guest_and_the_guest_close_reaches_the_client() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();
    let relay = Relay::start(&leases_file(dir.path()), guest_mac(), echo_server()).unwrap();

    let mut client = connect(&relay);
    client.write_all(b"last words").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"last words");
}

#[skuld::test]
fn a_connection_is_closed_when_the_guest_port_refuses() {
    // Bound and never listening: a connection to it is refused.
    let closed = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    closed.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    let port = closed.local_addr().unwrap().as_socket().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();
    let relay = Relay::start(&leases_file(dir.path()), guest_mac(), port).unwrap();

    let mut client = connect(&relay);
    let mut buffer = [0; 1];
    match client.read(&mut buffer) {
        Ok(0) => {}
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => {}
        other => panic!("the relay kept a connection the guest refused: {other:?}"),
    }
}

#[skuld::test]
fn the_relay_listens_on_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let relay = Relay::start(&leases_file(dir.path()), guest_mac(), 1).unwrap();
    assert!(relay.address().ip().is_loopback(), "{}", relay.address());
}
