use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256 as Sha2};
use zip::System;
use zip::write::SimpleFileOptions;

use super::{
    Download, LazyInstall, ManifestEntry, QemuInstall, Source, Verify, client_at, configured, manifest_entry,
    require_macos, run_version,
};
use crate::backend::qemu::args::ArchFiles;
use crate::config::{Config, ConfigFile};
use crate::host::{self, SystemDirs};
use crate::progress::{Event, Outcome as TaskOutcome};
use crate::store::fetch::{Fetcher, Response, Resume, Transport};
use crate::store::pinned::manifest_table;
use crate::test_groups::{Group, symlinks};
use crate::test_support::fixtures::{MemoryProgress, UNICODE_DIR, unicode_home};
use crate::test_support::host::RecordingHost;
use crate::test_support::qemu::write_config;
use crate::test_support::symlink::symlink;
use crate::{Arch, Dirs, Error, ErrorKind, Result, Sha256};

const VERSION: &str = "11.1.2";
const URL: &str = "https://example.test/qemu.zip";

/// Libraries as the builds hold them: beside the tools on Windows, in `lib` on macOS.
const LIBRARIES: [&str; 2] = ["bin/libglib-2.0-0.dll", "lib/libglib-2.0.0.dylib"];

/// The ROMs of every device that devvm knows: no guest has an `e1000`, and only a Windows guest has a `VGA`.
const ROMS: [&str; 3] = ["efi-virtio.rom", "efi-e1000.rom", "vgabios-stdvga.bin"];

/// The files of a sidecar zip that devvm looks for, with a marker as content.
fn files() -> Vec<(String, Vec<u8>)> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let mut files: Vec<(String, Vec<u8>)> = ["qemu-img", "qemu-system-x86_64", "qemu-system-aarch64"]
        .iter()
        .map(|name| (format!("bin/{name}{suffix}"), b"tool".to_vec()))
        .collect();
    files.extend(
        [
            "edk2-x86_64-code.fd",
            "edk2-aarch64-code.fd",
            "edk2-i386-vars.fd",
            "edk2-arm-vars.fd",
        ]
        .iter()
        .chain(&ROMS)
        .map(|name| (format!("share/{name}"), b"firmware".to_vec())),
    );
    files.extend(LIBRARIES.map(|name| (name.to_owned(), b"library".to_vec())));
    files
}

pub(crate) fn zip_of(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    zip_with(files, |_| SimpleFileOptions::default())
}

/// A zip of `files`, each entry written with the options `options` gives for its name.
pub(crate) fn zip_with(files: &[(String, Vec<u8>)], options: impl Fn(&str) -> SimpleFileOptions) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in files {
        writer.start_file(name.as_str(), options(name)).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

pub(crate) fn sha_of(data: &[u8]) -> Sha256 {
    Sha256::from_bytes(Sha2::digest(data).into())
}

/// Serves `data` for every URL and counts the requests.
pub(crate) struct Counting {
    data: Vec<u8>,
    gets: AtomicUsize,
}

impl Counting {
    pub(crate) fn serving(data: Vec<u8>) -> Arc<Counting> {
        Arc::new(Counting {
            data,
            gets: AtomicUsize::new(0),
        })
    }

    pub(crate) fn gets(&self) -> usize {
        self.gets.load(Ordering::SeqCst)
    }
}

impl Transport for Counting {
    fn get(&self, _url: &str, _resume: Option<Resume>) -> Result<Response> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(Response {
            status: 200,
            content_range: None,
            content_length: Some(self.data.len() as u64),
            validator: None,
            warnings: Vec::new(),
            body: Box::new(Cursor::new(self.data.clone())),
        })
    }
}

/// The version check the production source runs as a process, answered from a table: every tool prints the pinned
/// version, and the tools it was asked about are recorded.
fn verified(asked: &Arc<Mutex<Vec<PathBuf>>>) -> Verify {
    let asked = asked.clone();
    Arc::new(move |install: &QemuInstall, name: &str| {
        asked.lock().unwrap().push(install.tool(name));
        Ok(format!("QEMU emulator version {VERSION}"))
    })
}

fn prints(version: &'static str) -> Verify {
    Arc::new(move |_, _| Ok(format!("QEMU emulator version {version}")))
}

/// How a source downloads `entry`, for this test executable.
fn pinning(entry: Result<ManifestEntry>, verify: Verify) -> Download {
    Download {
        entry,
        verify,
        client: Ok(std::env::current_exe().unwrap()),
    }
}

/// A QEMU cache from which one program resolves builds in turn, each of its own version.
pub(crate) struct Cached {
    dirs: Dirs,
}

impl Cached {
    pub(crate) fn new(home: &Path) -> Cached {
        Cached {
            dirs: Dirs::under(home),
        }
    }

    /// The build of QEMU `version`, resolved as a devvm that pins it resolves it.
    pub(crate) fn resolve(&self, version: &'static str) -> QemuInstall {
        let mut files = files();
        files.push(("version".to_owned(), version.as_bytes().to_vec()));
        let zip = zip_of(&files);
        let progress = Arc::new(MemoryProgress::default());
        let fetcher = Fetcher::new(self.dirs.downloads(), Counting::serving(zip.clone()), progress.clone());
        let entry = ManifestEntry {
            qemu_version: version.to_owned(),
            url: URL.to_owned(),
            sha256: sha_of(&zip),
            min_macos: None,
        };
        Source::new(
            host::current(),
            self.dirs.clone(),
            Arc::new(ConfigFile::new(&self.dirs)),
            Arc::new(fetcher),
            progress,
            pinning(Ok(entry), prints(version)),
        )
        .resolve()
        .unwrap()
    }
}

struct World {
    dirs: Dirs,
    transport: Arc<Counting>,
    asked: Arc<Mutex<Vec<PathBuf>>>,
    progress: Arc<MemoryProgress>,
    fetcher: Arc<Fetcher>,
    entry: ManifestEntry,
    source: Source,
}

fn world(home: &Path, zip: Vec<u8>) -> World {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let verify = verified(&asked);
    world_with(home, zip.clone(), sha_of(&zip), asked, verify)
}

