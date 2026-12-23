//! The engine over the QEMU backend and the Linux guest (`qemu_parts`), built without touching the user's directories,
//! environment or network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backend::fake::{FakeBackend, fake_spec};
use crate::backend::qemu::sidecar::sidecar_tests::{make_firmware, make_tools};
use crate::backend::qemu::sidecar::{Download, LazyInstall, ManifestEntry, Source as SidecarSource, manifest_entry};
use crate::backend::qemu::{QemuParts, parts_over, qemu_parts};
use crate::backend::{Backend, Backends};
use crate::config::{Config, ConfigFile};
use crate::contain::Lifetime;
use crate::engine::engine_tests::{EngineFixture, engine_fixture, engine_with, instance_in, memory};
use crate::engine::{Engine, ListFilter};
use crate::error::ErrorKind;
use crate::guest::fake::FakeGuests;
use crate::host::{Host, symlink_metadata_if_present};
use crate::iso::{IsoMemo, key_iso};
use crate::recipe::{Recipe, Source};
use crate::store::fetch::Fetcher;
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{key, request};
use crate::test_support::fixtures::{MemoryProgress, build_ctx, iso_fixture, unicode_home};
use crate::test_support::host::{RecordingHost, TestHost};
use crate::test_support::qemu::{scratch_run, socket_dir, write_config};
use crate::test_support::transport::RefusingTransport;
use crate::{Arch, BuildOptions, Dirs, Error, GuestKind, Result, Sha256};

const RUN_DIR_ERROR: &str = "no runtime directory on this test host";

struct QemuEngine {
    engine: Arc<Engine>,
    home: PathBuf,
    dirs: Dirs,
    transport: Arc<RefusingTransport>,
    progress: Arc<MemoryProgress>,
    /// Keeps the state the engine reads: the store, and the instance `foo` in it.
    _state: EngineFixture,
}

impl QemuEngine {
    /// An engine over `dirs`, whose config, data, cache and state directories are below `home`; its runtime directory
    /// can be anywhere.
    fn over(home: &Path, dirs: Dirs) -> QemuEngine {
        QemuEngine::with_parts(home, dirs, &TestHost, |dirs, fetcher, progress| {
            qemu_parts(dirs, Arc::new(ConfigFile::new(dirs)), fetcher, &TestHost, progress)
        })
    }

    /// An engine on a Mac that runs macOS `version`, for which devvm publishes a QEMU that needs macOS 26.
    fn on_macos(home: &Path, version: (u32, u32)) -> QemuEngine {
        let entry = ManifestEntry {
            qemu_version: "11.1.2".to_owned(),
            url: "https://example.test/qemu.zip".to_owned(),
            sha256: Sha256::from_bytes([1; 32]),
            min_macos: Some(26),
        };
        let host = Box::leak(Box::new(RecordingHost::on_macos(version.0, version.1)));
        QemuEngine::pinning(home, host, Ok(entry))
    }

    /// An engine on `host`, for which the manifest pins `entry`.
    fn pinning(home: &Path, host: &'static dyn Host, entry: Result<ManifestEntry>) -> QemuEngine {
        QemuEngine::with_parts(home, Dirs::under(home), host, |dirs, fetcher, progress| {
            let install = LazyInstall::from_source(SidecarSource::new(
                host,
                dirs.clone(),
                Arc::new(ConfigFile::new(dirs)),
                fetcher.clone(),
                progress.clone(),
                Download {
                    entry,
                    verify: Arc::new(|_, _| panic!("the transport gives no QEMU to run")),
                    client: Ok(std::env::current_exe().unwrap()),
                },
            ));
            parts_over(install, dirs, fetcher, host, progress)
        })
    }

    fn with_parts(
        home: &Path,
        dirs: Dirs,
        host: &'static dyn Host,
        parts: impl FnOnce(&Dirs, Arc<Fetcher>, Arc<MemoryProgress>) -> QemuParts,
    ) -> QemuEngine {
        let state = engine_fixture(home, memory());
        instance_in(&state, "foo", home);
        let (transport, progress) = (Arc::new(RefusingTransport::default()), memory());
        let fetcher = Arc::new(Fetcher::new(dirs.downloads(), transport.clone(), progress.clone()));
        let QemuParts { by_guest, guests } = parts(&dirs, fetcher, progress.clone());
        let engine = engine_with(
            dirs.clone(),
            host,
            Backends::new(by_guest).unwrap(),
            Arc::new(guests),
            progress.clone(),
        );
        QemuEngine {
            engine,
            home: home.to_path_buf(),
            dirs,
            transport,
            progress,
            _state: state,
        }
    }

