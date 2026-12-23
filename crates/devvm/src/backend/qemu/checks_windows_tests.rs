use std::path::Path;

use super::checks_tests::an_emulator_that_cannot_be_read_is_available_without_a_hash;
use crate::test_support::file_security::set_protected_dacl;
use crate::test_support::fixtures::unicode_home;

/// An `OWNER RIGHTS` entry of `DELETE` and `SYNCHRONIZE` replaces the owner's implicit rights, so the file cannot be
/// opened to read.
#[skuld::test]
fn an_emulator_that_cannot_be_opened_costs_only_its_hash(#[fixture(unicode_home)] home: &Path) {
    an_emulator_that_cannot_be_read_is_available_without_a_hash(home, |system| {
        set_protected_dacl(system, "D:P(A;;0x110000;;;OW)");
    });
}
