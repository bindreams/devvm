use std::io;

use crate::accept::next_connection;

#[skuld::test]
fn accept_is_tried_again_after_any_failure_until_it_gives_a_connection() {
    let mut answers = vec![
        Err(io::Error::from(io::ErrorKind::Interrupted)),
        Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
        Err(io::Error::other("too many open files")),
        Err(io::Error::other("too many open files")),
        Ok(7),
    ]
    .into_iter();
    assert_eq!(
        next_connection("test", || answers
            .next()
            .expect("accept is not tried again after it gave one")),
        7
    );
    assert_eq!(answers.next().map(|answer| answer.ok()), None);
}
