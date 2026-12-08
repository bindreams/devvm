use std::path::PathBuf;

use clap::Parser;

use crate::args::{Args, Disk};

const BASE: [&str; 11] = [
    "devvm-vz-helper",
    "--control",
    "/run/vm/control.sock",
    "--bundle",
    "/vms/one",
    "--cpus",
    "4",
    "--memory",
    "8192",
    "--serial-log",
    "/vms/one/serial.log",
];

fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(BASE.iter().chain(extra))
}

#[skuld::test]
fn a_launch_names_its_machine_and_its_extra_disks_in_order() {
    let args = parse(&["--disk", "/vms/seed.img,ro", "--disk", "/vms/staging.img", "--relay"]).unwrap();
    assert_eq!(args.control, PathBuf::from("/run/vm/control.sock"));
    assert_eq!(args.bundle, PathBuf::from("/vms/one"));
    assert_eq!(args.cpus, 4);
    assert_eq!(args.memory_bytes(), 8192 << 20);
    assert_eq!(args.serial_log, PathBuf::from("/vms/one/serial.log"));
    assert_eq!(
        args.disks,
        [
            Disk {
                path: PathBuf::from("/vms/seed.img"),
                read_only: true
            },
            Disk {
                path: PathBuf::from("/vms/staging.img"),
                read_only: false
            },
        ]
    );
    assert!(args.relay);
    assert_eq!(args.install, None);
}

#[skuld::test]
fn only_a_trailing_ro_makes_a_disk_read_only() {
    let cases = [
        ("/v/a.img,ro", "/v/a.img", true),
        ("/v/a,b.img", "/v/a,b.img", false),
        ("/v/a.img,rw", "/v/a.img,rw", false),
        ("/v/a,ro.img", "/v/a,ro.img", false),
    ];
    for (arg, path, read_only) in cases {
        let args = parse(&["--disk", arg]).unwrap();
        assert_eq!(
            args.disks,
            [Disk {
                path: PathBuf::from(path),
                read_only
            }],
            "{arg}"
        );
    }
}

#[skuld::test]
fn an_install_names_its_restore_image() {
    let args = parse(&["--install", "/cache/macos.ipsw"]).unwrap();
    assert_eq!(args.install, Some(PathBuf::from("/cache/macos.ipsw")));
    assert!(!args.relay);
}

#[skuld::test]
fn zero_cpus_or_memory_and_a_missing_argument_are_refused() {
    let mut zero_cpus = BASE;
    zero_cpus[6] = "0";
    assert!(Args::try_parse_from(zero_cpus).is_err());
    let mut zero_memory = BASE;
    zero_memory[8] = "0";
    assert!(Args::try_parse_from(zero_memory).is_err());
    assert!(Args::try_parse_from(&BASE[..9]).is_err());
}

#[skuld::test]
fn memory_whose_bytes_overflow_is_refused() {
    let largest = (u64::MAX >> 20).to_string();
    let mut fits = BASE;
    fits[8] = &largest;
    assert_eq!(
        Args::try_parse_from(fits).unwrap().memory_bytes(),
        (u64::MAX >> 20) << 20
    );
    let too_large = (u64::MAX >> 20) + 1;
    let too_large = too_large.to_string();
    let mut overflows = BASE;
    overflows[8] = &too_large;
    assert!(Args::try_parse_from(overflows).is_err());
}
