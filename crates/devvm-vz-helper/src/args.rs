//! The helper's command line. One process runs one VM, whose bundle is a directory devvm owns.

use std::path::PathBuf;
use std::str::FromStr;

#[cfg(test)]
#[path = "args_tests.rs"]
mod args_tests;

#[derive(Debug, clap::Parser)]
#[command(name = "devvm-vz-helper", about = "Runs one macOS VM for devvm", version)]
pub struct Args {
    /// The Unix socket to listen on for devvm's requests.
    #[arg(long)]
    pub control: PathBuf,
    /// The file the helper writes its last event to, which must not exist.
    #[arg(long)]
    pub ending: PathBuf,
    #[command(flatten)]
    pub vm: Vm,
    #[command(subcommand)]
    pub mode: Mode,
}

/// The VM, in either mode.
#[derive(Debug, clap::Args)]
pub struct Vm {
    /// The VM's directory: `disk.img`, `aux.img`, `hw.json` and `machine-id.bin`.
    #[arg(long)]
    pub bundle: PathBuf,
    /// The VM's CPU count.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus: u32,
    /// Memory in MiB.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=MAX_MEMORY_MIB))]
    pub memory: u64,
    /// The file the VM's serial port writes to.
    #[arg(long)]
    pub serial_log: PathBuf,
}

#[derive(Debug, clap::Subcommand)]
pub enum Mode {
    /// Installs macOS into the bundle.
    Install(Install),
    /// Runs the bundle's VM.
    Run(Run),
}

#[derive(Debug, clap::Args)]
pub struct Install {
    /// The restore image to install from.
    #[arg(long)]
    pub ipsw: PathBuf,
}

#[derive(Debug, clap::Args)]
pub struct Run {
    /// An extra virtio disk attached at boot, after the bundle's; `<path>,ro` attaches it read-only.
    #[arg(long = "disk")]
    pub disks: Vec<Disk>,
    /// Relays a loopback port to the guest's SSH port.
    #[arg(long)]
    pub relay: bool,
}

/// The most MiB whose bytes a `u64` holds.
const MAX_MEMORY_MIB: u64 = u64::MAX >> 20;

impl Vm {
    pub fn memory_bytes(&self) -> u64 {
        debug_assert!(self.memory <= MAX_MEMORY_MIB);
        self.memory << 20
    }
}

/// An extra disk: a raw image attached as a virtio block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    pub path: PathBuf,
    pub read_only: bool,
}

impl FromStr for Disk {
    type Err = std::convert::Infallible;

    fn from_str(text: &str) -> Result<Disk, Self::Err> {
        Ok(match text.strip_suffix(",ro") {
            Some(path) => Disk {
                path: PathBuf::from(path),
                read_only: true,
            },
            None => Disk {
                path: PathBuf::from(text),
                read_only: false,
            },
        })
    }
}
