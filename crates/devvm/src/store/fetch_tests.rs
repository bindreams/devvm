use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256 as Sha2, Sha512 as Sha2_512};

use crate::progress::{Event, Level, Outcome, Total};
use crate::store::fetch::{Artifact, ContentRange, Fetcher, PartOpener, PartWriter, Response, Resume, Transport};
use crate::test_support::fixtures::{MemoryProgress, WINDOWS_DEVICE_NAMES, unicode_home};
use crate::{Dirs, ErrorKind, Result, Sha256, Sha512};

const URL: &str = "https://example.test/files/disk.img";
const ETAG: &str = "\"v1\"";

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn sha_of(data: &[u8]) -> Sha256 {
    Sha256::from_bytes(Sha2::digest(data).into())
}

fn artifact(data: &[u8]) -> Artifact {
    Artifact {
        url: URL.to_owned(),
        hash: sha_of(data).into(),
    }
}

fn sha512_artifact(data: &[u8]) -> Artifact {
    Artifact {
        url: URL.to_owned(),
        hash: Sha512::from_bytes(Sha2_512::digest(data).into()).into(),
    }
}

/// A body that yields `data`, then fails with a connection error if `fail` is set.
struct Body {
    data: Cursor<Vec<u8>>,
    fail: bool,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.data.read(buf)? {
            0 if self.fail => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset",
            )),
            n => Ok(n),
        }
    }
}

fn response(status: u16, data: Vec<u8>, length: Option<u64>, fail: bool) -> Response {
    Response {
        status,
        content_range: None,
        content_length: length,
        validator: Some(ETAG.to_owned()),
        warnings: Vec::new(),
        body: Box::new(Body {
            data: Cursor::new(data),
            fail,
        }),
    }
}

/// What a well-behaved server answers: the whole file, or the tail from `resume.from`.
fn serve(data: &[u8], resume: Option<&Resume>) -> Response {
    let total = data.len() as u64;
    match resume {
        None => response(200, data.to_vec(), Some(total), false),
        Some(resume) if resume.from >= total => Response {
            content_range: Some(ContentRange::Unsatisfied { total }),
            ..response(416, Vec::new(), Some(0), false)
        },
        Some(resume) => Response {
            content_range: Some(ContentRange::Range {
                start: resume.from,
                end: total - 1,
                total: Some(total),
            }),
            ..response(
                206,
                data[resume.from as usize..].to_vec(),
                Some(total - resume.from),
                false,
            )
        },
    }
}

type Handler = Box<dyn Fn(usize, Option<&Resume>) -> Result<Response> + Send + Sync>;

/// A transport whose n-th request is answered by `handler(n, resume)`; it records every request.
struct Script {
    handler: Handler,
    requests: Mutex<Vec<Option<Resume>>>,
}

impl Script {
    fn new(handler: impl Fn(usize, Option<&Resume>) -> Result<Response> + Send + Sync + 'static) -> Arc<Script> {
        Arc::new(Script {
            handler: Box::new(handler),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn serving(data: Vec<u8>) -> Arc<Script> {
        Script::new(move |_, resume| Ok(serve(&data, resume)))
    }

    fn requests(&self) -> Vec<Option<Resume>> {
        self.requests.lock().unwrap().clone()
    }
}

impl Transport for Script {
    fn get(&self, _url: &str, resume: Option<Resume>) -> Result<Response> {
        let n = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(resume.clone());
            requests.len() - 1
        };
        (self.handler)(n, resume.as_ref())
    }
}

struct Setup {
    fetcher: Fetcher,
    downloads: PathBuf,
    progress: Arc<MemoryProgress>,
}

fn setup(home: &Path, transport: Arc<Script>) -> Setup {
    let downloads = Dirs::under(home).downloads();
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Fetcher::new(downloads.clone(), transport, progress.clone());
    Setup {
        fetcher,
        downloads,
        progress,
    }
}

/// The task events of two fetches, split before the second download's `Begin`.
fn split_at_second_begin(events: &[Event]) -> (&[Event], &[Event]) {
    let begins: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, Event::Begin { .. }))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(begins.len(), 2, "{events:?}");
    events.split_at(begins[1])
}

fn ends(events: &[Event]) -> Vec<Outcome> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::End { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect()
}

fn advances(events: &[Event]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Advance { position, .. } => Some(*position),
            _ => None,
        })
        .collect()
}

fn listing(dir: &Path) -> Vec<String> {
    crate::store::layers::layers_tests::names(dir)
}

// Happy path ==========================================================================================================

