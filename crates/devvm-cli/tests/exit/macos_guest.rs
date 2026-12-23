//! The exit contract of commands on macOS guests, on a host that runs them.

use super::{UNICODE_DIR, commands_with_no_network, devvm_that_cannot_fetch, one_error_line, temp};

#[skuld::test]
fn up_and_run_of_a_macos_guest_with_no_network_are_refused_before_anything_is_fetched() {
    let dir = temp();
    let home = dir.join(UNICODE_DIR);
    for args in commands_with_no_network("macos-27") {
        let output = devvm_that_cannot_fetch(&home, &home, &args);
        assert_eq!(output.status.code(), Some(125), "{args:?}");
        let line = one_error_line(&output, "not-supported");
        assert!(line.contains("network: none"), "{args:?}: {line}");
    }
}