/// A world whose server sends `served` while the manifest pins `pinned`.
fn world_with(home: &Path, served: Vec<u8>, pinned: Sha256, asked: Arc<Mutex<Vec<PathBuf>>>, verify: Verify) -> World {
    let dirs = Dirs::under(home);
    let transport = Counting::serving(served);
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), progress.clone()));
    let entry = ManifestEntry {
        qemu_version: VERSION.to_owned(),
        url: URL.to_owned(),
        sha256: pinned,
        min_macos: None,
    };
    let source = Source::new(
        host::current(),
        dirs.clone(),
        Arc::new(ConfigFile::new(&dirs)),
        fetcher.clone(),
        progress.clone(),
        pinning(Ok(entry.clone()), verify),
    );
    World {
        dirs,
        transport,
        asked,
        progress,
        fetcher,
        entry,
        source,
    }
}

impl World {
    /// A new source over the same cache, transport and manifest entry.
    fn source_with(&self, config: Config, verify: Verify) -> Source {
        write_config(&self.dirs, &config);
        Source::new(
            host::current(),
            self.dirs.clone(),
            Arc::new(ConfigFile::new(&self.dirs)),
            self.fetcher.clone(),
            self.progress.clone(),
            pinning(Ok(self.entry.clone()), verify),
        )
    }

    fn source_configured(&self, qemu_path: PathBuf) -> Source {
        self.source_with(
            Config {
                qemu_path: Some(qemu_path),
                ..Config::default()
            },
            verified(&self.asked),
        )
    }

    fn lazy(&self, verify: Verify) -> LazyInstall {
        LazyInstall::from_source(self.source_with(Config::default(), verify))
    }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(read) => read
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// What is published under the QEMU cache: everything that is not an extraction directory or a lock.
fn visible(dir: &Path) -> Vec<String> {
    entries(dir)
        .into_iter()
        .filter(|name| !name.starts_with('.') && !name.ends_with(".lock"))
        .collect()
}

#[skuld::test]
fn manifest_has_the_windows_entry_and_rejects_an_unknown_triple() {
    let entry = manifest_entry("x86_64-pc-windows-msvc").unwrap();
    assert!(entry.url.contains(&entry.qemu_version), "{entry:?}");
    assert!(entry.url.ends_with("x86_64-pc-windows-msvc.zip"), "{entry:?}");
    assert_eq!(entry.min_macos, None);

    let error = manifest_entry("riscv64-unknown-plan9").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert!(error.message().contains("riscv64-unknown-plan9"), "{error}");
}

#[skuld::test]
fn a_manifest_table_may_state_the_oldest_macos_or_leave_it_out() {
    let table = |more: &str| {
        let sha = sha_of(b"zip");
        let text = format!("[targets.t]\nqemu_version = \"{VERSION}\"\nurl = \"{URL}\"\nsha256 = \"{sha}\"\n{more}");
        manifest_table::<ManifestEntry>(&text, "m.toml", "t").unwrap().unwrap()
    };

    assert_eq!(table("min_macos = 26\n").min_macos, Some(26));
    assert_eq!(table("").min_macos, None);
}

#[skuld::test]
fn a_mac_runs_the_build_from_the_oldest_macos_it_states_on() {
    type Version = std::io::Result<Option<(u32, u32)>>;
    let cases: [(Version, Option<&str>); 7] = [
        (Ok(Some((15, 6))), Some("this Mac runs macOS 15.6")),
        (Ok(Some((25, 9))), Some("this Mac runs macOS 25.9")),
        (Ok(Some((26, 0))), None),
        (Ok(Some((26, 4))), None),
        (Ok(Some((27, 3))), None),
        (Ok(None), Some("this host is not macOS")),
        (
            Err(std::io::Error::other("sysctl said no")),
            Some("cannot tell this Mac's version: sysctl said no"),
        ),
    ];
    for (version, refusal) in cases {
        let told = require_macos(26, &version).err();
        assert_eq!(
            told.map(|e| (e.kind(), e.message().to_owned())),
            refusal.map(|why| (
                ErrorKind::Unavailable,
                format!("devvm's QEMU needs macOS 26 or later; {why}")
            )),
            "{version:?}"
        );
    }
}

/// A launch of an image that is already built resolves QEMU without a build before it.
#[skuld::test]
fn a_mac_older_than_the_build_needs_downloads_nothing_and_uses_no_cached_build(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let entry = ManifestEntry {
        min_macos: Some(26),
        ..world.entry.clone()
    };
    let on = |major, minor| {
        LazyInstall::from_source(Source::new(
            Box::leak(Box::new(RecordingHost::on_macos(major, minor))),
            world.dirs.clone(),
            Arc::new(ConfigFile::new(&world.dirs)),
            world.fetcher.clone(),
            world.progress.clone(),
            pinning(Ok(entry.clone()), verified(&world.asked)),
        ))
    };
    let refused = || {
        let error = on(15, 6).get().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        assert_eq!(
            error.message(),
            "devvm's QEMU needs macOS 26 or later; this Mac runs macOS 15.6"
        );
    };

    refused();
    assert_eq!(world.transport.gets(), 0);

    on(26, 0).get().unwrap();
    assert_eq!(world.transport.gets(), 1);
    refused();
}

#[skuld::test]
fn a_manifest_entry_that_failed_is_told_whole_each_time(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let failed = crate::Error::new(ErrorKind::Unavailable, "no build for this host")
        .with_source(std::io::Error::other("the cause"))
        .with_serial_log("serial.log");
    let source = Source::new(
        host::current(),
        world.dirs.clone(),
        Arc::new(ConfigFile::new(&world.dirs)),
        world.fetcher.clone(),
        world.progress.clone(),
        pinning(Err(failed), verified(&world.asked)),
    );

    let error = source.entry().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(error.message(), "no build for this host (serial log: serial.log)");
    assert_eq!(error.serial_log(), Some(Path::new("serial.log")));
    assert_eq!(std::error::Error::source(&error).unwrap().to_string(), "the cause");
}

#[skuld::test]
fn resolve_downloads_extracts_and_publishes_once(#[fixture(unicode_home)] home: &Path) {
    let zip = zip_of(&files());
    let world = world(home, zip.clone());

    let installs: Vec<QemuInstall> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| world.source.resolve().unwrap()))
            .collect();
        handles.into_iter().map(|handle| handle.join().unwrap()).collect()
    });

    assert_eq!(world.transport.gets(), 1, "four threads on a fresh cache download once");
    assert!(installs.iter().all(|install| install.bin == installs[0].bin));
    assert!(installs[0].bin.ends_with("bin") && installs[0].share.ends_with("share"));
    assert_eq!(installs[0].version, VERSION);
    assert_eq!(installs[0].zip_sha256, Some(sha_of(&zip)));
    assert!(installs[0].tool("qemu-img").is_file());
    assert!(installs[0].share.join("edk2-x86_64-code.fd").is_file());
    assert_eq!(
        visible(&world.dirs.qemu()).len(),
        1,
        "{:?}",
        entries(&world.dirs.qemu())
    );
    let all = entries(&world.dirs.qemu());
    assert!(!all.iter().any(|name| name.starts_with(".extract-")), "{all:?}");
    assert_eq!(
        world.asked.lock().unwrap().len(),
        2,
        "the archive was extracted and checked once"
    );
}