#[skuld::test]
fn fetch_verifies_publishes_and_reuses(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(300_000, 1);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let artifact = artifact(&data);

    let path = setup.fetcher.fetch(&artifact).unwrap();
    assert_eq!(path, setup.fetcher.entry_path(&artifact));
    assert_eq!(path.file_name().unwrap(), "disk.img");
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(
        listing(&setup.downloads),
        vec![artifact.cache_key(), format!("{}.lock", artifact.cache_key())]
    );

    let again = setup.fetcher.fetch(&artifact).unwrap();
    assert_eq!(again, path);
    assert_eq!(transport.requests().len(), 1, "a verified entry needs no request");
}

// Seeding from a local file ===========================================================================================

#[skuld::test]
fn a_local_copy_of_the_artifact_is_published_and_reused_without_a_request(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(300_000, 2);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let artifact = artifact(&data);
    let local = home.join("local.img");
    std::fs::write(&local, &data).unwrap();

    let path = setup.fetcher.seed(&artifact, &local).unwrap();
    assert_eq!(path, setup.fetcher.entry_path(&artifact));
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(std::fs::read(&local).unwrap(), data, "the local file stays");
    assert_eq!(
        listing(&setup.downloads),
        vec![artifact.cache_key(), format!("{}.lock", artifact.cache_key())]
    );

    assert_eq!(setup.fetcher.fetch(&artifact).unwrap(), path);
    assert_eq!(transport.requests().len(), 0);
}

#[skuld::test]
fn a_read_only_local_copy_is_published_as_a_writable_entry(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(300_000, 4);
    let setup = setup(home, Script::serving(data.clone()));
    let artifact = artifact(&data);
    let local = home.join("local.img");
    std::fs::write(&local, &data).unwrap();
    let mut read_only = std::fs::metadata(&local).unwrap().permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(&local, read_only).unwrap();

    let path = setup.fetcher.seed(&artifact, &local).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert!(!std::fs::metadata(&path).unwrap().permissions().readonly());
}

#[skuld::test]
fn a_local_file_that_is_not_the_pinned_artifact_is_a_checksum_error_publishing_nothing(
    #[fixture(unicode_home)] home: &Path,
) {
    let data = bytes(300_000, 3);
    let setup = setup(home, Script::serving(data.clone()));
    let artifact = artifact(&data);
    let local = home.join("local.img");
    std::fs::write(&local, bytes(300_000, 4)).unwrap();

    let error = setup.fetcher.seed(&artifact, &local).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Checksum, "{error}");
    assert!(error.message().contains(&local.display().to_string()), "{error}");
    assert_eq!(
        listing(&setup.downloads),
        vec![format!("{}.lock", artifact.cache_key())]
    );
}

#[skuld::test]
fn seeding_an_artifact_already_published_keeps_it_and_reads_no_local_file(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(300_000, 5);
    let setup = setup(home, Script::serving(data.clone()));
    let artifact = artifact(&data);
    let path = setup.fetcher.fetch(&artifact).unwrap();

    let seeded = setup.fetcher.seed(&artifact, &home.join("not-there.img")).unwrap();

    assert_eq!(seeded, path);
    assert_eq!(std::fs::read(&path).unwrap(), data);
}

#[skuld::test]
fn a_sha512_artifact_is_verified_published_and_reused(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(300_000, 1);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let artifact = sha512_artifact(&data);

    let path = setup.fetcher.fetch(&artifact).unwrap();
    assert_eq!(path, setup.fetcher.entry_path(&artifact));
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(
        listing(&setup.downloads),
        vec![artifact.cache_key(), format!("{}.lock", artifact.cache_key())]
    );
    assert_eq!(path.parent().unwrap(), setup.downloads.join(artifact.cache_key()));

    setup.fetcher.fetch(&artifact).unwrap();
    assert_eq!(transport.requests().len(), 1, "a verified entry needs no request");
}

/// Existing caches are found by these names: a sha256 pin's key is its digest, and a sha512 pin's must not move.
#[skuld::test]
fn cache_keys_are_pinned() {
    let key = |hash: crate::ContentHash| {
        Artifact {
            url: URL.to_owned(),
            hash,
        }
        .cache_key()
    };
    assert_eq!(key(Sha256::from_bytes([0xab; 32]).into()), "ab".repeat(32));
    assert_eq!(
        key(Sha512::from_bytes([0xab; 64]).into()),
        "1e20f81c54c8d41f77fdb0c098cd4b74a26d36827ac16ea94e16fc1a251e66af"
    );
}

#[skuld::test]
fn a_sha512_pin_that_differs_from_a_cached_one_only_in_its_second_half_is_checked_on_its_own(
    #[fixture(unicode_home)] home: &Path,
) {
    let data = bytes(10_000, 1);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let cached = sha512_artifact(&data);
    setup.fetcher.fetch(&cached).unwrap();

    // The same first 64 hex digits and URL, a different second half.
    let mut digest = Sha2_512::digest(&data);
    digest[63] ^= 1;
    let typo = Artifact {
        url: URL.to_owned(),
        hash: Sha512::from_bytes(digest.into()).into(),
    };
    assert_eq!(typo.hash.to_string()[..64], cached.hash.to_string()[..64]);
    assert_ne!(setup.fetcher.entry_path(&typo), setup.fetcher.entry_path(&cached));

    let error = setup.fetcher.fetch(&typo).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert_eq!(transport.requests().len(), 2, "the second pin is downloaded");
    assert!(
        setup.fetcher.entry_path(&cached).is_file(),
        "the first pin's entry stays"
    );
    assert!(!setup.fetcher.entry_path(&typo).exists());
}

