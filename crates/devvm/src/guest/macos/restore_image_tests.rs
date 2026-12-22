//! The macOS version a restore image installs, and the first boot that version takes.

use std::path::Path;

use zip::write::SimpleFileOptions;

use super::{FirstBoot, first_boot, product_version, restore_image_version};
use crate::ErrorKind;
use crate::backend::qemu::sidecar::sidecar_tests::zip_with;
use crate::test_support::fixtures::unicode_home;

/// The `SystemVersion.plist` of a restore image of macOS `version`, as Apple writes it.
fn system_version(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>ProductBuildVersion</key>
	<string>25G83</string>
	<key>ProductName</key>
	<string>macOS</string>
	<key>ProductVersion</key>
	<string>{version}</string>
</dict>
</plist>
"#
    )
}

/// A restore image at `home/<name>` holding `files`, deflated as Apple's are.
fn image(home: &Path, name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let files: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
        .collect();
    let path = home.join(name);
    std::fs::write(
        &path,
        zip_with(&files, |_| {
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)
        }),
    )
    .unwrap();
    path
}

#[skuld::test]
fn macos_27_and_later_are_provisioned_and_older_releases_are_edited_offline() {
    let cases = [
        ((27, 0), FirstBoot::Provisioned),
        ((27, 2), FirstBoot::Provisioned),
        ((28, 0), FirstBoot::Provisioned),
        ((26, 6), FirstBoot::EditedOffline),
        ((15, 6), FirstBoot::EditedOffline),
    ];
    for (version, expected) in cases {
        assert_eq!(first_boot(version), expected, "{version:?}");
    }
}

#[skuld::test]
fn the_product_version_is_the_top_level_dictionarys() {
    let nested_first = r#"<plist version="1.0"><dict>
<key>Inner</key><dict><key>ProductVersion</key><string>1.0</string></dict>
<key>List</key><array><string>ProductVersion</string><string>2.0</string></array>
<key>ProductVersion</key><string>26.6.2</string>
</dict></plist>"#;
    let cases = [
        (system_version("26.6.2"), Some("26.6.2")),
        (nested_first.to_owned(), Some("26.6.2")),
        (
            "<plist><dict><key>ProductName</key><string>macOS</string></dict></plist>".to_owned(),
            None,
        ),
        (
            "<plist><dict><key>ProductVersion</key><integer>26</integer></dict></plist>".to_owned(),
            None,
        ),
        ("not xml <<<".to_owned(), None),
    ];
    for (text, expected) in cases {
        assert_eq!(product_version(&text).as_deref(), expected, "{text}");
    }
}

#[skuld::test]
fn a_restore_image_installs_the_version_its_system_version_plist_names(#[fixture(unicode_home)] home: &Path) {
    let ipsw = image(
        home,
        "UniversalMac_15.6.1_24G90_Restore.ipsw",
        &[
            ("BuildManifest.plist", &system_version("9.9")),
            ("SystemVersion.plist", &system_version("15.6.1")),
        ],
    );

    assert_eq!(restore_image_version(&ipsw).unwrap(), (15, 6));
}

#[skuld::test]
fn a_restore_image_whose_version_cannot_be_read_is_a_recipe_error_naming_the_image(
    #[fixture(unicode_home)] home: &Path,
) {
    std::fs::write(home.join("not-a-zip.ipsw"), b"not a zip").unwrap();
    let cases = [
        (home.join("not-a-zip.ipsw"), "not-a-zip.ipsw"),
        (
            image(home, "no-plist.ipsw", &[("Restore.plist", "<plist/>")]),
            "SystemVersion.plist",
        ),
        (
            image(
                home,
                "no-version.ipsw",
                &[("SystemVersion.plist", "<plist><dict></dict></plist>")],
            ),
            "ProductVersion",
        ),
        (
            image(
                home,
                "bad-version.ipsw",
                &[("SystemVersion.plist", &system_version("twenty-six"))],
            ),
            "twenty-six",
        ),
    ];
    for (ipsw, says) in cases {
        let error = restore_image_version(&ipsw).expect_err("a version");
        assert_eq!(error.kind(), ErrorKind::Recipe, "{error}");
        assert!(error.message().contains(&ipsw.display().to_string()), "{error}");
        assert!(error.message().contains(says), "{error}");
    }
}