/// The build is in use for as long as the install lasts.
#[skuld::test]
fn a_downloaded_build_that_an_install_names_is_not_removed_until_the_install_is_gone(
    #[fixture(unicode_home)] home: &Path,
) {
    let cached = Cached::new(home);
    let old = cached.resolve("1.0");
    drop(cached.resolve("2.0"));
    assert!(old.tool("qemu-img").is_file(), "a build in use stays");

    let bin = old.bin.clone();
    drop(old);
    let new = cached.resolve("3.0");

    assert!(!bin.exists());
    assert!(new.tool("qemu-img").is_file());
}

#[skuld::test]
fn a_build_that_lost_a_tool_gets_it_back(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let install = world.source.resolve().unwrap();
    std::fs::remove_file(install.tool("qemu-system-aarch64")).unwrap();

    let again = world.source.resolve().unwrap();

    assert_eq!(again.bin, install.bin);
    assert!(install.tool("qemu-system-aarch64").is_file());
}

/// The architecture whose guests this PC does not run.
fn other_arch() -> Arch {
    match Arch::host() {
        Arch::Amd64 => Arch::Arm64,
        Arch::Arm64 => Arch::Amd64,
    }
}

/// `tool` in a build.
fn in_bin(tool: &str) -> String {
    format!("bin/{tool}{}", std::env::consts::EXE_SUFFIX)
}

/// Resolves, with `verify`, a published build that lost the file `lost`, which every extraction loses too: an antivirus
/// takes it each time it appears.
fn resolve_without(home: &Path, lost: &str, verify: Verify) -> (World, PathBuf, Result<QemuInstall>) {
    let mut world = world(home, zip_of(&files()));
    let bin = world.source.resolve().unwrap().bin;
    std::fs::remove_file(bin.parent().unwrap().join(lost)).unwrap();
    let lost = lost.to_owned();
    let verify: Verify = Arc::new(move |install, name| {
        let _ = std::fs::remove_file(install.bin.parent().unwrap().join(&lost));
        verify(install, name)
    });
    world.source = world.source_with(Config::default(), verify);
    let resolved = world.source.resolve();
    (world, bin, resolved)
}

/// The warnings that a build is used as it is.
fn used_as_it_is(world: &World) -> Vec<String> {
    let mut warnings = world.progress.warnings();
    warnings.retain(|warning| warning.contains("is used as it is"));
    warnings
}

#[skuld::test]
fn a_build_that_cannot_be_repaired_is_used_when_not_every_guest_here_needs_the_file(
    #[fixture(unicode_home)] home: &Path,
) {
    let files = ArchFiles::of(other_arch());
    let lost = [
        in_bin(&files.system),
        format!("share/{}", files.code),
        format!("share/{}", files.vars),
        "share/efi-e1000.rom".to_owned(),
        "share/vgabios-stdvga.bin".to_owned(),
    ];
    for (index, lost) in lost.iter().enumerate() {
        let (world, bin, resolved) = resolve_without(&home.join(index.to_string()), lost, prints(VERSION));

        let install = resolved.unwrap();
        assert_eq!(install.bin, bin);
        assert!(install.hold.is_some());
        let name = lost.rsplit('/').next().unwrap();
        let warnings = used_as_it_is(&world);
        assert!(
            matches!(warnings.as_slice(), [warning] if warning.contains(name) && !warning.contains(".extract-")),
            "{warnings:?}"
        );
    }
}

/// What a build that is refused lacks, as `error` says it.
fn lacks(error: &Error) -> &str {
    let (_, lacks) = error
        .message()
        .split_once("cannot be used as it is (")
        .unwrap_or_else(|| panic!("{error}"));
    lacks
}

#[skuld::test]
fn a_build_that_cannot_be_repaired_is_an_error_naming_the_file_when_a_launch_here_needs_it(
    #[fixture(unicode_home)] home: &Path,
) {
    let files = ArchFiles::of(Arch::host());
    let mut needed = vec![in_bin("qemu-img"), in_bin(&files.system)];
    needed.extend(LIBRARIES.map(str::to_owned));
    let share = [files.code.as_str(), files.vars];
    needed.extend(
        share
            .iter()
            .chain([&"efi-virtio.rom"])
            .map(|name| format!("share/{name}")),
    );
    for (index, lost) in needed.iter().enumerate() {
        let (world, _, resolved) = resolve_without(&home.join(index.to_string()), lost, prints(VERSION));

        let error = resolved.expect_err(lost);
        assert!(
            lacks(&error).contains(lost.rsplit('/').next().unwrap()),
            "{lost}: {error}"
        );
        assert!(!error.message().contains(".extract-"), "{error}");
        assert!(used_as_it_is(&world).is_empty(), "{:?}", used_as_it_is(&world));
    }
}

#[skuld::test]
fn a_program_launched_by_two_spellings_of_its_path_is_one_client(#[fixture(unicode_home)] home: &Path) {
    let program = home.join("program");
    std::fs::write(&program, b"a program").unwrap();
    std::fs::create_dir(home.join("sub")).unwrap();
    let spelled = home.join("sub").join("..").join("program");
    assert_ne!(spelled.as_os_str(), program.as_os_str());

    let client = client_at(Ok(program)).unwrap();

    assert_eq!(client_at(Ok(spelled)).unwrap().as_os_str(), client.as_os_str());
}

