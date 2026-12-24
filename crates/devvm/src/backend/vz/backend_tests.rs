//! What a VZ launch refuses before it starts anything, and the helper's command line.

use std::ffi::OsString;
use std::path::PathBuf;

use super::{Mode, check_vz_spec, helper_args};
use crate::backend::fake::fake_spec;
use crate::backend::{Endpoint, Firmware, MachineSpec, Media, MediaFormat, MediaKind, SerialPort, Video};
use crate::contain::Lifetime;
use crate::{Arch, ErrorKind, Network};

fn spec() -> MachineSpec {
    let mut spec = fake_spec(
        PathBuf::from("/inst/disk.img"),
        PathBuf::from("/inst/serial.log"),
        Lifetime::OutlivesOwner,
    );
    spec.arch = Arch::Arm64;
    spec.cpus = 4;
    spec.memory = 8192 << 20;
    spec.forwards = vec![Endpoint::Normal];
    spec.media = vec![Media {
        path: PathBuf::from("/inst/seed.img"),
        kind: MediaKind::Disk,
        boot_index: None,
        readonly: true,
        format: MediaFormat::Raw,
    }];
    spec
}

#[skuld::test]
fn a_spec_the_helper_can_run_passes() {
    check_vz_spec(&spec()).unwrap();
}

/// A change to [`spec`].
type Change = fn(&mut MachineSpec);

#[skuld::test]
fn what_the_helper_cannot_run_is_not_supported_naming_it() {
    let cases: [(&str, Change, &str); 8] = [
        ("amd64", |spec| spec.arch = Arch::Amd64, "arm64"),
        ("network none", |spec| spec.network = Network::None, "issues/251"),
        (
            "an elevated endpoint",
            |spec| spec.forwards.push(Endpoint::Elevated),
            "sudo",
        ),
        (
            "firmware",
            |spec| {
                spec.firmware = Some(Firmware {
                    code: PathBuf::from("/code.fd"),
                    vars: None,
                })
            },
            "firmware",
        ),
        ("a CD", |spec| spec.media[0].kind = MediaKind::Cdrom, "/inst/seed.img"),
        (
            "a qcow2 disk",
            |spec| spec.media[0].format = MediaFormat::Qcow2,
            "/inst/seed.img",
        ),
        ("VGA", |spec| spec.profile.video = Video::Vga, "VGA"),
        (
            "a virtio-serial log",
            |spec| spec.profile.serial = SerialPort::Virtio,
            "virtio-serial",
        ),
    ];
    for (what, change, says) in cases {
        let mut spec = spec();
        change(&mut spec);

        let error = check_vz_spec(&spec).expect_err(what);

        assert_eq!(error.kind(), ErrorKind::NotSupported, "{what}: {error}");
        assert!(error.message().contains(says), "{what}: {error}");
    }
}

#[skuld::test]
fn network_none_names_its_issue_as_the_recipe_documentation_does() {
    let mut spec = spec();
    spec.network = Network::None;

    let error = check_vz_spec(&spec).unwrap_err();

    assert_eq!(
        error.message(),
        "macOS guests do not support network: none yet (https://github.com/bindreams/devvm/issues/251)"
    );
}

#[skuld::test]
fn the_helper_runs_the_instance_directory_as_its_bundle_with_the_specs_resources_and_disks() {
    let mut spec = spec();
    spec.media.push(Media {
        path: PathBuf::from("/inst/scratch.img"),
        kind: MediaKind::Disk,
        boot_index: None,
        readonly: false,
        format: MediaFormat::Raw,
    });

    let args = helper_args(
        &spec,
        &Mode::Run { provision: None },
        &PathBuf::from("/run/0123456789abcdef.sock"),
    )
    .unwrap();

    let expected: Vec<OsString> = [
        "--control",
        "/run/0123456789abcdef.sock",
        "--bundle",
        "/inst",
        "--cpus",
        "4",
        "--memory",
        "8192",
        "--serial-log",
        "/inst/serial.log",
        "--ending",
        "/inst/vz-ending.json",
        "run",
        "--relay",
        "--disk",
        "/inst/seed.img,ro",
        "--disk",
        "/inst/scratch.img",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(args, expected);
}

#[skuld::test]
fn a_machine_without_forwards_runs_no_relay() {
    let mut spec = spec();
    spec.forwards.clear();

    let args = helper_args(&spec, &Mode::Run { provision: None }, &PathBuf::from("/run/x.sock")).unwrap();

    assert!(!args.contains(&OsString::from("--relay")), "{args:?}");
}

#[skuld::test]
fn an_install_runs_the_helper_in_install_mode_from_the_restore_image() {
    let mut spec = spec();
    spec.forwards.clear();
    spec.media.clear();

    let args = helper_args(
        &spec,
        &Mode::Install {
            ipsw: PathBuf::from("/downloads/restore.ipsw"),
        },
        &PathBuf::from("/run/x.sock"),
    )
    .unwrap();

    let expected: Vec<OsString> = [
        "--control",
        "/run/x.sock",
        "--bundle",
        "/inst",
        "--cpus",
        "4",
        "--memory",
        "8192",
        "--serial-log",
        "/inst/serial.log",
        "--ending",
        "/inst/vz-ending.json",
        "install",
        "--ipsw",
        "/downloads/restore.ipsw",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(args, expected);
}