#[skuld::test]
fn a_sha512_pin_does_not_share_an_entry_with_the_sha256_pin_its_first_half_equals(
    #[fixture(unicode_home)] home: &Path,
) {
    let data = bytes(10_000, 1);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let cached = artifact(&data);
    setup.fetcher.fetch(&cached).unwrap();

    // A sha512 pin whose first 64 hex digits are the cached sha256 pin.
    let mut digest = Sha2_512::digest(&data);
    digest[..32].copy_from_slice(&Sha2::digest(&data));
    let sha512 = Artifact {
        url: URL.to_owned(),
        hash: Sha512::from_bytes(digest.into()).into(),
    };
    assert_eq!(sha512.hash.to_string()[..64], cached.hash.to_string());
    assert_ne!(setup.fetcher.entry_path(&sha512), setup.fetcher.entry_path(&cached));

    let error = setup.fetcher.fetch(&sha512).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert_eq!(transport.requests().len(), 2, "the sha512 pin is downloaded");
    assert!(
        setup.fetcher.entry_path(&cached).is_file(),
        "the sha256 pin's entry stays"
    );
}

#[skuld::test]
fn a_wrong_sha512_is_a_checksum_error_naming_the_algorithm_and_both_digests(#[fixture(unicode_home)] home: &Path) {
    let served = bytes(10_000, 1);
    let setup = setup(home, Script::serving(served.clone()));
    let wanted = sha512_artifact(&bytes(10_000, 2));

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert!(error.message().contains("sha512"), "{error}");
    assert!(error.message().contains(&wanted.hash.to_string()), "{error}");
    assert!(
        error.message().contains(&sha512_artifact(&served).hash.to_string()),
        "{error}"
    );
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
    assert!(!setup.fetcher.entry_path(&wanted).exists());
}

#[skuld::test]
fn a_sha512_download_resumes_from_its_part_and_verifies_the_whole(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(2_000_000, 6);
    let handler_data = data.clone();
    let transport = Script::new(move |n, resume| match n {
        0 => Ok(response(200, handler_data[..700_000].to_vec(), Some(2_000_000), true)),
        _ => Ok(serve(&handler_data, resume)),
    });
    let setup = setup(home, transport);
    let wanted = sha512_artifact(&data);

    setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(
        std::fs::metadata(setup.fetcher.part_path(&wanted)).unwrap().len(),
        700_000
    );

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
}

#[skuld::test]
fn a_complete_sha512_part_is_verified_and_published(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let setup = setup(home, Script::serving(data.clone()));
    let wanted = sha512_artifact(&data);
    seed_part(&setup, &wanted, &data, data.len(), URL);

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
}

// Failures that end in a deleted partial ==============================================================================

#[skuld::test]
fn wrong_sha256_deletes_the_partial_and_reports_url_expected_and_actual(#[fixture(unicode_home)] home: &Path) {
    let served = bytes(10_000, 1);
    let expected = bytes(10_000, 2);
    let setup = setup(home, Script::serving(served.clone()));
    let wanted = artifact(&expected);

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert!(error.message().contains(URL), "{error}");
    assert!(error.message().contains(&wanted.hash.to_string()), "{error}");
    assert!(error.message().contains(&sha_of(&served).to_string()), "{error}");
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
    assert!(!setup.fetcher.entry_path(&wanted).exists());
}

#[skuld::test]
fn truncated_artifact_is_a_checksum_error_and_leaves_no_entry(#[fixture(unicode_home)] home: &Path) {
    let full = bytes(50_000, 3);
    let short = full[..20_000].to_vec();
    // The server reports a complete, shorter body: the hash is what notices.
    let transport = Script::new(move |_, _| Ok(response(200, short.clone(), Some(20_000), false)));
    let setup = setup(home, transport);
    let wanted = artifact(&full);

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
    assert!(!setup.fetcher.entry_path(&wanted).exists());
}

