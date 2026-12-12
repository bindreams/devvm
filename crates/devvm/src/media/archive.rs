//! The seed devvm's own boot code reads: a tar archive written straight to a disk, with no file system for the guest to
//! mount.

use std::collections::HashSet;
use std::path::Path;

use tar::{Builder, EntryType, Header};

use super::{SeedFile, refuse_path_names, unusable_name, write_image};
use crate::backend::{Media, MediaFormat, MediaKind};
use crate::host::Host;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "archive_tests.rs"]
pub(crate) mod archive_tests;

/// The name of every seed's first member, which is empty: the guest finds the seed disk by it. Being empty, it puts the
/// next member's header, not file contents, at offset 512, where a guest looks for a GPT header.
pub(crate) const MARKER: &str = "devvm-seed";
/// The image is whole MiB: the size measured to attach under Virtualization.framework.
const IMAGE_UNIT: usize = 1 << 20;
/// The same time on every member, so equal files give equal images.
const MTIME: u64 = 946_684_800;

/// Writes the seed holding `files` to `into` and returns it as a read-only disk.
///
/// The image is a ustar archive: the empty member [`MARKER`], then each file in order as root's file of mode `0600`,
/// padded with zeros to whole MiB. It is a pure function of `files`. Names that the guest could not read back as asked
/// (empty, `.`, `..`, a path, [`MARKER`], a repeated name, more than 100 bytes) are refused with `Internal` before
/// anything is written.
///
/// The image can hold private keys, so `host` writes it as a private file ([`Host::write_private`]). An image left at
/// `into` by an earlier launch is touched only after the new image is built.
pub(crate) fn write_seed_archive(host: &dyn Host, files: &[SeedFile], into: &Path) -> Result<Media> {
    refuse_path_names(files)?;
    let mut seen = HashSet::new();
    for file in files {
        if file.name == MARKER || !seen.insert(file.name.as_str()) {
            return Err(unusable_name(&file.name, "the seed has a member of that name already"));
        }
    }
    let mut builder = Builder::new(Vec::new());
    append(&mut builder, MARKER, &[])?;
    for file in files {
        append(&mut builder, &file.name, &file.bytes)?;
    }
    let mut image = builder.into_inner().map_err(build_failed)?;
    image.resize(image.len().next_multiple_of(IMAGE_UNIT), 0);
    write_image(host, &image, into)?;
    Ok(Media {
        path: into.to_path_buf(),
        kind: MediaKind::Disk,
        boot_index: None,
        readonly: true,
        format: MediaFormat::Raw,
    })
}

fn append(builder: &mut Builder<Vec<u8>>, name: &str, bytes: &[u8]) -> Result<()> {
    let mut header = Header::new_ustar();
    header.set_path(name).map_err(|e| unusable_name(name, &e.to_string()))?;
    header.set_entry_type(EntryType::Regular);
    header.set_size(bytes.len() as u64);
    header.set_mode(0o600);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(MTIME);
    header.set_cksum();
    builder.append(&header, bytes).map_err(build_failed)
}

/// Writing to memory fails only on a bug.
fn build_failed(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Internal, format!("cannot build the seed archive: {error}"))
}
