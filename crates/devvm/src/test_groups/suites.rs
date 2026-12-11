//! The VM suites: the parts each suite runs, which test groups each part turns off, and which labels it selects. The
//! helper `suite-env` prints them, for `.github/scripts/run-vm-suite.ps1`.

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Parser, ValueEnum};

use super::{
    GroupEntry, acp_1252, consent_var, disk_image, exfat_volume, hvf, ntfs_names, openssh_sftp, pyyaml, shared,
    unicode_base, vm_group, vz_group, windows_guest,
};
use crate::test_harness::{ACP_1252, VM, WINDOWS_GUEST};

/// A VM suite, as CI's `vm` and `vm-windows` jobs run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Suite {
    /// The tests that boot a Linux guest or QEMU alone, and the library's `acp_1252` tests.
    Vm,
    /// The tests that build and boot a Windows guest.
    WindowsGuest,
}

/// One of a suite's test binaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Part {
    /// The library's tests.
    Lib,
    /// `devvm-cli`'s `vm_cli`, which runs the real `devvm` executable.
    Cli,
}

impl Part {
    /// The arguments of `cargo test` that select the part's test binary.
    fn cargo_args(self) -> &'static [&'static str] {
        match self {
            Part::Lib => &["-p", "devvm", "--lib"],
            Part::Cli => &["-p", "devvm-cli", "--test", "vm_cli"],
        }
    }
}

impl Suite {
    /// The groups `part` of the suite turns off besides [`NOT_IN_VM_SUITES`]; every other group is on.
    fn groups_off(self, part: Part) -> &'static [&'static GroupEntry] {
        match (self, part) {
            (Suite::Vm, Part::Lib) => &[&windows_guest::ENTRY],
            (Suite::Vm, Part::Cli) => &[&windows_guest::ENTRY, &acp_1252::ENTRY],
            (Suite::WindowsGuest, Part::Lib | Part::Cli) => &[&acp_1252::ENTRY, &unicode_base::ENTRY],
        }
    }

    /// The labels `part` of the suite selects its tests by.
    fn labels(self, part: Part) -> &'static [skuld::Label] {
        match (self, part) {
            (Suite::Vm, Part::Lib) => &[VM, ACP_1252],
            (Suite::Vm, Part::Cli) => &[VM],
            (Suite::WindowsGuest, Part::Lib | Part::Cli) => &[WINDOWS_GUEST],
        }
    }
}

/// The groups no VM suite runs.
const NOT_IN_VM_SUITES: &[&GroupEntry] = &[
    &exfat_volume::ENTRY,
    &pyyaml::ENTRY,
    &openssh_sftp::ENTRY,
    &ntfs_names::ENTRY,
    &disk_image::ENTRY,
    &vz_group::ENTRY,
    &hvf::ENTRY,
];

/// The consent groups the VM suites consent to: the one whose machines they boot. A consent group added later stays
/// without consent until it is named here, so its tests fail and say so instead of touching the host unasked.
const CONSENTED: &[&GroupEntry] = &[&vm_group::ENTRY];

/// Every group of the lib.
fn all_groups() -> impl Iterator<Item = &'static GroupEntry> {
    shared::GROUPS.iter().chain(super::GROUPS).copied()
}

/// The environment `part` of `suite` runs in: every group's switch, the consent of each [`CONSENTED`] group that is on,
/// and `SKULD_LABELS`. A group in `off` is off too, for a host that cannot run it; its tests are then ignored.
fn suite_env(suite: Suite, part: Part, off: &[&GroupEntry]) -> Vec<(String, String)> {
    let is_on = |group: &GroupEntry| {
        ![NOT_IN_VM_SUITES, suite.groups_off(part), off]
            .iter()
            .any(|list| list.contains(&group))
    };
    let mut env: Vec<(String, String)> = all_groups()
        .map(|group| (group.env.to_owned(), if is_on(group) { "1" } else { "0" }.to_owned()))
        .collect();
    env.extend(
        CONSENTED
            .iter()
            .filter(|group| is_on(group))
            .map(|group| (consent_var(group.env), "1".to_owned())),
    );
    let labels: Vec<&str> = suite.labels(part).iter().map(skuld::Label::name).collect();
    env.push(("SKULD_LABELS".to_owned(), labels.join(" | ")));
    env
}

/// The arguments of `suite-env`.
#[derive(Parser)]
#[command(name = "suite-env")]
struct Args {
    suite: Suite,
    /// The one part to print; every part of the suite when left out.
    #[arg(long)]
    part: Option<Part>,
    /// A group (by its fixture's name) to turn off.
    #[arg(long, value_parser = group_by_fixture())]
    off: Vec<&'static GroupEntry>,
}

fn group_by_fixture() -> impl TypedValueParser<Value = &'static GroupEntry> {
    PossibleValuesParser::new(all_groups().map(|group| group.fixture)).map(|name| {
        all_groups()
            .find(|group| group.fixture == name)
            .expect("the parser accepts only the fixtures of the groups")
    })
}

/// Helper `suite-env`, for `<suite> [--part <part>] [--off <fixture>]...`: for each part, in order, prints
/// `part <name> <cargo test arguments>`, then the `<NAME>=<VALUE>` lines of [`suite_env`].
pub(crate) fn suite_env_helper(args: &[String]) {
    let args = Args::parse_from(std::iter::once("suite-env").chain(args.iter().map(String::as_str)));
    let parts = args
        .part
        .map_or_else(|| Part::value_variants().to_vec(), |part| vec![part]);
    for part in parts {
        let name = part.to_possible_value().expect("no part is skipped");
        println!("part {} {}", name.get_name(), part.cargo_args().join(" "));
        for (name, value) in suite_env(args.suite, part, &args.off) {
            println!("{name}={value}");
        }
    }
}