#[skuld::test]
fn remote_change_between_attempts_is_a_checksum_error_with_no_partial(#[fixture(unicode_home)] home: &Path) {
    let original = bytes(100_000, 4);
    let changed = bytes(100_000, 5);
    let (first, second) = (original.clone(), changed.clone());
    let transport = Script::new(move |n, resume| match n {
        0 => Ok(response(200, first[..40_000].to_vec(), Some(100_000), true)),
        _ => {
            assert!(resume.is_some(), "the second attempt resumes");
            // If-Range failed on the server: a new ETag and the whole new file.
            Ok(Response {
                validator: Some("\"v2\"".into()),
                ..response(200, second.clone(), Some(100_000), false)
            })
        }
    });
    let setup = setup(home, transport.clone());
    let wanted = artifact(&original);

    assert_eq!(setup.fetcher.fetch(&wanted).unwrap_err().kind(), ErrorKind::Download);
    assert_eq!(
        std::fs::metadata(setup.fetcher.part_path(&wanted)).unwrap().len(),
        40_000
    );

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
    assert_eq!(
        transport.requests()[1],
        Some(Resume {
            from: 40_000,
            validator: Some(ETAG.into())
        })
    );
}

#[skuld::test]
fn server_ignoring_if_range_and_sending_206_of_new_content_is_caught_by_the_hash(#[fixture(unicode_home)] home: &Path) {
    let original = bytes(100_000, 4);
    let changed = bytes(100_000, 5);
    let (first, second) = (original.clone(), changed.clone());
    let transport = Script::new(move |n, resume| match n {
        0 => Ok(response(200, first[..40_000].to_vec(), Some(100_000), true)),
        _ => Ok(serve(&second, resume)),
    });
    let setup = setup(home, transport);
    let wanted = artifact(&original);

    assert_eq!(setup.fetcher.fetch(&wanted).unwrap_err().kind(), ErrorKind::Download);
    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Checksum);
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
}

// Interruptions keep the partial ======================================================================================

#[skuld::test]
fn body_cut_off_midway_keeps_the_part_and_the_next_fetch_resumes(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(2_000_000, 6);
    let served = Arc::new(AtomicUsize::new(0));
    let (handler_data, handler_served) = (data.clone(), served.clone());
    let transport = Script::new(move |n, resume| {
        let response = match n {
            0 => response(200, handler_data[..700_000].to_vec(), Some(2_000_000), true),
            _ => serve(&handler_data, resume),
        };
        let counted = match (n, resume) {
            (0, _) => 700_000,
            (_, Some(r)) => handler_data.len() - r.from as usize,
            _ => handler_data.len(),
        };
        handler_served.fetch_add(counted, Ordering::SeqCst);
        Ok(response)
    });
    let setup = setup(home, transport.clone());
    let wanted = artifact(&data);

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Download);
    assert!(
        error.message().contains(URL) && error.message().contains("700000"),
        "{error}"
    );
    assert_eq!(
        std::fs::metadata(setup.fetcher.part_path(&wanted)).unwrap().len(),
        700_000
    );
    assert!(setup.fetcher.sidecar_path(&wanted).is_file());

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
    assert_eq!(
        transport.requests()[1],
        Some(Resume {
            from: 700_000,
            validator: Some(ETAG.into())
        })
    );
    assert_eq!(served.load(Ordering::SeqCst), data.len(), "every byte was served once");
    let events = setup.progress.events();
    let (interrupted, resumed) = split_at_second_begin(&events);
    assert_eq!(
        ends(interrupted),
        [Outcome::Abandoned],
        "the cut-off download's task ends with the error"
    );
    assert_eq!(ends(resumed), [Outcome::Finished]);
    assert_eq!(
        advances(resumed).first(),
        Some(&700_000),
        "a resume starts at what the part holds"
    );
    assert_eq!(advances(resumed).last(), Some(&2_000_000));
    assert!(
        resumed
            .iter()
            .any(|e| matches!(e, Event::Status { text, .. } if text == "resuming at 683.6 KiB")),
        "{resumed:?}"
    );
    let resuming = resumed.iter().position(|e| matches!(e, Event::Status { .. })).unwrap();
    let first_advance = resumed.iter().position(|e| matches!(e, Event::Advance { .. })).unwrap();
    assert!(
        resuming < first_advance,
        "\"resuming\" is said before the first position: {resumed:?}"
    );
    assert!(!setup.fetcher.part_path(&wanted).exists() && !setup.fetcher.sidecar_path(&wanted).exists());
}

#[skuld::test]
fn connection_dropped_mid_body_is_an_interruption_not_a_checksum_error(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(60_000, 7);
    let short = data[..10_000].to_vec();
    // The body ends cleanly but short of the declared length.
    let transport = Script::new(move |_, _| Ok(response(200, short.clone(), Some(60_000), false)));
    let setup = setup(home, transport);
    let wanted = artifact(&data);

    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Download);
    assert!(error.message().contains("10000 of 60000"), "{error}");
    assert_eq!(
        std::fs::metadata(setup.fetcher.part_path(&wanted)).unwrap().len(),
        10_000
    );
}