    fn new(home: &Path) -> QemuEngine {
        QemuEngine::over(home, Dirs::under(home))
    }

    /// An engine over the layout of `Dirs::under(home)` except for the runtime directory: `run` is where the host
    /// puts it, or why it cannot name one.
    fn with_run(home: &Path, run: Result<PathBuf>) -> QemuEngine {
        let vars = Dirs::env_under(home).map(|(name, dir)| (name, dir.into_os_string()));
        // Every variable but the runtime directory, which `run` stands in for.
        let var = |name: &str| {
            vars.iter()
                .find(|(key, _)| *key == name && *key != "XDG_RUNTIME_DIR")
                .map(|(_, value)| value.clone())
        };
        let dirs = Dirs::from_lookup(Some(home.to_path_buf()), &var, &|| run.clone()).unwrap();
        QemuEngine::over(home, dirs)
    }

    /// The URLs the engine has asked its transport for.
    fn downloads(&self) -> Vec<String> {
        self.transport.asked()
    }

    /// The error of the engine's Linux guest building a base layer, which downloads the base image.
    fn base_build(&self) -> Error {
        let recipe = crate::recipe::embedded::get("ubuntu-24.04").expect("the embedded Ubuntu recipe");
        let builder = self.engine.guests().builder(GuestKind::Linux).unwrap();
        let mut context = build_ctx(&self.home, Arch::Amd64);
        context.dirs = self.dirs.clone();
        self.engine
            .store()
            .unwrap()
            .build(&request(key(2)), None, |staging| {
                Ok(Built::from_meta(&builder.build_base(
                    &recipe.source,
                    &context,
                    staging.dir,
                )?))
            })
            .expect_err("the transport refuses")
    }

    /// The error of the engine's Windows guest building a base layer from the fixture ISO, which downloads the virtio-win
    /// drivers before it touches QEMU.
    fn windows_base_build(&self) -> Error {
        let iso = self.home.join("windows.iso");
        std::fs::copy(iso_fixture("single-image.iso"), &iso).unwrap();
        let root = key_iso(
            &TestHost,
            &IsoMemo::new(&self.dirs),
            &iso,
            None,
            None,
            Arch::Amd64,
            &*self.progress,
        )
        .unwrap();
        let builder = self.engine.guests().builder(GuestKind::Windows).unwrap();
        let mut context = build_ctx(&self.home, Arch::Amd64);
        context.dirs = self.dirs.clone();
        *context.iso.lock().unwrap() = Some(root);
        let source = Source::Iso {
            path: iso,
            edition: None,
            product_key: None,
        };
        self.engine
            .store()
            .unwrap()
            .build(&request(key(3)), None, |staging| {
                Ok(Built::from_meta(&builder.build_base(&source, &context, staging.dir)?))
            })
            .expect_err("the transport refuses")
    }

    /// The error of the engine's backend launching a machine. (`Instance::start` stops at the seed's placeholder
    /// keys before it reaches the backend.)
    fn launch(&self) -> Error {
        let spec = fake_spec(
            self.home.join("disk.img"),
            self.home.join("serial.log"),
            Lifetime::OutlivesOwner,
        );
        self.engine
            .backends()
            .for_guest(GuestKind::Linux)
            .unwrap()
            .launch(&spec)
            .err()
            .expect("a launch needs QEMU, which the transport refuses, or a runtime directory")
    }
}

#[skuld::test]
fn a_transport_that_refuses_fails_only_the_command_that_downloads(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::new(home);
    let engine = &qemu.engine;

    assert_eq!(engine.list(ListFilter::All).unwrap().len(), 1);
    engine.instance("foo").unwrap();
    engine.reap();
    assert!(qemu.downloads().is_empty(), "{:?}", qemu.downloads());

    let error = qemu.base_build();
    assert_eq!(error.kind(), ErrorKind::Download, "{error}");
    assert!(error.message().contains("no network in this test"), "{error}");
    assert_eq!(qemu.downloads().len(), 1, "{:?}", qemu.downloads());

    engine.instance("foo").unwrap().remove().unwrap();
    assert!(engine.list(ListFilter::All).unwrap().is_empty());
}