#[skuld::test]
fn a_program_whose_path_cannot_be_resolved_is_known_by_the_path_as_launched(#[fixture(unicode_home)] home: &Path) {
    let gone = home.join("sub").join("..").join("gone");

    assert_eq!(client_at(Ok(gone.clone())).unwrap().as_os_str(), gone.as_os_str());
    let error = client_at(Err(std::io::Error::other("the cause"))).unwrap_err();
    assert!(error.message().contains("the cause"), "{error}");
}

#[skuld::test]
fn a_second_resolve_does_not_fetch(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let first = world.source.resolve().unwrap();
    let checks = world.asked.lock().unwrap().len();

    let second = world.source.resolve().unwrap();

    assert_eq!(first.bin, second.bin);
    assert_eq!(world.transport.gets(), 1);
    assert_eq!(
        world.asked.lock().unwrap().len(),
        checks,
        "a published install is not extracted or checked again"
    );
}

#[skuld::test]
fn the_extracted_tools_are_asked_for_their_version_before_publication(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let install = world.source.resolve().unwrap();

    let asked = world.asked.lock().unwrap().clone();
    for tool in ["qemu-img", "qemu-system-x86_64"] {
        let name = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
        assert!(
            asked
                .iter()
                .any(|path| path.file_name().is_some_and(|n| n == name.as_str())),
            "{tool} was not asked: {asked:?}"
        );
    }
    assert!(
        asked.iter().all(|path| !path.starts_with(&install.bin)),
        "the tools are checked in the extraction directory, before they are published"
    );
}

#[skuld::test]
fn a_tool_that_prints_another_version_is_refused_and_publishes_nothing(#[fixture(unicode_home)] home: &Path) {
    let good = zip_of(&files());
    let world = world_with(home, good.clone(), sha_of(&good), Arc::default(), prints("9.0.0"));

    let error = world.source.resolve().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(
        error.message().contains(VERSION) && error.message().contains("9.0.0"),
        "{error}"
    );
    assert!(visible(&world.dirs.qemu()).is_empty());
}

/// How the task named `label` ended; `None` when it never began or has not ended.
fn outcome_of(progress: &MemoryProgress, label: &str) -> Option<TaskOutcome> {
    let events = progress.events();
    let id = events.iter().find_map(|event| match event {
        Event::Begin { id, label: l, .. } if l == label => Some(*id),
        _ => None,
    })?;
    events.iter().find_map(|event| match event {
        Event::End { id: ended, outcome } if *ended == id => Some(*outcome),
        _ => None,
    })
}

#[skuld::test]
fn extracting_the_archive_is_a_task_that_finishes_when_the_install_is_published(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    world.source.resolve().unwrap();
    assert_eq!(
        outcome_of(&world.progress, &format!("extracting QEMU {VERSION}")),
        Some(TaskOutcome::Finished)
    );
}

#[skuld::test]
fn a_refused_extraction_ends_its_task_abandoned(#[fixture(unicode_home)] home: &Path) {
    let good = zip_of(&files());
    let world = world_with(home, good.clone(), sha_of(&good), Arc::default(), prints("9.0.0"));
    world.source.resolve().unwrap_err();
    assert_eq!(
        outcome_of(&world.progress, &format!("extracting QEMU {VERSION}")),
        Some(TaskOutcome::Abandoned)
    );
}

#[skuld::test]
fn an_archive_missing_a_file_is_refused_naming_it(#[fixture(unicode_home)] home: &Path) {
    for lost in ["edk2-i386-vars.fd", "efi-virtio.rom"] {
        let mut files = files();
        files.retain(|(name, _)| !name.ends_with(lost));
        let world = world(&home.join(lost), zip_of(&files));

        let error = world.source.resolve().expect_err(lost);

        assert_eq!(error.kind(), ErrorKind::Store, "{error}");
        assert!(error.message().contains(&format!("{lost} is missing")), "{error}");
        assert!(!error.message().contains(".extract-"), "{error}");
        assert!(visible(&world.dirs.qemu()).is_empty());
    }
}

/// Puts a link that leads to itself at `file`: a look at it fails on every host.
fn make_unseen(file: &Path) {
    std::fs::remove_file(file).unwrap();
    symlink(file, file);
}

#[skuld::test]
fn a_file_of_a_downloaded_build_that_cannot_be_looked_at_is_not_said_to_be_missing(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let arch_files = ArchFiles::of(Arch::host());
    let needed = [
        in_bin("qemu-img"),
        format!("share/{}", arch_files.code),
        "share/efi-virtio.rom".to_owned(),
        LIBRARIES[0].to_owned(),
    ];
    for (index, unseen) in needed.iter().enumerate() {
        let world = world(&home.join(index.to_string()), zip_of(&files()));
        let install = world.source.resolve().unwrap();
        make_unseen(&install.bin.parent().unwrap().join(unseen));

        let error = world.source.resolve().expect_err(unseen);

        assert!(lacks(&error).contains("cannot look at"), "{unseen}: {error}");
        assert!(!lacks(&error).contains("is missing"), "{unseen}: {error}");
    }
}

#[skuld::test]
fn a_file_of_a_configured_qemu_that_cannot_be_looked_at_is_not_said_to_be_missing(
    #[fixture(unicode_home)] home: &Path,
    #[fixture(symlinks)] _group: &Group,
) {
    let tool = format!("qemu-img{}", std::env::consts::EXE_SUFFIX);
    let firmware = format!("share/{}", ArchFiles::of(Arch::host()).code);
    for (index, unseen) in [tool, firmware].iter().enumerate() {
        let bin = home.join(index.to_string()).join("bin");
        make_tools(&bin);
        make_firmware(&bin.join("share"));
        make_unseen(&bin.join(unseen));

        let error = configured(&bin, Arch::host()).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        assert!(error.message().contains("cannot look at"), "{error}");
        assert!(!error.message().contains("is missing"), "{error}");
    }
}