#[skuld::test]
fn unexpected_http_status_is_a_download_error_naming_url_and_status(#[fixture(unicode_home)] home: &Path) {
    for status in [404u16, 500] {
        let sub = home.join(status.to_string());
        std::fs::create_dir(&sub).unwrap();
        let transport = Script::new(move |_, _| Ok(response(status, Vec::new(), None, false)));
        let setup = setup(&sub, transport);
        let wanted = artifact(b"x");
        let error = setup.fetcher.fetch(&wanted).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Download);
        assert!(
            error.message().contains(URL) && error.message().contains(&status.to_string()),
            "{error}"
        );
        assert!(!setup.fetcher.entry_path(&wanted).exists());
    }
}

#[skuld::test]
fn unexpected_status_on_resume_keeps_the_part(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(100_000, 8);
    let first = data.clone();
    let transport = Script::new(move |n, _| match n {
        0 => Ok(response(200, first[..30_000].to_vec(), Some(100_000), true)),
        _ => Ok(response(503, Vec::new(), None, false)),
    });
    let setup = setup(home, transport);
    let wanted = artifact(&data);
    assert_eq!(setup.fetcher.fetch(&wanted).unwrap_err().kind(), ErrorKind::Download);
    let error = setup.fetcher.fetch(&wanted).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Download);
    assert!(error.message().contains("503"), "{error}");
    assert_eq!(
        std::fs::metadata(setup.fetcher.part_path(&wanted)).unwrap().len(),
        30_000
    );
}

#[skuld::test]
fn a_cached_entry_clears_a_stale_sidecar(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(10_000, 6);
    let wanted = artifact(&data);
    let setup = setup(home, Script::serving(data.clone()));
    setup.fetcher.fetch(&wanted).unwrap();
    // A crash between publishing and deleting the sidecar leaves these behind.
    std::fs::write(setup.fetcher.sidecar_path(&wanted), b"{}").unwrap();
    std::fs::write(setup.fetcher.sidecar_temp_path(&wanted), b"{}").unwrap();
    setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(
        listing(&setup.downloads),
        vec![wanted.cache_key(), format!("{}.lock", wanted.cache_key())]
    );
}

// Resume corner cases =================================================================================================

/// Leaves `have` bytes of `data` as a part from `URL`, as an interrupted run would.
fn seed_part(setup: &Setup, artifact: &Artifact, data: &[u8], have: usize, url: &str) {
    std::fs::create_dir_all(&setup.downloads).unwrap();
    std::fs::write(setup.fetcher.part_path(artifact), &data[..have]).unwrap();
    let json = format!("{{\"url\":\"{url}\",\"validator\":\"{}\"}}", ETAG.replace('"', "\\\""));
    std::fs::write(setup.fetcher.sidecar_path(artifact), json).unwrap();
}

#[skuld::test]
fn complete_part_with_416_is_verified_and_published(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, data.len(), URL);

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
    assert_eq!(
        transport.requests(),
        vec![Some(Resume {
            from: 5_000,
            validator: Some(ETAG.into())
        })]
    );
}

#[skuld::test]
fn a_416_with_a_different_total_restarts(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let handler_data = data.clone();
    let transport = Script::new(move |n, resume| match (n, resume) {
        (0, Some(_)) => Ok(Response {
            content_range: Some(ContentRange::Unsatisfied { total: 4_000 }),
            ..response(416, Vec::new(), Some(0), false)
        }),
        _ => Ok(serve(&handler_data, resume)),
    });
    let setup = setup(home, transport.clone());
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &bytes(5_000, 77), 2_000, URL);

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
    assert_eq!(transport.requests().len(), 2);
    assert_eq!(transport.requests()[1], None, "the restart asks for the whole file");
}

#[skuld::test]
fn content_range_start_mismatch_restarts(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let handler_data = data.clone();
    let transport = Script::new(move |n, resume| match (n, resume) {
        (0, Some(_)) => Ok(Response {
            content_range: Some(ContentRange::Range {
                start: 123,
                end: 4_999,
                total: Some(5_000),
            }),
            ..response(206, handler_data[123..].to_vec(), Some(4_877), false)
        }),
        _ => Ok(serve(&handler_data, resume)),
    });
    let setup = setup(home, transport.clone());
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, URL);

    let path = setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), data);
    assert_eq!(transport.requests()[1], None);
}

#[skuld::test]
fn a_part_from_another_url_is_not_resumed(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let transport = Script::serving(data.clone());
    let setup = setup(home, transport.clone());
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, "https://mirror.test/other");

    setup.fetcher.fetch(&wanted).unwrap();
    assert_eq!(transport.requests(), vec![None]);
}

// A resume that is given up is said so ================================================================================

fn abandonments(setup: &Setup) -> Vec<String> {
    setup
        .progress
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Note { level, text } if text.starts_with("not resuming") => {
                assert_eq!(level, Level::Warn, "{text}");
                Some(text)
            }
            _ => None,
        })
        .collect()
}