#[skuld::test]
fn an_engine_built_with_a_transport_fetches_the_base_through_it(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::new(home);
    // The manifest has no build for some of the hosts the tests run on, and a build needs one or a configured QEMU.
    configure_qemu(&qemu);

    assert_the_build_gets_to_the_base_image(&qemu);
}

/// Puts a QEMU that a launch accepts into the configuration of `qemu`.
fn configure_qemu(qemu: &QemuEngine) {
    let bin = qemu.home.join("own qemu").join("bin");
    make_tools(&bin);
    make_firmware(&bin.join("share"));
    write_config(
        &qemu.dirs,
        &Config {
            qemu_path: Some(bin),
            ..Config::default()
        },
    );
}

fn recipe_from(home: &Path, from: &str) -> Recipe {
    Recipe::parse(&format!("from: {from}\nsteps: []\n"), &home.join("r.devvm.yaml")).unwrap()
}

/// A build of a Linux recipe asks the transport for the base image, first and only.
fn assert_the_build_gets_to_the_base_image(qemu: &QemuEngine) {
    let recipe = recipe_from(&qemu.home, "ubuntu-24.04");
    let Source::DiskImage(pins) = recipe.flatten().unwrap().root else {
        panic!("the embedded Ubuntu recipe starts from a disk image");
    };
    let base = pins.get(Arch::host()).expect("a pin for this host").url.clone();

    let error = qemu.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    assert_eq!(error.kind(), ErrorKind::Download, "{error}");
    assert_eq!(qemu.downloads(), [base], "the build fetched something else");
}

/// `up` and `run` build first, so this is their refusal too.
#[skuld::test]
fn a_mac_older_than_qemu_needs_is_refused_before_a_build_downloads_anything(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::on_macos(home, (15, 6));

    // The ISO is missing: that would be the error if the host were not looked at first.
    for from in ["ubuntu-24.04", "{ iso: missing.iso }"] {
        let error = qemu
            .engine
            .build(&recipe_from(home, from), &BuildOptions::default())
            .err()
            .unwrap();

        assert_eq!(
            (error.kind(), error.message()),
            (
                ErrorKind::Unavailable,
                "devvm's QEMU needs macOS 26 or later; this Mac runs macOS 15.6"
            ),
            "{from}"
        );
        assert!(qemu.downloads().is_empty(), "{from}: {:?}", qemu.downloads());
    }
}

#[skuld::test]
fn a_build_that_can_have_no_qemu_fails_with_the_error_that_says_why(#[fixture(unicode_home)] home: &Path) {
    let invalid = Error::io(
        ErrorKind::Internal,
        "the embedded manifest is invalid",
        std::io::Error::other("no such key"),
    );
    let qemu = QemuEngine::pinning(home, &TestHost, Err(invalid));

    let error = qemu
        .engine
        .build(&recipe_from(home, "ubuntu-24.04"), &BuildOptions::default())
        .err()
        .unwrap();

    assert_eq!(
        (error.kind(), error.message()),
        (ErrorKind::Internal, "the embedded manifest is invalid: no such key")
    );
    let source = std::error::Error::source(&error).expect("the error beneath stays");
    assert_eq!(source.to_string(), "no such key");
    assert!(qemu.downloads().is_empty(), "{:?}", qemu.downloads());
}

#[skuld::test]
fn a_mac_that_qemu_runs_on_builds(#[fixture(unicode_home)] home: &Path) {
    for (n, version) in [(26, 0), (27, 3)].into_iter().enumerate() {
        assert_the_build_gets_to_the_base_image(&QemuEngine::on_macos(&home.join(n.to_string()), version));
    }
}

#[skuld::test]
fn a_mac_older_than_devvms_qemu_needs_builds_with_a_qemu_of_the_users_own(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::on_macos(home, (15, 6));
    configure_qemu(&qemu);

    assert_the_build_gets_to_the_base_image(&qemu);
}

#[skuld::test]
fn a_macos_guest_does_not_need_what_qemu_needs(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::on_macos(home, (15, 6));
    let linux = qemu.engine.backends().for_guest(GuestKind::Linux).unwrap().clone();
    let macos: Arc<dyn Backend> = Arc::new(FakeBackend::new(&TestHost));
    let engine = engine_with(
        qemu.dirs.clone(),
        &TestHost,
        Backends::new(vec![(GuestKind::Linux, linux), (GuestKind::Macos, macos)]).unwrap(),
        Arc::new(FakeGuests),
        memory(),
    );
    let build = |from: &str| engine.build(&recipe_from(home, from), &BuildOptions::default());

    assert_eq!(build("ubuntu-24.04").err().unwrap().kind(), ErrorKind::Unavailable);
    build("macos-27").unwrap();
}