/// Every file called `name` under `dir`, however deep.
fn find(dir: &Path, name: &str, found: &mut Vec<PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read {
        let path = entry.unwrap().path();
        if path.is_dir() {
            find(&path, name, found);
        } else if path.file_name().is_some_and(|n| n == name) {
            found.push(path);
        }
    }
}

/// What becomes of an entry whose name points out of the extraction directory.
#[derive(Clone, Copy)]
enum Outcome {
    /// The archive is refused, naming the entry.
    Refused,
    /// The archive is accepted and the entry is unpacked at this path under the install.
    Unpacked(&'static str),
}

/// A name Windows gives a special meaning (a stream, a device) is refused there and is an ordinary file name elsewhere.
#[cfg(windows)]
const fn special(_path: &'static str) -> Outcome {
    Outcome::Refused
}

#[cfg(not(windows))]
const fn special(path: &'static str) -> Outcome {
    Outcome::Unpacked(path)
}

/// Entry names that point out of the extraction directory by one route or another.
const ESCAPES: &[(&str, Outcome)] = &[
    ("../escaped.txt", Outcome::Refused),
    ("bin/../../escaped.txt", Outcome::Refused),
    ("bin/../../../escaped.txt", Outcome::Refused),
    ("..\\escaped.txt", Outcome::Refused),
    ("bin\\..\\..\\escaped.txt", Outcome::Refused),
    // The zip crate drops the root or the drive of an absolute name, and the entry lands inside the install.
    ("/escaped.txt", Outcome::Unpacked("escaped.txt")),
    ("\\escaped.txt", Outcome::Unpacked("escaped.txt")),
    ("C:\\escaped.txt", Outcome::Unpacked("escaped.txt")),
    ("C:/escaped.txt", Outcome::Unpacked("escaped.txt")),
    ("//server/share/escaped.txt", Outcome::Unpacked("escaped.txt")),
    ("escaped.txt:stream", special("escaped.txt:stream")),
    ("bin/NUL/escaped.txt", special("bin/NUL/escaped.txt")),
];

/// An archive holding an entry that points out of the extraction directory is refused naming the entry, or the entry is
/// unpacked at the exact path inside the published install; it is never a file anywhere else, and never dropped.
#[skuld::test]
fn a_zip_entry_that_points_out_of_the_extraction_directory_never_lands_outside_the_install(
    #[fixture(unicode_home)] home: &Path,
) {
    for (index, (name, outcome)) in ESCAPES.iter().enumerate() {
        let mut files = files();
        files.push(((*name).to_owned(), b"x".to_vec()));
        let sub = home.join(format!("escape-{index}"));
        std::fs::create_dir_all(&sub).unwrap();
        let world = world(&sub, zip_of(&files));
        let qemu = world.dirs.qemu();

        let landed = match (outcome, world.source.resolve()) {
            (Outcome::Unpacked(path), Ok(install)) => {
                let file = install.bin.parent().unwrap().join(path);
                assert!(file.is_file(), "{name:?} was not unpacked at {}", file.display());
                Some(file)
            }
            (Outcome::Refused, Err(error)) => {
                assert_eq!(error.kind(), ErrorKind::Store, "{name:?}: {error}");
                assert!(error.message().contains("escaped.txt"), "{name:?}: {error}");
                assert!(visible(&qemu).is_empty(), "{name:?} left {:?}", entries(&qemu));
                None
            }
            (Outcome::Refused, Ok(_)) => panic!("{name:?} was accepted"),
            (Outcome::Unpacked(_), Err(error)) => panic!("{name:?} was refused: {error}"),
        };

        let mut found = Vec::new();
        find(&sub, "escaped.txt", &mut found);
        assert!(
            found.iter().all(|path| Some(path) == landed.as_ref()),
            "{name:?} was unpacked to {found:?}, not only to {landed:?}"
        );
    }
}

#[skuld::test]
fn a_dot_dot_entry_is_refused_naming_the_entry(#[fixture(unicode_home)] home: &Path) {
    for (index, name) in ["../escaped.txt", "bin/../../escaped.txt"].iter().enumerate() {
        let mut files = files();
        files.push(((*name).to_owned(), b"x".to_vec()));
        let sub = home.join(format!("dotdot-{index}"));
        std::fs::create_dir_all(&sub).unwrap();
        let world = world(&sub, zip_of(&files));

        let error = world.source.resolve().unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Store, "{name:?}: {error}");
        assert!(error.message().contains("escaped.txt"), "{name:?}: {error}");
        assert!(visible(&world.dirs.qemu()).is_empty());
    }
}

#[skuld::test]
fn an_extracted_file_has_the_execute_bits_the_zip_records(#[fixture(unicode_home)] home: &Path) {
    let zip = zip_with(&files(), |name| {
        let mode = if name.starts_with("bin/") { 0o755 } else { 0o644 };
        SimpleFileOptions::default().unix_permissions(mode)
    });
    let world = world(home, zip);

    let install = world.source.resolve().unwrap();

    // Windows files have no permission bits: there, the host reports no mode at all.
    let host = host::current();
    let unix = host.unix_mode(&std::fs::metadata(&install.bin).unwrap()).is_some();
    let owner_execute = |path: PathBuf| {
        host.unix_mode(&std::fs::metadata(path).unwrap())
            .map(|mode| mode & 0o100 != 0)
    };
    assert_eq!(owner_execute(install.tool("qemu-img")), unix.then_some(true));
    assert_eq!(
        owner_execute(install.share.join("edk2-x86_64-code.fd")),
        unix.then_some(false)
    );
}

/// The permission bits of `path` as the host reports them, or `None` where files have none (Windows).
fn permission_bits(path: &Path) -> Option<u32> {
    host::current()
        .unix_mode(&std::fs::metadata(path).unwrap())
        .map(|mode| mode & 0o7777)
}

#[skuld::test]
fn a_file_whose_entry_records_no_mode_is_0644_less_the_umask(#[fixture(unicode_home)] home: &Path) {
    let zip = zip_with(&files(), |_| SimpleFileOptions::default().external_attributes(0));
    let world = world(home, zip);

    let install = world.source.resolve().unwrap();

    // A file the host creates asking for 0644, so the umask applies to it as to the extraction.
    let probe = home.join("probe");
    host::current().create_new_with_mode(&probe, 0o644).unwrap();
    let expected = permission_bits(&probe);
    assert_eq!(permission_bits(&install.tool("qemu-img")), expected);
    assert_eq!(permission_bits(&install.share.join("edk2-x86_64-code.fd")), expected);
}