#[skuld::test]
fn a_part_without_a_sidecar_is_restarted_and_says_why(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let setup = setup(home, Script::serving(data.clone()));
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, URL);
    std::fs::remove_file(setup.fetcher.sidecar_path(&wanted)).unwrap();

    setup.fetcher.fetch(&wanted).unwrap();
    let [message] = abandonments(&setup).try_into().unwrap();
    assert!(message.contains(URL) && message.contains("no record"), "{message}");
}

#[skuld::test]
fn an_unreadable_sidecar_is_restarted_and_says_why(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let setup = setup(home, Script::serving(data.clone()));
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, URL);
    std::fs::write(setup.fetcher.sidecar_path(&wanted), b"{ torn").unwrap();

    setup.fetcher.fetch(&wanted).unwrap();
    let [message] = abandonments(&setup).try_into().unwrap();
    assert!(
        message.contains("unreadable") && message.contains(".part.json"),
        "{message}"
    );
}

#[skuld::test]
fn a_part_from_another_url_is_restarted_and_says_so(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let setup = setup(home, Script::serving(data.clone()));
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, "https://mirror.test/other");

    setup.fetcher.fetch(&wanted).unwrap();
    let [message] = abandonments(&setup).try_into().unwrap();
    assert!(message.contains("https://mirror.test/other"), "{message}");
}

#[skuld::test]
fn a_server_that_answers_a_resume_with_the_whole_file_is_reported(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let handler_data = data.clone();
    let setup = setup(home, Script::new(move |_, _| Ok(serve(&handler_data, None))));
    let wanted = artifact(&data);
    seed_part(&setup, &wanted, &data, 2_000, URL);

    setup.fetcher.fetch(&wanted).unwrap();
    let [message] = abandonments(&setup).try_into().unwrap();
    assert!(message.contains("whole file") && message.contains("2000"), "{message}");
}

