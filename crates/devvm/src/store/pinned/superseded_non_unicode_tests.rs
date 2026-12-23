//! A program whose path is not Unicode. Not on macOS, whose file systems refuse such a name.

use std::path::Path;

use super::superseded_tests::devvm;
use crate::test_support::fixtures::{non_unicode_name, unicode_home};

#[skuld::test]
fn a_program_whose_path_is_not_unicode_keeps_its_build(#[fixture(unicode_home)] home: &Path) {
    let program = devvm(home, non_unicode_name(), "1.0");
    let build = program.run();

    devvm(home, "other", "2.0").run();

    program.assert_whole(&build);
}
