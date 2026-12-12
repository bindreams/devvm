use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigFile};
use crate::test_support::fixtures::unicode_home;
use crate::{Dirs, ErrorKind};

fn origin() -> &'static Path {
    Path::new("cfg/config.yaml")
}

#[skuld::test]
fn missing_file_is_the_default_config(#[fixture(unicode_home)] home: &Path) {
    let config = Config::load(&Dirs::under(home)).unwrap();
    assert_eq!(config, Config::default());
}

#[skuld::test]
fn load_reads_config_yaml_from_the_config_dir(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    std::fs::create_dir_all(&dirs.config).unwrap();
    let text = format!("qemu:\n  path: {}\n", r"C:\Program Files\qemu\qemu.exe");
    std::fs::write(dirs.config.join("config.yaml"), text).unwrap();
    let config = Config::load(&dirs).unwrap();
    assert_eq!(config.qemu_path, Some(PathBuf::from(r"C:\Program Files\qemu\qemu.exe")));
}

#[skuld::test]
fn qemu_path_is_read() {
    let config = Config::parse("qemu: { path: /opt/q/qemu-system }", origin()).unwrap();
    assert_eq!(config.qemu_path, Some(PathBuf::from("/opt/q/qemu-system")));
}

#[skuld::test]
fn vz_helper_path_is_read_beside_qemu_path() {
    let config = Config::parse(
        "qemu: { path: /opt/q/bin }\nvz_helper: { path: /opt/vz/devvm-vz-helper }",
        origin(),
    )
    .unwrap();
    assert_eq!(config.qemu_path, Some(PathBuf::from("/opt/q/bin")));
    assert_eq!(config.vz_helper_path, Some(PathBuf::from("/opt/vz/devvm-vz-helper")));
}

#[skuld::test]
fn empty_and_comment_only_files_are_the_default_config() {
    assert_eq!(Config::parse("", origin()).unwrap(), Config::default());
    assert_eq!(Config::parse("# nothing yet\n", origin()).unwrap(), Config::default());
    assert_eq!(Config::parse("qemu: {}", origin()).unwrap(), Config::default());
    assert_eq!(Config::parse("vz_helper: {}", origin()).unwrap(), Config::default());
}

#[skuld::test]
fn unknown_key_is_an_error_naming_it_and_the_file() {
    for text in ["qemuu: 1", "qemu: { pth: x }", "vz_helper: { pth: x }"] {
        let error = Config::parse(text, origin()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Config);
        assert!(error.message().contains("cfg/config.yaml"), "{error}");
        assert!(
            error.message().contains("qemuu") || error.message().contains("pth"),
            "{error}"
        );
    }
}

#[skuld::test]
fn invalid_yaml_error_names_the_file() {
    let error = Config::parse("qemu: [", origin()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.message().contains("cfg/config.yaml"), "{error}");
}

#[skuld::test]
fn bom_and_crlf_are_accepted() {
    let config = Config::parse("\u{feff}qemu:\r\n  path: /q\r\n", origin()).unwrap();
    assert_eq!(config.qemu_path, Some(PathBuf::from("/q")));
}

#[skuld::test]
fn the_config_file_is_read_on_first_use_and_a_bad_one_fails_naming_it(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    let config = ConfigFile::new(&dirs);
    let file = dirs.config.join("config.yaml");

    // Written after the value exists: a read at construction would have found no file.
    std::fs::create_dir_all(&dirs.config).unwrap();
    std::fs::write(&file, "qemu: [not, a, mapping]").unwrap();
    let error = config.get().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Config, "{error}");
    assert!(error.message().contains(&file.display().to_string()), "{error}");

    std::fs::write(&file, "qemu: { path: /q }").unwrap();
    assert_eq!(
        config.get().unwrap().qemu_path,
        Some(PathBuf::from("/q")),
        "a failure is not kept"
    );
}

#[skuld::test]
fn unreadable_config_is_an_io_error_naming_the_path(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    // A directory where the file should be.
    std::fs::create_dir_all(dirs.config.join("config.yaml")).unwrap();
    let error = Config::load(&dirs).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert!(error.message().contains("config.yaml"), "{error}");
}