#[skuld::test]
fn a_mismatched_206_or_416_is_reported_when_the_part_is_discarded(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    type Answer = (&'static str, fn(&[u8]) -> Response);
    let answers: Vec<Answer> = vec![
        ("123", |data| Response {
            content_range: Some(ContentRange::Range {
                start: 123,
                end: 4_999,
                total: Some(5_000),
            }),
            ..response(206, data[123..].to_vec(), Some(4_877), false)
        }),
        ("no usable Content-Range", |data| {
            response(206, data[2_000..].to_vec(), Some(3_000), false)
        }),
        ("4000", |_| Response {
            content_range: Some(ContentRange::Unsatisfied { total: 4_000 }),
            ..response(416, Vec::new(), Some(0), false)
        }),
    ];
    for (n, (expected, answer)) in answers.into_iter().enumerate() {
        let sub = home.join(n.to_string());
        std::fs::create_dir(&sub).unwrap();
        let handler_data = data.clone();
        let setup = setup(
            &sub,
            Script::new(move |attempt, resume| match (attempt, resume) {
                (0, Some(_)) => Ok(answer(&handler_data)),
                _ => Ok(serve(&handler_data, resume)),
            }),
        );
        let wanted = artifact(&data);
        seed_part(&setup, &wanted, &data, 2_000, URL);

        setup.fetcher.fetch(&wanted).unwrap();
        let [message] = abandonments(&setup).try_into().unwrap();
        assert!(message.contains(URL) && message.contains(expected), "{message}");
    }
}

#[skuld::test]
fn header_oddities_the_transport_noticed_reach_the_progress_sink(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(5_000, 9);
    let handler_data = data.clone();
    let setup = setup(
        home,
        Script::new(move |_, resume| {
            Ok(Response {
                warnings: vec!["ignoring the malformed Content-Length `lots`".to_owned()],
                ..serve(&handler_data, resume)
            })
        }),
    );
    setup.fetcher.fetch(&artifact(&data)).unwrap();
    assert!(
        setup.progress.events().contains(&Event::Note {
            level: Level::Warn,
            text: format!("{URL}: ignoring the malformed Content-Length `lots`")
        }),
        "{:?}",
        setup.progress.events()
    );
}

// Disk full ===========================================================================================================

/// Writes to the real file until `budget` bytes are written, then fails with `kind`.
struct FullOpener {
    kind: std::io::ErrorKind,
    budget: usize,
}

struct FullWriter {
    file: std::fs::File,
    kind: std::io::ErrorKind,
    left: usize,
}

impl PartWriter for FullWriter {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        if bytes.len() > self.left {
            self.file.write_all(&bytes[..self.left])?;
            self.left = 0;
            return Err(std::io::Error::new(self.kind, "no space left on device"));
        }
        self.left -= bytes.len();
        self.file.write_all(bytes)
    }

    fn sync(&mut self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

impl PartOpener for FullOpener {
    fn open(&self, path: &Path, append: bool) -> std::io::Result<Box<dyn PartWriter>> {
        let mut options = std::fs::OpenOptions::new();
        if append {
            options.append(true).create(true);
        } else {
            options.write(true).create(true).truncate(true);
        }
        Ok(Box::new(FullWriter {
            file: options.open(path)?,
            kind: self.kind,
            left: self.budget,
        }))
    }
}

#[skuld::test]
fn disk_full_is_a_clear_error_and_publishes_nothing(#[fixture(unicode_home)] home: &Path) {
    for kind in [std::io::ErrorKind::StorageFull, std::io::ErrorKind::QuotaExceeded] {
        let sub = home.join(format!("{kind:?}"));
        std::fs::create_dir(&sub).unwrap();
        let data = bytes(500_000, 10);
        let downloads = Dirs::under(&sub).downloads();
        let fetcher = Fetcher::with_part_opener(
            downloads.clone(),
            Script::serving(data.clone()),
            Arc::new(MemoryProgress::default()),
            Arc::new(FullOpener { kind, budget: 200_000 }),
        );
        let wanted = artifact(&data);

        let error = fetcher.fetch(&wanted).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DiskFull, "{kind:?}: {error}");
        let part = fetcher.part_path(&wanted);
        assert!(error.message().contains(&part.display().to_string()), "{error}");
        assert!(error.message().ends_with("run again to resume"), "{error}");
        assert_eq!(
            std::fs::metadata(&part).unwrap().len(),
            200_000,
            "the part is kept for a resume"
        );
        assert!(!fetcher.entry_path(&wanted).exists());
    }
}

// File names ==========================================================================================================

#[skuld::test]
fn hostile_url_segments_stay_inside_the_downloads_dir(#[fixture(unicode_home)] home: &Path) {
    let hundred_dots = format!("{}.", "a".repeat(99));
    let devices = WINDOWS_DEVICE_NAMES.iter().flat_map(|device| {
        [
            format!("https://h/{device}"),
            format!("https://h/{}.img", device.to_ascii_lowercase()),
        ]
    });
    let urls = [
        "https://h/..".to_owned(),
        "https://h/..%2f..%2fx".to_owned(),
        "https://h/con".to_owned(),
        "https://h/CON.txt".to_owned(),
        "https://h/CON.tar.gz".to_owned(),
        "https://h/nul.".to_owned(),
        "https://h/CONIN%24".to_owned(),
        "https://h/CONOUT$".to_owned(),
        "https://h/a.".to_owned(),
        format!("https://h/{hundred_dots}"),
        format!("https://h/{}.", "b".repeat(300)),
        "https://h/x.tar.gz?token=abc#frag".to_owned(),
        "https://h/".to_owned(),
        "https://h".to_owned(),
        "https://h/%00".to_owned(),
        format!("https://h/{}", "c".repeat(300)),
        "https://h/a%5Cb".to_owned(),
        "https://h/a\\b".to_owned(),
        "https://h/%2e%2e".to_owned(),
        "not a url at all".to_owned(),
    ]
    .into_iter()
    .chain(devices);
    let downloads = Dirs::under(home).downloads();
    for url in urls {
        let wanted = Artifact {
            url: url.clone(),
            hash: sha_of(b"x").into(),
        };
        let fetcher = Fetcher::new(
            downloads.clone(),
            Script::serving(Vec::new()),
            Arc::new(MemoryProgress::default()),
        );
        let entry = fetcher.entry_path(&wanted);
        let dir = downloads.join(wanted.cache_key());
        assert_eq!(entry.parent().unwrap(), dir, "{url}");
        let name = entry.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.is_empty() && name.len() <= 100, "{url}: {name}");
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            "{url}: {name}"
        );
        assert!(!name.starts_with('.') && !name.ends_with('.'), "{url}: {name}");
        let stem = name.split('.').next().unwrap().to_ascii_uppercase();
        assert!(!WINDOWS_DEVICE_NAMES.contains(&stem.as_str()), "{url}: {name}");
    }
    let name = |url: &str| {
        let wanted = Artifact {
            url: url.to_owned(),
            hash: sha_of(b"x").into(),
        };
        Fetcher::new(
            downloads.clone(),
            Script::serving(Vec::new()),
            Arc::new(MemoryProgress::default()),
        )
        .entry_path(&wanted)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
    };
    assert_eq!(name("https://h/x.tar.gz?token=abc#frag"), "x.tar.gz");
    assert_eq!(name("https://h/ubuntu%2024.img"), "ubuntu_24.img");
    assert_eq!(name("https://h/CON.tar.gz"), "artifact");
    assert_eq!(name("https://h/disk.img"), "disk.img");
}

// Progress ============================================================================================================