#[skuld::test]
fn a_setuid_entry_extracts_without_the_setuid_bit(#[fixture(unicode_home)] home: &Path) {
    let zip = zip_with(&files(), |name| {
        let mode = if name.starts_with("bin/") { 0o104_755 } else { 0o100_644 };
        SimpleFileOptions::default()
            .system(System::Unix)
            .external_attributes(mode << 16)
    });
    let world = world(home, zip);

    let install = world.source.resolve().unwrap();

    let mode = permission_bits(&install.tool("qemu-img"));
    assert_eq!(mode.map(|mode| mode & 0o7000), mode.map(|_| 0), "{mode:?}");
    assert_eq!(mode.map(|mode| mode & 0o100), mode.map(|_| 0o100), "{mode:?}");
}

#[skuld::test]
fn an_archive_with_two_entries_of_one_name_is_refused(#[fixture(unicode_home)] home: &Path) {
    // The zip writer refuses a second entry of one name, so the second is written under a name of the same length and
    // renamed in the bytes.
    let mut files = files();
    files.push(("share/edk2-arm-vars.fX".to_owned(), b"second".to_vec()));
    let mut zip = zip_of(&files);
    let (written, renamed) = (b"share/edk2-arm-vars.fX", b"share/edk2-arm-vars.fd");
    let mut at = 0;
    while let Some(found) = zip[at..].windows(written.len()).position(|window| window == written) {
        at += found;
        zip[at..at + written.len()].copy_from_slice(renamed);
    }
    let world = world(home, zip);

    let error = world.source.resolve().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(error.message().contains("two entries of one name"), "{error}");
    assert!(visible(&world.dirs.qemu()).is_empty());
}

#[skuld::test]
fn a_symbolic_link_in_the_zip_is_refused(#[fixture(unicode_home)] home: &Path) {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in files() {
        writer.start_file(name.as_str(), SimpleFileOptions::default()).unwrap();
        writer.write_all(&bytes).unwrap();
    }
    writer
        .add_symlink("share/link", "../outside", SimpleFileOptions::default())
        .unwrap();
    let world = world(home, writer.finish().unwrap().into_inner());

    let error = world.source.resolve().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Store, "{error}");
    assert!(error.message().contains("symbolic link"), "{error}");
    assert!(visible(&world.dirs.qemu()).is_empty());
}

#[skuld::test]
fn a_corrupt_zip_is_a_checksum_error_and_leaves_no_entry(#[fixture(unicode_home)] home: &Path) {
    let good = zip_of(&files());
    let mut bad = good.clone();
    bad[10] ^= 0xff;
    let world = world_with(
        home,
        bad,
        sha_of(&good),
        Arc::default(),
        Arc::new(|_, _| unreachable!("a corrupt archive is never extracted")),
    );

    let error = world.source.resolve().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Checksum, "{error}");
    assert!(visible(&world.dirs.qemu()).is_empty());
}

#[skuld::test]
fn a_stale_extraction_directory_is_removed_by_the_next_resolve(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let stale = world.dirs.qemu().join(".extract-killed");
    std::fs::create_dir_all(stale.join("bin")).unwrap();
    std::fs::write(stale.join("bin").join("half"), b"half").unwrap();

    world.source.resolve().unwrap();

    assert!(!stale.exists(), "{:?}", entries(&world.dirs.qemu()));
}

#[skuld::test]
fn a_killed_extraction_leaves_no_visible_entry_and_the_next_call_succeeds(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    // The archive is in the download cache, so the helper never reaches the network.
    world.fetcher.fetch(&world.entry.artifact()).unwrap();

    let mut child = crate::test_support::helper::command(
        "qemu-extract",
        &[
            &home.display().to_string(),
            &world.entry.url,
            &world.entry.sha256.to_string(),
        ],
    )
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    // The helper prints a line once the archive is extracted and before it is published, then waits on stdin.
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    assert_eq!(line.trim(), "extracted", "{line:?}");
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(
        visible(&world.dirs.qemu()).is_empty(),
        "a killed extraction published something"
    );

    let install = world.source.resolve().unwrap();
    assert!(install.tool("qemu-img").is_file());
    assert!(
        entries(&world.dirs.qemu())
            .iter()
            .all(|name| !name.starts_with(".extract-")),
        "the killed extraction's directory was not removed"
    );
}

/// Helper `qemu-extract <home> <url> <sha256>`: resolves up to the point where the archive is extracted and checked,
/// tells the test, and waits for stdin to close (the test kills it first).
pub(crate) fn extract_and_wait(args: &[String]) {
    struct Unreachable;
    impl Transport for Unreachable {
        fn get(&self, url: &str, _: Option<Resume>) -> Result<Response> {
            panic!("the helper reached the network for {url}")
        }
    }
    let dirs = Dirs::under(Path::new(&args[0]));
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Arc::new(Fetcher::new(dirs.downloads(), Arc::new(Unreachable), progress.clone()));
    let entry = ManifestEntry {
        qemu_version: VERSION.to_owned(),
        url: args[1].clone(),
        sha256: args[2].parse().unwrap(),
        min_macos: None,
    };
    let verify: Verify = Arc::new(|_, _| {
        println!("extracted");
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        Ok(format!("QEMU emulator version {VERSION}"))
    });
    Source::new(
        host::current(),
        dirs.clone(),
        Arc::new(ConfigFile::new(&dirs)),
        fetcher,
        progress,
        pinning(Ok(entry), verify),
    )
    .resolve()
    .unwrap();
}

pub(crate) fn touch(path: PathBuf) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"x").unwrap();
}

/// The tools a configured QEMU is required to have for `arch`.
pub(crate) fn make_tools_for(dir: &Path, arch: Arch) {
    for tool in ["qemu-img", ArchFiles::of(arch).system.as_str()] {
        touch(dir.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX)));
    }
}

/// The firmware a configured QEMU is required to have for `arch`.
pub(crate) fn make_firmware_for(dir: &Path, arch: Arch) {
    let files = ArchFiles::of(arch);
    for name in [files.code.as_str(), files.vars] {
        touch(dir.join(name));
    }
}

