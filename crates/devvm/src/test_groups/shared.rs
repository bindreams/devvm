//! Test groups: an environment a test needs and not every host has. Each is a skuld fixture, on unless
//! `DEVVM_TEST_<GROUP>=0` (the test is then ignored). Declared with `test_groups!`; a test joins with
//! `#[fixture(<fixture>)] _group: &Group`.
//!
//! This half needs nothing from the lib, so a test binary can include it by `#[path]`, with `test_harness.rs`, which
//! declares the labels the groups carry. The groups that call the lib are in `test_groups.rs`.

/// Proof that the group is enabled.
pub(crate) struct Group;

/// A group's row in its file's `GROUPS`.
#[allow(
    dead_code,
    reason = "a test binary that includes only this file has no use for the table"
)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GroupEntry {
    /// The switch: the group is off where it is `0`.
    pub(crate) env: &'static str,
    pub(crate) fixture: &'static str,
}

/// The variable that gives a consent group's consent.
pub(crate) fn consent_var(enabled_var: &str) -> String {
    format!("{enabled_var}_CONSENT")
}

/// Consent rule: `Ok(false)` if the group is off, `Err` unless `<enabled_var>_CONSENT` is `1`.
pub(crate) fn check_group(
    enabled_var: &str,
    opt_out: &str,
    var: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    let consent = consent_var(enabled_var);
    if require_enabled(enabled_var, &var).is_err() {
        return Ok(false);
    }
    if var(&consent).as_deref() != Some("1") {
        return Err(format!(
            "tests under {enabled_var} touch real system state and run only in a sandbox (a container, VM or \
             CI); set {consent}=1 there to consent, or {opt_out}"
        ));
    }
    Ok(true)
}

/// A group's `requires`: `Err` only when `enabled_var` is `0`.
pub(crate) fn require_enabled(enabled_var: &str, var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    if var(enabled_var).as_deref() == Some("0") {
        return Err(format!("{enabled_var}=0"));
    }
    Ok(())
}

/// A consent group's setup: [`check_group`]'s rule, where `what` says what the group does.
pub(crate) fn require_consent(
    enabled_var: &str,
    opt_out: &str,
    what: &str,
    var: impl Fn(&str) -> Option<String>,
) -> Result<Group, String> {
    match check_group(enabled_var, opt_out, var) {
        Ok(true) => Ok(Group),
        // skuld runs the fixture of an ignored test under `--run-ignored only`, so an off group must fail here too.
        Ok(false) => Err(format!("{enabled_var}=0")),
        Err(why) => Err(format!("the group {what}: {why}")),
    }
}

/// Declares a file's test groups and `GROUPS`, its table of them. Each group is
/// `<LABEL> => <fixture>, env = "<NAME>"`, optionally followed by `, consent = "<what the group does>"` or
/// `, precondition = <fn>`, and ends with `;`. It is the fixture `<fixture>`, labelled `<LABEL>` (declared in
/// `test_harness.rs`), switched off by `<NAME>` set to `0`. With `consent` its setup also fails the test unless
/// `<NAME>_CONSENT` is exactly `1`. With `precondition` it fails the test with the `Err` of `<fn>(OPT_OUT)`, which names
/// what the host lacks and the opt-out (except in the child `PINNED_CHILD` marks, which cannot opt out). Without either,
/// a host that lacks what the group needs fails the test with whatever it produces.
///
/// The module `<fixture>` holds `enabled()`, for code that picks what to run by the group (`Ok` unless `<NAME>` is `0`),
/// `OPT_OUT`, the words a failure message uses to say how to turn the group off, and `ENTRY`, the group's row in
/// `GROUPS`.
macro_rules! test_groups {
    (@setup $fixture:ident, $env:literal, consent = $what:literal) => {
        require_consent($env, $fixture::OPT_OUT, $what, |name| std::env::var(name).ok())
    };
    (@setup $fixture:ident, $env:literal, precondition = $check:path) => {
        require_enabled($env, |name| std::env::var(name).ok())
            .and_then(|()| $check($fixture::OPT_OUT))
            .map(|()| Group)
    };
    (@setup $fixture:ident, $env:literal) => {
        require_enabled($env, |name| std::env::var(name).ok()).map(|()| Group)
    };
    (@group $label:ident, $fixture:ident, $env:literal $(, $kind:ident = $arg:tt)?) => {
        pub(crate) mod $fixture {
            /// How to turn the group off.
            #[allow(dead_code, reason = "a group whose failures do not name it, or a binary with no test in it, leaves it unused")]
            pub(crate) const OPT_OUT: &str = concat!("set ", $env, "=0 to turn the group off");

            #[allow(dead_code, reason = "a test binary that includes only `shared.rs` has no use for the table")]
            pub(crate) const ENTRY: super::GroupEntry = super::GroupEntry {
                env: $env,
                fixture: stringify!($fixture),
            };

            #[allow(dead_code, reason = "a group's tests may not use enabled()")]
            pub(crate) fn enabled() -> Result<(), String> {
                super::require_enabled($env, |name| std::env::var(name).ok())
            }
        }

        // Process scope: skuld lets a fixture depend only on one of the same or wider scope, and process-scoped
        // fixtures (`qemu_sidecar`) depend on groups.
        #[skuld::fixture(scope = process, requires = [$fixture::enabled], labels = [crate::test_harness::$label])]
        pub(crate) fn $fixture() -> Result<Group, String> {
            test_groups!(@setup $fixture, $env $(, $kind = $arg)?)
        }
    };
    ($($label:ident => $fixture:ident, env = $env:literal $(, $kind:ident = $arg:tt)?;)*) => {
        $(test_groups!(@group $label, $fixture, $env $(, $kind = $arg)?);)*

        /// This file's test groups.
        #[allow(dead_code, reason = "a test binary that includes only `shared.rs` has no use for the table")]
        pub(crate) const GROUPS: &[&GroupEntry] = &[$(&$fixture::ENTRY),*];
    };
}