#[skuld::test]
fn a_download_is_a_sized_task_named_for_the_file(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(2_621_440, 11);
    let setup = setup(home, Script::serving(data.clone()));
    setup.fetcher.fetch(&artifact(&data)).unwrap();
    let events = setup.progress.events();
    let Some(Event::Begin { id, label, total, .. }) = events.iter().find(|e| matches!(e, Event::Begin { .. })).cloned()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (label.as_str(), total),
        ("downloading disk.img", Total::Bytes(2_621_440))
    );
    // The first chunk is reported where it lands; after it, each MiB and the end.
    assert_eq!(advances(&events), [65_536, 1_048_576, 2_097_152, 2_621_440]);
    assert_eq!(
        events.last(),
        Some(&Event::End {
            id,
            outcome: Outcome::Finished
        })
    );
    // The URL is for the log, not the screen.
    assert!(
        events.contains(&Event::Note {
            level: Level::Debug,
            text: format!("downloading {URL}")
        }),
        "{events:?}"
    );
}

#[skuld::test]
fn a_failed_download_ends_its_task_abandoned(#[fixture(unicode_home)] home: &Path) {
    let data = bytes(60_000, 7);
    let short = data[..10_000].to_vec();
    let transport = Script::new(move |_, _| Ok(response(200, short.clone(), Some(60_000), false)));
    let setup = setup(home, transport);
    setup.fetcher.fetch(&artifact(&data)).unwrap_err();
    assert_eq!(ends(&setup.progress.events()), [Outcome::Abandoned]);
}

#[skuld::test]
fn fetcher_is_send_and_sync() {
    fn assert_bounds<T: Send + Sync>() {}
    assert_bounds::<Fetcher>();
}

// Restart ordering ====================================================================================================

struct DenyOpener;

impl PartOpener for DenyOpener {
    fn open(&self, _path: &Path, _append: bool) -> std::io::Result<Box<dyn PartWriter>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "part file locked by a scanner",
        ))
    }
}

#[skuld::test]
fn failed_restart_keeps_the_old_validator_with_the_old_part(#[fixture(unicode_home)] home: &Path) {
    let stale = bytes(100_000, 4);
    let good = bytes(100_000, 5);
    let (stale_head, current) = (stale.clone(), good.clone());
    let v2 = "\"v2\"";
    let transport = Script::new(move |n, resume| match n {
        0 => Ok(response(200, stale_head[..40_000].to_vec(), Some(100_000), true)),
        // The resume's If-Range no longer matches, so the server sends the whole new file.
        1 => Ok(Response {
            validator: Some(v2.to_owned()),
            ..response(200, current.clone(), Some(100_000), false)
        }),
        // A server honouring If-Range: a v2 validator continues, anything else gets the whole file.
        _ => match resume.and_then(|resume| resume.validator.as_deref()) {
            Some(validator) if validator == v2 => Ok(Response {
                validator: Some(v2.to_owned()),
                ..serve(&current, resume)
            }),
            _ => Ok(Response {
                validator: Some(v2.to_owned()),
                ..serve(&current, None)
            }),
        },
    });
    let wanted = artifact(&good);
    let downloads = Dirs::under(home).downloads();
    let progress = Arc::new(MemoryProgress::default());

    let first = Fetcher::new(downloads.clone(), transport.clone(), progress.clone());
    assert_eq!(first.fetch(&wanted).unwrap_err().kind(), ErrorKind::Download);
    let denied = Fetcher::with_part_opener(
        downloads.clone(),
        transport.clone(),
        progress.clone(),
        Arc::new(DenyOpener),
    );
    assert_eq!(denied.fetch(&wanted).unwrap_err().kind(), ErrorKind::Io);

    let healthy = Fetcher::new(downloads, transport, progress);
    let entry = healthy
        .fetch(&wanted)
        .unwrap_or_else(|e| panic!("the remote is healthy, yet: {e}"));
    assert_eq!(std::fs::read(entry).unwrap(), good);
}

/// A body whose read fails with an error that has a cause beneath it, as `reqwest`'s does.
struct CausedBody;

/// An error with a name and, optionally, an error beneath it. `http_tests` builds its error chains from it.
#[derive(Debug)]
pub(super) struct Cause(
    pub(super) &'static str,
    pub(super) Option<Box<dyn std::error::Error + Send + Sync>>,
);

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Cause {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.1.as_deref().map(|source| source as _)
    }
}

impl Read for CausedBody {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        let reset = Cause("connection reset by peer", None);
        Err(std::io::Error::other(Cause(
            "error decoding response body",
            Some(Box::new(reset)),
        )))
    }
}

#[skuld::test]
fn a_body_that_fails_says_why_in_the_message(#[fixture(unicode_home)] home: &Path) {
    let transport = Script::new(|_, _| {
        Ok(Response {
            body: Box::new(CausedBody),
            ..response(200, Vec::new(), None, false)
        })
    });
    let setup = setup(home, transport);
    let error = setup.fetcher.fetch(&artifact(b"x")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Download);
    assert!(
        error
            .message()
            .contains("error decoding response body: connection reset by peer"),
        "{error}"
    );
}