pub(crate) fn make_tools(dir: &Path) {
    make_tools_for(dir, Arch::host());
}

pub(crate) fn make_firmware(dir: &Path) {
    make_firmware_for(dir, Arch::host());
}

#[skuld::test]
fn config_path_with_firmware_beside_or_above_is_accepted_and_without_is_unavailable_naming_both(
    #[fixture(unicode_home)] home: &Path,
) {
    let world = world(home, zip_of(&files()));

    // Firmware in `<dir>/share`.
    let beside = home.join("beside").join("bin");
    make_tools(&beside);
    make_firmware(&beside.join("share"));
    let install = world.source_configured(beside.clone()).resolve().unwrap();
    assert_eq!(install.bin, beside);
    assert_eq!(install.share, beside.join("share"));
    assert_eq!(install.zip_sha256, None);
    assert_eq!(world.transport.gets(), 0, "a configured QEMU downloads nothing");

    // Firmware in `<dir>/../share`.
    let above = home.join("above").join("bin");
    make_tools(&above);
    make_firmware(&home.join("above").join("share"));
    let install = world.source_configured(above.clone()).resolve().unwrap();
    assert_eq!(install.share, home.join("above").join("share"));

    // Firmware nowhere: the error names both places.
    let none = home.join("none").join("bin");
    make_tools(&none);
    let error = world.source_configured(none.clone()).resolve().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("the setting qemu.path is"), "{error}");
    assert!(
        error.message().contains(&none.join("share").display().to_string()),
        "{error}"
    );
    assert!(
        error
            .message()
            .contains(&home.join("none").join("share").display().to_string()),
        "{error}"
    );
}

#[skuld::test]
fn a_relative_qemu_path_is_unavailable_naming_the_setting(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let relative = PathBuf::from("tools").join("qemu").join("bin");
    let source = world.source_configured(relative.clone());

    let error = source.resolve().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("qemu.path"), "{error}");
    assert!(error.message().contains(&relative.display().to_string()), "{error}");
    assert!(!error.message().contains("  "), "a run of spaces in {error}");
    assert_eq!(world.transport.gets(), 0);
}

#[skuld::test]
fn a_configured_directory_without_the_tools_is_unavailable_naming_the_tool(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let empty = home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();

    let error = world.source_configured(empty).resolve().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("the setting qemu.path is"), "{error}");
    assert!(error.message().contains("qemu-img"), "{error}");
}

#[skuld::test]
fn a_configured_directory_is_accepted_for_the_arch_whose_tools_and_firmware_it_holds(
    #[fixture(unicode_home)] home: &Path,
) {
    for arch in [Arch::Amd64, Arch::Arm64] {
        let bin = home.join(arch.as_str()).join("bin");
        make_tools_for(&bin, arch);
        make_firmware_for(&bin.join("share"), arch);

        let install = configured(&bin, arch).unwrap();

        assert_eq!(install.bin, bin);
        assert_eq!(install.share, bin.join("share"));
    }
}

#[skuld::test]
fn a_configured_directory_with_only_the_other_arch_tools_is_unavailable_naming_the_missing_system_emulator(
    #[fixture(unicode_home)] home: &Path,
) {
    for (wanted, held) in [(Arch::Amd64, Arch::Arm64), (Arch::Arm64, Arch::Amd64)] {
        let bin = home.join(wanted.as_str()).join("bin");
        make_tools_for(&bin, held);
        make_firmware_for(&bin.join("share"), wanted);

        let error = configured(&bin, wanted).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        let missing = format!("{}{}", ArchFiles::of(wanted).system, std::env::consts::EXE_SUFFIX);
        assert!(error.message().contains(&missing), "{error}");
    }
}

#[skuld::test]
fn a_configured_directory_with_only_the_other_arch_firmware_is_unavailable_naming_the_missing_firmware(
    #[fixture(unicode_home)] home: &Path,
) {
    for (wanted, held) in [(Arch::Amd64, Arch::Arm64), (Arch::Arm64, Arch::Amd64)] {
        let bin = home.join(wanted.as_str()).join("bin");
        make_tools_for(&bin, wanted);
        make_firmware_for(&bin.join("share"), held);

        let error = configured(&bin, wanted).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        let files = ArchFiles::of(wanted);
        assert!(error.message().contains(&files.code), "{error}");
        assert!(error.message().contains(files.vars), "{error}");
    }
}

fn fake_system_dirs() -> SystemDirs {
    SystemDirs {
        root: PathBuf::from("windows-root"),
        system32: PathBuf::from("windows-root").join("system32"),
    }
}

fn install_at(bin: &str) -> QemuInstall {
    QemuInstall {
        bin: PathBuf::from(bin),
        share: PathBuf::from("share"),
        version: VERSION.to_owned(),
        zip_sha256: None,
        hold: None,
    }
}

#[skuld::test]
fn environment_is_exactly_path_and_systemroot_and_path_has_system32_first() {
    let install = install_at("qemu-bin");
    let environment = install.environment(Some(&fake_system_dirs())).unwrap();

    let names: Vec<_> = environment
        .iter()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["SystemRoot", "PATH"]);
    assert_eq!(environment[0].1, PathBuf::from("windows-root").into_os_string());
    let path: Vec<PathBuf> = std::env::split_paths(&environment[1].1).collect();
    assert_eq!(
        path,
        [
            PathBuf::from("windows-root").join("system32"),
            PathBuf::from("qemu-bin")
        ]
    );
}

#[skuld::test]
fn environment_without_system_dirs_is_path_to_bin_only() {
    let environment = install_at("qemu-bin").environment(None).unwrap();

    assert_eq!(environment.len(), 1);
    assert_eq!(environment[0].0, "PATH");
    assert_eq!(environment[0].1, PathBuf::from("qemu-bin").into_os_string());
}

#[skuld::test]
fn tool_appends_the_platform_suffix() {
    let tool = install_at("qemu-bin").tool("qemu-img");
    assert_eq!(
        tool,
        PathBuf::from("qemu-bin").join(format!("qemu-img{}", std::env::consts::EXE_SUFFIX))
    );
}

