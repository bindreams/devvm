use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::mac::MacAddress;
use crate::relay::{CarryOutcome, EARLY_BOUND, LeaseBaseline, LeaseWatch, Relay, Upward, UpwardState};

/// The failure bound of a read that waits on the OS reporting a change to the lease file.
const NOTIFY_BOUND: Duration = Duration::from_secs(60);

fn guest_mac() -> MacAddress {
    MacAddress::from_str("02:0b:00:ee:07:81").unwrap()
}

/// Seconds since the epoch, the lease file's clock.
fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// A lease for `mac` at `address` that ends `ends_in` seconds from now.
fn lease_at(mac: &str, address: &str, ends_in: i64) -> String {
    format!(
        "{{\n\tname=guest\n\tip_address={address}\n\thw_address=1,{mac}\n\tlease={:#x}\n}}\n",
        now() + ends_in
    )
}

/// A lease for `mac` at loopback, current for an hour.
fn lease(mac: &str) -> String {
    lease_at(mac, "127.0.0.1", 3600)
}

/// Starts a relay of the lease file `file` for the guest's MAC, as the file holds it now.
fn start(file: &Path, guest_port: u16) -> Relay {
    Relay::start(LeaseBaseline::read(file, guest_mac()).unwrap(), guest_port).unwrap()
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
    let relay = start(&leases_file(dir.path()), echo_server());
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();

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
        let relay = start(&file, echo_server());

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
    let relay = start(&leases_file(dir.path()), echo_server());
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();

    let mut client = connect(&relay);
    client.write_all(b"last words").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"last words");
}

/// Consumes `stream`; dropping it sends a reset (linger 0) instead of a FIN.
fn reset(stream: TcpStream) {
    socket2::SockRef::from(&stream)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
}

#[skuld::test]
fn a_connection_is_ended_when_the_guest_resets_it() {
    let guest_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), guest_listener.local_addr().unwrap().port());
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();

    let mut client = connect(&relay);
    reset(guest_listener.accept().unwrap().0);
    assert_ended(&mut client, "its guest reset");
}

#[skuld::test]
fn a_connection_is_ended_for_the_guest_when_the_client_resets_it() {
    let guest_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), guest_listener.local_addr().unwrap().port());
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();

    let mut client = connect(&relay);
    let (mut guest, _) = guest_listener.accept().unwrap();
    guest.set_read_timeout(Some(NOTIFY_BOUND)).unwrap();
    // The client receiving the guest's byte shows the relay has the connection up, so the reset below lands on a relayed connection.
    guest.write_all(b"x").unwrap();
    read_exactly(&mut client, 1);
    client.write_all(b"hello").unwrap();
    assert_eq!(read_exactly(&mut guest, 5), b"hello");
    reset(client);
    let mut rest = Vec::new();
    match guest.read_to_end(&mut rest) {
        Ok(_) => assert!(rest.is_empty(), "{rest:?}"),
        Err(e) => panic!("the relay kept a connection whose client reset it: {e}"),
    }
}

#[skuld::test]
fn a_connection_is_closed_when_the_guest_port_refuses() {
    // Bound and never listening: a connection to it is refused.
    let closed = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    closed.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    let port = closed.local_addr().unwrap().as_socket().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), port);
    std::fs::write(leases_file(dir.path()), lease("2:b:0:ee:7:81")).unwrap();

    let mut client = connect(&relay);
    let mut buffer = [0; 1];
    match client.read(&mut buffer) {
        Ok(0) => {}
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => {}
        other => panic!("the relay kept a connection the guest refused: {other:?}"),
    }
}

/// Reads from `client` once: the relay must have ended the connection, by end of file or a reset.
fn assert_ended(client: &mut TcpStream, why: &str) {
    let mut buffer = [0; 1];
    match client.read(&mut buffer) {
        Ok(0) => {}
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => {}
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            panic!("the relay kept a connection {why} for {NOTIFY_BOUND:?}")
        }
        other => panic!("the relay kept a connection {why}: {other:?}"),
    }
}

#[skuld::test]
fn a_connection_waiting_for_the_lease_ends_when_its_client_hangs_up() {
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), echo_server());

    let mut client = connect(&relay);
    client.write_all(b"early").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    assert_ended(&mut client, "whose client hung up");
}

