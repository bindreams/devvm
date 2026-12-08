//! Names a directory takes for one: the foldings tests state, and the one a directory has, measured.

use std::path::Path;

use crate::host::names::NameFolding;

impl NameFolding {
    /// Tells apart every two names that are not the same bytes: ext4, as Linux formats it.
    pub(crate) const NONE: NameFolding = NameFolding {
        case: false,
        normalization: false,
    };

    /// Ignores case alone: NTFS, as Windows formats it.
    pub(crate) const CASE: NameFolding = NameFolding {
        case: true,
        normalization: false,
    };

    /// Ignores Unicode normalization alone: case-sensitive APFS.
    pub(crate) const NORMALIZATION: NameFolding = NameFolding {
        case: false,
        normalization: true,
    };
}

/// What the file system of the directory `dir` does with names: whether it finds a file by its other case, and by its
/// decomposed name.
pub fn measured_folding(dir: &Path) -> NameFolding {
    let finds = |made: &str, asked: &str| {
        let made = dir.join(made);
        std::fs::write(&made, b"").unwrap();
        let found = dir.join(asked).exists();
        std::fs::remove_file(made).unwrap();
        found
    };
    NameFolding {
        case: finds("x", "X"),
        normalization: finds("caf\u{e9}", "cafe\u{301}"),
    }
}