#[skuld::test]
fn lazy_install_downloads_nothing_until_get(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let lazy = world.lazy(verified(&world.asked));

    assert_eq!(world.transport.gets(), 0, "nothing is downloaded before get");

    let first = lazy.get().unwrap();
    assert_eq!(world.transport.gets(), 1);
    let again = lazy.get().unwrap();
    assert!(Arc::ptr_eq(&first, &again), "resolved once");
    assert_eq!(world.transport.gets(), 1);
}

#[skuld::test]
fn four_threads_calling_get_resolve_once(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let lazy = world.lazy(verified(&world.asked));

    let installs: Vec<Arc<QemuInstall>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4).map(|_| scope.spawn(|| lazy.get().unwrap())).collect();
        handles.into_iter().map(|handle| handle.join().unwrap()).collect()
    });

    assert!(installs.iter().all(|install| Arc::ptr_eq(install, &installs[0])));
    assert_eq!(world.transport.gets(), 1);
    assert_eq!(world.asked.lock().unwrap().len(), 2, "extracted and checked once");
}

#[skuld::test]
fn a_failed_get_is_not_cached(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    // The first check fails, every later one passes.
    let lazy = world.lazy(Arc::new(move |_, _| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok("QEMU emulator version 9.0.0".to_owned())
        } else {
            Ok(format!("QEMU emulator version {VERSION}"))
        }
    }));

    assert!(lazy.get().is_err(), "the first resolve fails");
    assert!(lazy.get().is_ok(), "the failure was not cached");
}

#[skuld::test]
fn an_unknown_triple_fails_at_get_naming_it_and_downloads_nothing(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let source = Source::new(
        host::current(),
        world.dirs.clone(),
        Arc::new(ConfigFile::new(&world.dirs)),
        world.fetcher.clone(),
        world.progress.clone(),
        pinning(manifest_entry("riscv64-unknown-plan9"), verified(&world.asked)),
    );
    let lazy = LazyInstall::from_source(source);

    assert_eq!(lazy.get().unwrap_err().kind(), ErrorKind::Unavailable);
    let error = lazy.get().unwrap_err();
    assert!(error.message().contains("riscv64-unknown-plan9"), "{error}");
    assert_eq!(world.transport.gets(), 0);
}

#[skuld::test]
fn paths_with_space_and_non_ascii_are_returned_verbatim(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let install = world.source.resolve().unwrap();

    assert!(install.bin.starts_with(home), "{}", install.bin.display());
    let shown = install.tool("qemu-system-x86_64").display().to_string();
    assert!(shown.contains(UNICODE_DIR), "{shown}");
    assert!(install.tool("qemu-system-x86_64").is_file());
}

// The version check ===================================================================================================

/// When this test binary runs as a copy installed as `qemu-img`, prints what it was started with (the version check's
/// environment and working directory) as `--version` output, and exits. Called first in the test binary's `main`.
pub(crate) fn act_as_qemu_img_when_installed_as_one() {
    let exe = std::env::current_exe().unwrap();
    if exe.file_stem().is_none_or(|stem| stem != "qemu-img") {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let mut env: Vec<String> = std::env::vars_os()
        // Windows keeps per-drive working directories in variables named `=C:`, and macOS adds its text encoding to every
        // process it starts: neither is something the parent set.
        .filter(|(name, _)| !name.to_string_lossy().starts_with('=') && name != "__CF_USER_TEXT_ENCODING")
        .map(|(name, value)| format!("env {}={}", name.to_string_lossy(), value.to_string_lossy()))
        .collect();
    env.sort();
    println!("QEMU emulator version {VERSION}");
    println!("cwd {}", cwd.display());
    println!("entries {}", std::fs::read_dir(&cwd).unwrap().count());
    for line in env {
        println!("{line}");
    }
    std::process::exit(0);
}

#[skuld::test]
fn the_version_check_runs_a_tool_with_exactly_qemus_environment_in_an_empty_directory(
    #[fixture(unicode_home)] home: &Path,
) {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let install = QemuInstall {
        bin,
        share: home.join("share"),
        version: VERSION.to_owned(),
        zip_sha256: None,
        hold: None,
    };
    std::fs::copy(std::env::current_exe().unwrap(), install.tool("qemu-img")).unwrap();

    let printed = run_version(host::current(), &install, "qemu-img").unwrap();

    let mut expected: Vec<String> = install
        .environment(host::current().system_dirs().as_ref())
        .unwrap()
        .iter()
        .map(|(name, value)| format!("env {}={}", name.to_string_lossy(), value.to_string_lossy()))
        .collect();
    expected.sort();
    let env: Vec<&str> = printed.lines().filter(|line| line.starts_with("env ")).collect();
    assert_eq!(env, expected, "{printed}");
    assert!(
        printed.contains("entries 0"),
        "the working directory is not empty: {printed}"
    );
    let cwd = printed.lines().find_map(|line| line.strip_prefix("cwd ")).unwrap();
    assert_ne!(
        Path::new(cwd),
        std::env::current_dir().unwrap(),
        "the caller's directory"
    );
}

/// The version check runs in an extraction, whose directory is gone when the error is read.
#[skuld::test]
fn a_tool_that_cannot_be_run_for_its_version_is_named_without_its_directory(#[fixture(unicode_home)] home: &Path) {
    let install = QemuInstall {
        bin: home.join("bin"),
        ..install_at("unused")
    };

    let error = run_version(host::current(), &install, "qemu-img").unwrap_err();

    assert!(error.message().contains("cannot run qemu-img --version"), "{error}");
    assert!(!error.message().contains(&home.display().to_string()), "{error}");
}

#[skuld::test]
fn the_source_reads_config_yaml_from_its_dirs_on_first_use(#[fixture(unicode_home)] home: &Path) {
    let world = world(home, zip_of(&files()));
    let tools = home.join("tools");
    make_tools(&tools);
    make_firmware(&tools.join("share"));

    // Written after the source exists: a read at construction would have found no file.
    write_config(
        &world.dirs,
        &Config {
            qemu_path: Some(tools.clone()),
            ..Config::default()
        },
    );

    assert_eq!(
        world.source.config().unwrap().qemu_path.as_deref(),
        Some(tools.as_path())
    );
}
