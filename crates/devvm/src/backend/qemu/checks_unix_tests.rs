use std::path::Path;

use super::checks_tests::an_emulator_that_cannot_be_read_is_available_without_a_hash;
use crate::test_support::file_mode::set_mode;
use crate::test_support::fixtures::unicode_home;

/// Modes do not bind root, so the test refuses to run as root.
#[skuld::test]
fn an_emulator_without_read_permission_costs_only_its_hash(#[fixture(unicode_home)] home: &Path) {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "file modes do not bind root: run this test as another user"
    );

    an_emulator_that_cannot_be_read_is_available_without_a_hash(home, |system| set_mode(system, 0o000));
}