#[skuld::test]
fn a_connection_that_sends_more_than_the_relay_holds_before_the_lease_is_ended() {
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), echo_server());

    let mut client = connect(&relay);
    client.set_write_timeout(Some(NOTIFY_BOUND)).unwrap();
    // The relay may end the connection while the write is under way.
    let _ = client.write_all(&vec![0; EARLY_BOUND + 1]);
    assert_ended(&mut client, "that sent more than the relay holds");
}

/// Both ends of a loopback connection.
fn connected_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (far, _) = listener.accept().unwrap();
    (near, far)
}

#[skuld::test]
fn a_connection_whose_early_bytes_cannot_reach_the_guest_is_ended() {
    let (mut client, relayed) = connected_pair();
    client.set_read_timeout(Some(NOTIFY_BOUND)).unwrap();
    let (guest, _guest_side) = connected_pair();
    // A socket whose sending side is shut down refuses every write.
    guest.shutdown(Shutdown::Write).unwrap();
    let upward = Upward(Mutex::new(UpwardState::Waiting(b"early".to_vec())));

    assert!(!upward.relay_to(guest, &relayed));
    assert_ended(&mut client, "whose early bytes the guest did not take");
}

/// Reads the client of `relayed` as the relay does while the guest has no lease, until that ends; how it ended, and
/// whether it woke the connection's wait for the lease.
fn carry_before_the_lease(relayed: TcpStream) -> (CarryOutcome, bool) {
    let dir = tempfile::tempdir().unwrap();
    let watch = LeaseWatch::new(LeaseBaseline::read(&leases_file(dir.path()), guest_mac()).unwrap());
    let outcome = Upward::new().carry(relayed, &watch);
    let woken = *watch.wakes.lock().unwrap() > 0;
    (outcome, woken)
}

#[skuld::test]
fn a_client_that_hangs_up_before_the_lease_ends_its_wait_with_nothing_to_report() {
    let (client, relayed) = connected_pair();
    client.shutdown(Shutdown::Write).unwrap();
    let (outcome, woken) = carry_before_the_lease(relayed);
    assert!(matches!(outcome, CarryOutcome::Ended), "{outcome:?}");
    assert!(woken);
}

#[skuld::test]
fn a_client_that_sends_more_than_the_relay_holds_before_the_lease_is_reported_and_ends_its_wait() {
    let (mut client, relayed) = connected_pair();
    // Ends once the relay has closed its side, if the write is still under way then.
    let sender = std::thread::spawn(move || {
        let _ = client.write_all(&vec![0; EARLY_BOUND + 1]);
    });
    let (outcome, woken) = carry_before_the_lease(relayed);
    assert!(matches!(outcome, CarryOutcome::Overflowed), "{outcome:?}");
    assert!(woken);
    sender.join().unwrap();
}

#[skuld::test]
fn a_client_that_resets_before_the_lease_is_reported_and_ends_its_wait() {
    let (client, relayed) = connected_pair();
    // A close with a zero linger time resets the connection.
    socket2::SockRef::from(&client)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(client);
    let (outcome, woken) = carry_before_the_lease(relayed);
    assert!(
        matches!(&outcome, CarryOutcome::Unreadable(e) if e.kind() == ErrorKind::ConnectionReset),
        "{outcome:?}"
    );
    assert!(woken);
}

#[skuld::test]
fn the_relay_listens_on_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let relay = start(&leases_file(dir.path()), 1);
    assert!(relay.address().ip().is_loopback(), "{}", relay.address());
}

/// The guest's previous run left a lease, current and at another address than the guest gets now.
#[skuld::test]
fn a_lease_the_guest_had_before_its_vm_started_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let file = leases_file(dir.path());
    std::fs::write(&file, lease_at("2:b:0:ee:7:81", "192.168.64.9", 3600)).unwrap();
    let watch = LeaseWatch::new(LeaseBaseline::read(&file, guest_mac()).unwrap());
    assert_eq!(watch.current(), Ok(None));

    std::fs::write(&file, lease_at("2:b:0:ee:7:81", "192.168.64.10", 3601)).unwrap();
    assert_eq!(watch.current(), Ok(Some(Ipv4Addr::new(192, 168, 64, 10))));
}

#[skuld::test]
fn an_expired_lease_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let file = leases_file(dir.path());
    let watch = LeaseWatch::new(LeaseBaseline::read(&file, guest_mac()).unwrap());
    std::fs::write(&file, lease_at("2:b:0:ee:7:81", "192.168.64.9", -60)).unwrap();
    assert_eq!(watch.current(), Ok(None));
}
