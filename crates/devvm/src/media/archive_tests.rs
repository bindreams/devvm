use std::io::Read;
use std::path::Path;

use super::{MARKER, write_seed_archive};
use crate::ErrorKind;
use crate::backend::{MediaFormat, MediaKind};
use crate::host::symlink_metadata_if_present;
use crate::media::SeedFile;
use crate::test_support::fixtures::unicode_home;
use crate::test_support::host::{RecordingHost, TestHost};

fn file(name: &str, bytes: &[u8]) -> SeedFile {
    SeedFile {
        name: name.to_owned(),
        bytes: bytes.to_vec(),
    }
}

/// Every byte value, so a text-mode or UTF-8 conversion anywhere would show.
fn all_bytes() -> Vec<u8> {
    (0..=255u8).cycle().take(3000).collect()
}

/// Each member of the archive at the start of `image`: its name, mode, owner and contents.
pub(crate) fn members(image: &[u8]) -> Vec<(String, u32, u64, Vec<u8>)> {
    let mut archive = tar::Archive::new(image);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let header = entry.header();
            let name = header.path().unwrap().to_string_lossy().into_owned();
            let (mode, uid) = (header.mode().unwrap(), header.uid().unwrap());
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (name, mode, uid, bytes)
        })
        .collect()
}

/// The guest finds the seed by its empty first member, then reads the files as root.
#[skuld::test]
fn the_image_is_the_marker_then_each_file_as_root_s_private_file(#[fixture(unicode_home)] home: &Path) {
    let image = home.join("seed.img");
    write_seed_archive(
        &TestHost,
        &[
            file("hostname", b"devvm-1\n"),
            file("ssh_host_ed25519_key", &all_bytes()),
        ],
        &image,
    )
    .unwrap();

    assert_eq!(
        members(&std::fs::read(&image).unwrap()),
        [
            (MARKER.to_owned(), 0o600, 0, Vec::new()),
            ("hostname".to_owned(), 0o600, 0, b"devvm-1\n".to_vec()),
            ("ssh_host_ed25519_key".to_owned(), 0o600, 0, all_bytes()),
        ]
    );
}

/// The guest probes the start of every disk for a partition table: an MBR signature at 510, a GPT header at 512.
#[skuld::test]
fn no_file_s_bytes_lie_where_a_partition_table_is_looked_for(#[fixture(unicode_home)] home: &Path) {
    let image = home.join("seed.img");
    let mut gpt = b"EFI PART".to_vec();
    gpt.extend([0x55, 0xAA].repeat(300));
    write_seed_archive(&TestHost, &[file("a", &gpt)], &image).unwrap();

    let bytes = std::fs::read(&image).unwrap();
    assert_eq!(&bytes[..MARKER.len()], MARKER.as_bytes());
    assert_eq!(&bytes[510..512], [0, 0]);
    assert_eq!(&bytes[512..514], b"a\0", "the second member's header is at 512");
}

/// Measured: Virtualization.framework attaches an image of whole MiB, and the guest reads it.
#[skuld::test]
fn the_image_is_whole_mib_and_attached_as_a_read_only_raw_disk(#[fixture(unicode_home)] home: &Path) {
    let image = home.join("seed.img");
    let media = write_seed_archive(&TestHost, &[file("a", &vec![1; 3 << 20])], &image).unwrap();

    assert_eq!(std::fs::metadata(&image).unwrap().len(), 4 << 20);
    assert_eq!(media.path, image);
    assert_eq!(media.kind, MediaKind::Disk);
    assert!(media.readonly);
    assert_eq!(media.format, MediaFormat::Raw);
    assert_eq!(media.boot_index, None);
}

#[skuld::test]
fn a_seed_archive_is_deterministic_for_equal_inputs(#[fixture(unicode_home)] home: &Path) {
    let files = [file("a", &all_bytes()), file("b", b"b\n")];
    let (first, second) = (home.join("one.img"), home.join("two.img"));
    write_seed_archive(&TestHost, &files, &first).unwrap();
    write_seed_archive(&TestHost, &files, &second).unwrap();
    assert_eq!(std::fs::read(&first).unwrap(), std::fs::read(&second).unwrap());
}

/// The image holds a private key.
#[skuld::test]
fn the_seed_archive_is_written_as_a_private_file_replacing_an_earlier_one(#[fixture(unicode_home)] home: &Path) {
    let image = home.join("seed.img");
    std::fs::write(&image, b"left by an earlier launch").unwrap();
    let host = RecordingHost::new();

    write_seed_archive(&host, &[file("a", b"new")], &image).unwrap();

    assert_eq!(host.private_writes(), std::slice::from_ref(&image));
    assert_eq!(members(&std::fs::read(&image).unwrap())[1].3, b"new");
}

#[skuld::test]
fn a_name_of_100_bytes_is_read_back_as_written(#[fixture(unicode_home)] home: &Path) {
    let image = home.join("seed.img");
    let name = format!("{}{}", "é".repeat(49), "nn");
    assert_eq!(name.len(), 100);

    write_seed_archive(&TestHost, &[file(&name, b"x")], &image).unwrap();

    assert_eq!(members(&std::fs::read(&image).unwrap())[1].0, name);
}

#[skuld::test]
fn names_a_guest_could_not_read_back_as_asked_are_refused_before_anything_is_written(
    #[fixture(unicode_home)] home: &Path,
) {
    let image = home.join("seed.img");
    let host = RecordingHost::new();
    let long = "n".repeat(101);
    // 102 bytes in 51 characters.
    let long_in_bytes = "é".repeat(51);
    let cases: [&[&str]; 8] = [
        &[""],
        &["."],
        &[".."],
        &["a/b"],
        &[MARKER],
        &["a", "a"],
        &[&long],
        &[&long_in_bytes],
    ];
    for names in cases {
        let files: Vec<SeedFile> = names.iter().map(|name| file(name, b"x")).collect();
        let error = write_seed_archive(&host, &files, &image).expect_err(&format!("{names:?}"));
        assert_eq!(error.kind(), ErrorKind::Internal, "{names:?}: {error}");
    }
    assert!(host.private_writes().is_empty());
    assert!(matches!(symlink_metadata_if_present(&image), Ok(None)));
}
