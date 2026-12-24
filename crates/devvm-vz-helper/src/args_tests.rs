use std::path::PathBuf;

use clap::Parser;

use crate::args::{Args, Disk, Install, Mode, Run};

const BASE: [&str; 13] = [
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
    "--ending",
    "/vms/one/ending.json",
];

fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(BASE.iter().chain(extra))
}

fn run(extra: &[&str]) -> Run {
    match parse(&[&["run"], extra].concat()).unwrap().mode {
        Mode::Run(run) => run,
        mode => panic!("{mode:?}"),
    }
}

#[skuld::test]
fn a_run_names_its_machine_its_relay_and_its_extra_disks_in_order() {
    let args = parse(&[
        "run",
        "--disk",
        "/vms/seed.img,ro",
        "--disk",
        "/vms/staging.img",
        "--relay",
    ])
    .unwrap();
    assert_eq!(args.control, PathBuf::from("/run/vm/control.sock"));
    assert_eq!(args.ending, PathBuf::from("/vms/one/ending.json"));
    assert_eq!(args.vm.bundle, PathBuf::from("/vms/one"));
    assert_eq!(args.vm.cpus, 4);
    assert_eq!(args.vm.memory_bytes(), 8192 << 20);
    assert_eq!(args.vm.serial_log, PathBuf::from("/vms/one/serial.log"));
    let Mode::Run(Run { disks, relay }) = args.mode else {
        panic!("{:?}", args.mode)
    };
    assert_eq!(
        disks,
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
    assert!(relay);
}

#[skuld::test]
fn a_run_without_flags_has_no_relay_and_no_extra_disks() {
    let Run { disks, relay } = run(&[]);
    assert!(disks.is_empty());
    assert!(!relay);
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
        assert_eq!(
            run(&["--disk", arg]).disks,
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
    let args = parse(&["install", "--ipsw", "/cache/macos.ipsw"]).unwrap();
    let Mode::Install(Install { ipsw }) = args.mode else {
        panic!("{:?}", args.mode)
    };
    assert_eq!(ipsw, PathBuf::from("/cache/macos.ipsw"));
}

#[skuld::test]
fn each_mode_refuses_the_flags_of_the_other() {
    let cases: [&[&str]; 4] = [
        &["install", "--ipsw", "/cache/macos.ipsw", "--relay"],
        &["install", "--ipsw", "/cache/macos.ipsw", "--disk", "/vms/seed.img"],
        &["run", "--ipsw", "/cache/macos.ipsw"],
        &["install"],
    ];
    for extra in cases {
        assert!(parse(extra).is_err(), "{extra:?}");
    }
}

#[skuld::test]
fn a_mode_is_required() {
    assert!(parse(&[]).is_err());
}

#[skuld::test]
fn zero_cpus_or_memory_and_a_missing_argument_are_refused() {
    let mut zero_cpus = BASE;
    zero_cpus[6] = "0";
    assert!(Args::try_parse_from(zero_cpus.iter().chain(&["run"])).is_err());
    let mut zero_memory = BASE;
    zero_memory[8] = "0";
    assert!(Args::try_parse_from(zero_memory.iter().chain(&["run"])).is_err());
    assert!(Args::try_parse_from(BASE[..11].iter().chain(&["run"])).is_err());
}

#[skuld::test]
fn memory_whose_bytes_overflow_is_refused() {
    let largest = (u64::MAX >> 20).to_string();
    let mut fits = BASE;
    fits[8] = &largest;
    assert_eq!(
        Args::try_parse_from(fits.iter().chain(&["run"]))
            .unwrap()
            .vm
            .memory_bytes(),
        (u64::MAX >> 20) << 20
    );
    let too_large = (u64::MAX >> 20) + 1;
    let too_large = too_large.to_string();
    let mut overflows = BASE;
    overflows[8] = &too_large;
    assert!(Args::try_parse_from(overflows.iter().chain(&["run"])).is_err());
}
