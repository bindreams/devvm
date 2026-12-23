use std::path::Path;
use std::sync::Arc;

use super::{macos_27, macos_check, vz_checks};
use crate::backend::Detail;
use crate::backend::qemu::sidecar::sidecar_tests::Counting;
use crate::backend::vz::install::{HELPER, HelperEntry, LazyHelper};
use crate::config::{Config, ConfigFile};
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::qemu::write_config;
use crate::{Dirs, ErrorKind, Sha256, host};

/// What `Host::macos_version` answers.
type Version = std::io::Result<Option<(u32, u32)>>;

fn version(major: u32, minor: u32) -> Version {
    Ok(Some((major, minor)))
}

#[skuld::test]
fn macos_guests_need_macos_27_and_the_line_says_what_the_host_runs_without_failing() {
    let cases: [(Version, bool, &str); 5] = [
        (version(27, 2), true, "this host runs macOS 27.2"),
        (version(28, 0), true, "this host runs macOS 28.0"),
        (
            version(26, 4),
            false,
            "macOS guests need macOS 27; this host runs macOS 26.4",
        ),
        (Ok(None), false, "macOS guests need macOS 27; this host is not macOS"),
        (
            Err(std::io::Error::other("sysctl said no")),
            false,
            "macOS guests need macOS 27; cannot tell this host's version: sysctl said no",
        ),
    ];
    for (read, runs, line) in cases {
        let refusal = macos_27(&read).err().map(|e| (e.kind(), e.message().to_owned()));
        assert_eq!(
            refusal,
            (!runs).then(|| (ErrorKind::Unavailable, line.to_owned())),
            "{read:?}"
        );
        let check = macos_check(&read);
        assert_eq!(check.name, "macos guests");
        assert_eq!(check.outcome.expect("the line never fails"), line);
    }
}

/// A helper resolved from `dirs`, whose manifest pins `entry`, and which never downloads.
fn helper(dirs: &Dirs, entry: Option<HelperEntry>) -> LazyHelper {
    let progress = Arc::new(MemoryProgress::default());
    let fetcher = Arc::new(Fetcher::new(
        dirs.downloads(),
        Counting::serving(Vec::new()),
        progress.clone(),
    ));
    LazyHelper::new(
        dirs.clone(),
        Arc::new(ConfigFile::new(dirs)),
        fetcher,
        progress,
        host::current(),
        Ok(entry),
    )
}

#[skuld::test]
fn availability_is_asked_nothing_and_doctor_gets_the_helper_and_the_macos_lines(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let helper = helper(&dirs, None);

    assert_eq!(vz_checks(&helper, &TestHost, Detail::Brief), Vec::new());
    let names: Vec<String> = vz_checks(&helper, &TestHost, Detail::Full)
        .into_iter()
        .map(|check| check.name)
        .collect();
    assert_eq!(names, ["vz helper", "macos guests"]);
}

#[skuld::test]
fn the_helper_line_names_where_the_helper_comes_from_or_fails_naming_the_setting(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let line = |helper: &LazyHelper| vz_checks(helper, &TestHost, Detail::Full).remove(0).outcome;

    let error = line(&helper(&dirs, None)).unwrap_err();
    assert!(error.contains("vz_helper.path"), "{error}");

    let sha256: Sha256 = "ab".repeat(32).parse().unwrap();
    let entry = HelperEntry {
        version: "0.1.0".to_owned(),
        url: "https://example.test/vz-helper.zip".to_owned(),
        sha256,
    };
    let pinned = line(&helper(&dirs, Some(entry))).unwrap();
    assert!(
        pinned.contains("0.1.0") && pinned.contains(&sha256.to_string()),
        "{pinned}"
    );

    let mine = home.join(HELPER);
    std::fs::write(&mine, b"mine").unwrap();
    write_config(
        &dirs,
        &Config {
            vz_helper_path: Some(mine.clone()),
            ..Config::default()
        },
    );
    let configured = line(&helper(&dirs, None)).unwrap();
    assert!(configured.contains(&mine.display().to_string()), "{configured}");
}
