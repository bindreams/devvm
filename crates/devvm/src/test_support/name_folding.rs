//! Names a directory takes for one, measured.

use std::path::Path;

/// Whether the file system of the directory `dir` takes `a` and `b` for one name: a file made by `a` is found by `b`.
pub fn measured_one_name(dir: &Path, a: &str, b: &str) -> bool {
    let made = dir.join(a);
    std::fs::write(&made, b"").unwrap();
    let found = dir.join(b).try_exists().unwrap();
    std::fs::remove_file(made).unwrap();
    found
}
