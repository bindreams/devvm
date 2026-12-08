use crate::connection::Connection;
use crate::protocol::CONNECTION_BOUND;

/// A whole line of `bytes` bytes.
fn line(bytes: usize) -> String {
    let mut line = "x".repeat(bytes - 1);
    line.push('\n');
    line
}

#[skuld::test]
fn a_connection_one_byte_short_of_the_bound_is_read() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 1)));
    assert!(connection.readable());
    assert!(!connection.dropped());
}

#[skuld::test]
fn a_connection_that_holds_the_bound_in_events_is_dropped() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 100)));
    assert!(connection.queue(&line(100)));
    assert!(connection.dropped());
    assert!(!connection.readable());
}

#[skuld::test]
fn an_event_past_the_bound_drops_the_connection() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 100)));
    assert!(connection.queue(&line(101)));
    assert!(connection.dropped());
    assert!(connection.unsent().is_empty());
}

#[skuld::test]
fn a_partial_request_line_counts_against_the_bound() {
    let mut connection = Connection::default();
    connection.received(0, CONNECTION_BOUND - 100);
    assert!(connection.queue(&line(100)));
    assert!(connection.dropped());
}

#[skuld::test]
fn a_partial_request_line_of_the_bound_drops_the_connection() {
    let mut connection = Connection::default();
    connection.received(0, CONNECTION_BOUND);
    assert!(connection.dropped());
}

#[skuld::test]
fn requests_in_flight_hold_reading_back_until_they_are_carried_out() {
    let mut connection = Connection::default();
    connection.received(CONNECTION_BOUND, 0);
    assert!(!connection.readable());
    assert!(!connection.dropped());
    connection.carried_out(CONNECTION_BOUND);
    assert!(connection.readable());
}

#[skuld::test]
fn an_answer_past_the_bound_drops_the_connection_its_request_held() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 100)));
    connection.received(100, 0);
    assert!(!connection.readable());
    assert!(!connection.dropped());
    assert!(connection.queue(&line(10)));
    assert!(connection.dropped());
}

#[skuld::test]
fn written_lines_make_room() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 1)));
    connection.sent(CONNECTION_BOUND / 2);
    assert!(connection.queue(&line(CONNECTION_BOUND / 2)));
    assert!(connection.readable());
    assert!(!connection.dropped());
}

/// Events queued while the serving thread read took the room it had seen.
#[skuld::test]
fn a_read_past_the_room_left_drops_the_connection() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND - 100)));
    connection.received(60, 41);
    assert!(connection.dropped());
}

#[skuld::test]
fn requests_of_a_dropped_connection_are_carried_out_without_it() {
    let mut connection = Connection::default();
    assert!(connection.queue(&line(CONNECTION_BOUND)));
    assert!(connection.dropped());
    connection.received(50, 0);
    connection.carried_out(50);
    assert!(connection.dropped());
    assert_eq!(connection.room(), 0);
}