test_groups! {
    VM => vm_group,
        env = "DEVVM_TEST_VM",
        consent = "boots QEMU under the host's hypervisor and downloads the pinned QEMU build";
    // Builds a Windows guest from an ISO (about 15 minutes) and boots it. It is on unless `DEVVM_TEST_WINDOWS_GUEST=0`,
    // and then fails the tests naming the ISO variable where that is not set. A non-evaluation edition devvm has no
    // generic key for also needs `DEVVM_WINDOWS_PRODUCT_KEY`, and an ISO with several images `DEVVM_WINDOWS_EDITION`. The tests also need the `vm` group's QEMU, so they ask for that
    // group's consent.
    WINDOWS_GUEST => windows_guest, env = "DEVVM_TEST_WINDOWS_GUEST", precondition = host_has_a_windows_iso;
    // Windows only uses it: the test attaches a virtual disk with diskpart, which needs an elevated token.
    EXFAT_VOLUME => exfat_volume,
        env = "DEVVM_TEST_EXFAT_VOLUME",
        consent = "attaches a virtual disk to the host with diskpart and formats it exFAT";
    // macOS only uses it: the tests attach an HFS+ disk image with hdiutil, mounted in a temporary directory.
    DISK_IMAGE => disk_image,
        env = "DEVVM_TEST_DISK_IMAGE",
        consent = "attaches a disk image to the host with hdiutil";
    PYYAML => pyyaml, env = "DEVVM_TEST_PYYAML";
    OPENSSH_SFTP => openssh_sftp, env = "DEVVM_TEST_OPENSSH_SFTP";
    NTFS_NAMES => ntfs_names, env = "DEVVM_TEST_NTFS_NAMES";
    // Only Windows can lack the right to make a symlink (Developer Mode or an elevated token); every OS declares the
    // group.
    SYMLINKS => symlinks, env = "DEVVM_TEST_SYMLINKS";
    // The base directory of the VM tests' per-process roots (not of their shared cache): `C:\Users` where on, the
    // temporary directory where off. Picked in `test_support/roots.rs::base_dir`, which the lib and `devvm-cli`'s
    // `vm_cli` both include.
    UNICODE_BASE => unicode_base, env = "DEVVM_TEST_UNICODE_BASE";
    // Boots macOS VMs under Virtualization.framework, which only an Apple-silicon Mac on macOS 27 or later has; the
    // tests install macOS from the restore image `DEVVM_MACOS_IPSW` names. CI turns it off: hosted Mac runners cannot
    // nest VMs.
    VZ => vz_group,
        env = "DEVVM_TEST_VZ",
        consent = "boots macOS VMs under Virtualization.framework, each adding a lease to the host's DHCP lease file";
}

/// Names the macOS 27 restore image (IPSW) the `vz_group` group's tests install from.
#[allow(dead_code, reason = "only the binaries with macOS VM tests read it")]
pub(crate) const MACOS_IPSW_VAR: &str = "DEVVM_MACOS_IPSW";

/// Name the macOS 26 and 15 restore images the `vz_group` group's test of those releases installs from.
#[allow(dead_code, reason = "only the binaries with macOS VM tests read them")]
pub(crate) const MACOS_26_IPSW_VAR: &str = "DEVVM_MACOS_26_IPSW";
#[allow(dead_code, reason = "only the binaries with macOS VM tests read them")]
pub(crate) const MACOS_15_IPSW_VAR: &str = "DEVVM_MACOS_15_IPSW";

/// Names a bundle with macOS 27 installed (`disk.img`, `aux.img`, `hw.json`), as the helper's install leaves it, which
/// the `vz_group` group's tests of devvm clone as their layer.
#[allow(dead_code, reason = "only the binaries with macOS VM tests read it")]
pub(crate) const MACOS_BUNDLE_VAR: &str = "DEVVM_MACOS_BUNDLE";

/// Names the Windows installer ISO the `windows_guest` group's tests build their base from.
pub(crate) const WINDOWS_ISO_VAR: &str = "DEVVM_WINDOWS_ISO";

/// Gives the product key to install that ISO's edition with, when it is not an evaluation edition and devvm has no
/// generic key for it. Unset otherwise.
pub(crate) const WINDOWS_PRODUCT_KEY_VAR: &str = "DEVVM_WINDOWS_PRODUCT_KEY";

/// Names the image of that ISO to build from, as a recipe's `edition` does. Unset when the ISO has one image.
pub(crate) const WINDOWS_EDITION_VAR: &str = "DEVVM_WINDOWS_EDITION";

pub(crate) fn windows_product_key() -> Result<Option<String>, String> {
    optional_text(WINDOWS_PRODUCT_KEY_VAR)
}

pub(crate) fn windows_edition() -> Result<Option<String>, String> {
    optional_text(WINDOWS_EDITION_VAR)
}

/// The text of the variable `name` without the space around it; `None` when it is not set, empty or only space.
fn optional_text(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty())),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not UTF-8")),
    }
}

fn host_has_a_windows_iso(opt_out: &str) -> Result<(), String> {
    match std::env::var_os(WINDOWS_ISO_VAR) {
        None => Err(format!(
            "the group needs {WINDOWS_ISO_VAR} to name a Windows installer ISO to build the guest from; {opt_out}"
        )),
        Some(iso) if !std::path::Path::new(&iso).is_file() => Err(format!(
            "{WINDOWS_ISO_VAR} names {}, which is not a file; {opt_out}",
            std::path::Path::new(&iso).display()
        )),
        Some(_) => Ok(()),
    }
}