#[skuld::test]
fn a_launch_resolves_qemu_through_the_transport_it_was_given(#[fixture(unicode_home)] home: &Path) {
    // `Dirs::under(home)` can be too long for a socket path: the launch refuses that before it downloads.
    let run = scratch_run();
    let qemu = QemuEngine::with_run(home, Ok(run.path().to_path_buf()));

    let error = qemu.launch();

    // A host the manifest has a build for downloads it; any other fails naming its triple, before the transport.
    if manifest_entry(crate::TARGET).is_ok() {
        assert_eq!(error.kind(), ErrorKind::Download, "{error}");
        assert_eq!(qemu.downloads().len(), 1, "{:?}", qemu.downloads());
    } else {
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        assert!(error.message().contains(crate::TARGET), "{error}");
        assert!(qemu.downloads().is_empty(), "{:?}", qemu.downloads());
    }
}

#[skuld::test]
fn the_engine_serves_a_linux_guest(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::new(home);

    qemu.engine.guests().os(GuestKind::Linux).expect("a Linux guest");
    qemu.engine.guests().builder(GuestKind::Linux).expect("a Linux builder");
}

#[skuld::test]
fn without_a_runtime_directory_the_reap_warns_and_a_launch_fails_naming_it(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::with_run(home, Err(Error::new(ErrorKind::Config, RUN_DIR_ERROR)));

    assert_eq!(qemu.engine.list(ListFilter::All).unwrap().len(), 1);
    qemu.engine.reap();
    let told = qemu.progress.warnings();
    assert!(
        told.iter().any(|m| m.contains(RUN_DIR_ERROR)),
        "the reap does not name the cause: {told:?}"
    );

    let error = qemu.launch();
    assert!(error.message().contains(RUN_DIR_ERROR), "{error}");
    assert!(
        qemu.downloads().is_empty(),
        "a launch that cannot work downloads nothing first: {:?}",
        qemu.downloads()
    );
}

#[skuld::test]
fn building_the_engine_and_listing_create_no_runtime_directory(#[fixture(unicode_home)] home: &Path) {
    let qemu = QemuEngine::new(home);
    let absent = |when: &str| {
        let run = qemu.dirs.run().unwrap();
        assert!(
            symlink_metadata_if_present(run).unwrap().is_none(),
            "{when}: {} exists",
            run.display()
        );
    };

    absent("after construction");
    qemu.engine.list(ListFilter::All).unwrap();
    absent("after list");
    qemu.engine.reap();
    absent("after reap");
}

#[skuld::test]
fn a_launch_over_a_runtime_path_it_refuses_downloads_nothing(#[fixture(unicode_home)] home: &Path) {
    // In the socket directory so the path is short enough that a launch does not refuse it for length first; the `f`
    // prefix cannot collide with a scratch run's `r` name.
    let file = tempfile::Builder::new()
        .prefix("f")
        .tempfile_in(socket_dir())
        .expect("a file for a runtime path");
    let too_long = home.join("x".repeat(crate::host::current().socket_path_max()));
    let cases = [
        (too_long, ErrorKind::Unavailable, "XDG_RUNTIME_DIR"),
        (file.path().to_path_buf(), ErrorKind::Io, "is not a directory"),
    ];

    for (n, (run, kind, fragment)) in cases.into_iter().enumerate() {
        let qemu = QemuEngine::with_run(&home.join(n.to_string()), Ok(run.clone()));

        let error = qemu.launch();

        assert_eq!(error.kind(), kind, "{}: {error}", run.display());
        assert!(error.message().contains(fragment), "{}: {error}", run.display());
        assert!(qemu.downloads().is_empty(), "{:?}", qemu.downloads());
    }
}

#[skuld::test]
fn the_engines_windows_builder_fetches_the_virtio_win_drivers_through_its_transport(
    #[fixture(unicode_home)] home: &Path,
) {
    let qemu = QemuEngine::new(home);

    let error = qemu.windows_base_build();

    assert_eq!(error.kind(), ErrorKind::Download, "{error}");
    let asked = qemu.downloads();
    assert!(
        asked.len() == 1 && asked[0].contains("virtio-win"),
        "QEMU is not asked for before the drivers are here: {asked:?}"
    );
}
