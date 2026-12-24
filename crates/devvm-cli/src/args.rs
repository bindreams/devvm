//! The command line: every 0.1.0 command and its flags.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use devvm::{Arch, Network, StopOptions, StopWait};

#[cfg(test)]
#[path = "args_tests.rs"]
mod args_tests;

#[derive(Parser)]
#[command(name = "devvm", version, about = "Disposable virtual machines for tests")]
pub(crate) struct Cli {
    /// Write a JSON description of how the command ended to this file (also: DEVVM_STATUS_FILE).
    #[arg(long, global = true, value_name = "PATH", env = "DEVVM_STATUS_FILE")]
    pub(crate) status_file: Option<PathBuf>,

    /// Also show step output and debug notes (also: DEVVM_VERBOSE).
    #[arg(short, long, global = true)]
    pub(crate) verbose: bool,

    #[command(subcommand)]
    pub(crate) command: Cmd,
}

/// How long `stop` waits, and what it does then.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct StopFlags {
    /// How long the guest may take to power off (`10s`, `2m30s`, or seconds as `1.5`) [default: 30s].
    ///
    /// The time starts once other devvm commands on the instance are done; waiting for them has no limit. Finding the VM
    /// and asking the guest, over SSH for a macOS guest, are part of it. 0 sends the request, which may take up to 20
    /// seconds, and does not wait for the guest; the next `start` does.
    #[arg(long, value_name = "DURATION", value_parser = parse_timeout, allow_hyphen_values = true)]
    pub(crate) timeout: Option<Duration>,
    /// Wait until the guest powers off, however long it takes.
    ///
    /// A request to shut down that cannot be sent (over SSH, for a macOS guest) is still given up on after 10 minutes.
    /// The guest is then waited for only if an earlier `stop` asked it.
    #[arg(long, conflicts_with = "timeout")]
    pub(crate) no_timeout: bool,
    /// Kill the VM when the time runs out, or when the guest cannot be asked to shut down and no earlier `stop` asked
    /// it. The exit code stays 124 when the time ran out.
    ///
    /// After a kill, macOS gets up to 30 seconds to end its own process for the VM of a macOS guest. The exit code is
    /// the same if it does not.
    #[arg(long, overrides_with = "no_kill")]
    pub(crate) kill: bool,
    /// Leave the VM running when the time runs out (the default).
    #[arg(long, overrides_with = "kill")]
    pub(crate) no_kill: bool,
}

impl StopFlags {
    pub(crate) fn options(&self) -> StopOptions {
        let default = StopOptions::default();
        StopOptions {
            wait: match self.timeout {
                _ if self.no_timeout => StopWait::Unbounded,
                Some(Duration::ZERO) => StopWait::NoWait,
                Some(timeout) => StopWait::Within(timeout),
                None => default.wait,
            },
            kill: self.kill,
        }
    }
}

/// A duration as `humantime` has it, or a bare number of seconds.
fn parse_timeout(raw: &str) -> Result<Duration, String> {
    let refused =
        |why: &dyn std::fmt::Display| format!("`{raw}` is not a duration (e.g. `10s`, `2m30s`, `1.5`): {why}");
    match raw.parse::<f64>() {
        Ok(seconds) => Duration::try_from_secs_f64(seconds).map_err(|e| refused(&e)),
        Err(_) => humantime::parse_duration(raw).map_err(|e| refused(&e)),
    }
}

/// What a new VM gets.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct VmFlags {
    /// Guest architecture: amd64 or arm64 (default: the host's). The other architecture runs under emulation.
    #[arg(long, value_parser = parse_arch)]
    pub arch: Option<Arch>,
    /// Number of CPUs (default: 2).
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Memory, for example 4GiB or 512MiB (default: 4GiB).
    #[arg(long, value_parser = parse_memory)]
    pub memory: Option<u64>,
    /// `nat` gives the guest internet access; `none` cuts it off.
    #[arg(long, value_parser = parse_network, default_value = "nat")]
    pub network: Network,
}

/// `run` and `ssh -- <command>` go through the guest's login shell.
macro_rules! login_help {
    () => {
        "The command runs through the guest account's login shell, so its startup files run first. They are the \
user's: one that redefines `cd` or `exec`, or sets `cdable_vars`, changes the command. devvm does not check."
    };
}

macro_rules! snapshot_help {
    () => {
        "`copy: { from: git-tracked }` copies the files git tracks as they are on disk. A project that changes during \
the copy can give a mixed copy. The names in it follow the rule of `devvm cp --help`."
    };
}

/// One side of a `cp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpSide {
    Local(PathBuf),
    Guest { instance: String, path: String },
}

/// The commands this build understands.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum Cmd {
    /// Boot a VM, run a command in it, destroy the VM; exits with the command's exit code.
    #[command(after_help = concat!(login_help!(), "\n\n", snapshot_help!()))]
    Run {
        /// A recipe file (`*.devvm.yaml`) or the name of an embedded base recipe.
        reference: String,
        #[command(flatten)]
        flags: VmFlags,
        /// Run as root (Linux, macOS) or with the administrator token (Windows).
        #[arg(long)]
        elevated: bool,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Start an instance that stays until `rm`.
    #[command(after_help = snapshot_help!())]
    Up {
        /// A recipe file (`*.devvm.yaml`) or the name of an embedded base recipe.
        reference: String,
        /// The instance's name: letters, digits and `-`.
        #[arg(long)]
        name: String,
        #[command(flatten)]
        flags: VmFlags,
    },
    /// Open a shell in an instance, or run one command (after `--`).
    #[command(after_help = login_help!())]
    Ssh {
        instance: String,
        /// Run as root (Linux, macOS) or with the administrator token (Windows). Needs a command.
        #[arg(long, requires = "argv")]
        elevated: bool,
        /// The command and its arguments, after `--`; none opens an interactive shell.
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Copy files or directories between the host and an instance.
    #[command(after_help = CP_HELP)]
    Cp {
        #[arg(value_parser = cp_side)]
        src: CpSide,
        #[arg(value_parser = cp_side)]
        dst: CpSide,
    },
    /// List the instances created from this directory.
    Ls {
        /// List the instances created from any directory.
        #[arg(long)]
        all: bool,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Shut an instance down; its disk is kept.
    ///
    /// Exits 0 once the guest has powered off. Exits 124 when it has not in time: without --kill the VM is left running,
    /// and a guest that is only slow still powers off. The next `start` waits for it to power off and boots it. Exits
    /// 124 too when the VM has ended in time and macOS's process for it has not; the next `start` waits for that process.
    /// Exits 125 when the VM of a macOS guest failed, once for each failure; the instance is then stopped, unless macOS's
    /// process for the VM remains.
    Stop {
        name: String,
        #[command(flatten)]
        flags: StopFlags,
    },
    /// Start a stopped instance.
    ///
    /// After a `stop` that did not see the guest power off, waits for that first, up to 10 minutes, then boots the guest.
    /// Exits 125 when the guest is still up by then, or at once when QEMU has stopped the VM.
    Start { name: String },
    /// Kill an instance and delete it.
    Rm { name: String },
    /// Build the image a recipe describes without starting it.
    #[command(after_help = snapshot_help!())]
    Build {
        /// A recipe file (`*.devvm.yaml`) or the name of an embedded base recipe.
        reference: String,
        #[arg(long, value_parser = parse_arch)]
        arch: Option<Arch>,
    },
    /// Check this host: accelerator, disk space, ssh, git, QEMU.
    Doctor,
}

const CP_HELP: &str = "\
A guest path is INSTANCE:PATH. A path of one letter, a colon and a slash (c:\\dir or c:/dir) is a local Windows drive \
path, as in scp. An instance named with one letter is still addressable as c:path: without a slash directly after \
the colon, `c:path` names the file `path` in the instance `c`.

Two names that differ only in case, or in a way such as composed and decomposed accents, are refused where the \
destination directory takes them for one. Where the destination path is within about 28 bytes of the path-length \
limit, devvm cannot test them and refuses the copy.

The copied trees must not hold names ending in a dot or a space, or Windows device names (`nul`, `con`). devvm does \
not check.

A file time outside 1970 to 2106 is not kept, and `cp` says so; for a file in the guest the range is 1970 to 2038, \
because SFTP version 3 carries 32 bits.

An interrupted copy can leave `.devvm-partial-*` files beside the destination.";

fn parse_arch(text: &str) -> Result<Arch, String> {
    match text {
        "amd64" => Ok(Arch::Amd64),
        "arm64" => Ok(Arch::Arm64),
        other => Err(format!("`{other}` is not an architecture (expected amd64 or arm64)")),
    }
}

fn parse_memory(text: &str) -> Result<u64, String> {
    bytesize::ByteSize::from_str(text)
        .map(|size| size.as_u64())
        .map_err(|e| format!("`{text}` is not a memory size such as 4GiB or 512MiB: {e}"))
}

fn parse_network(text: &str) -> Result<Network, String> {
    match text {
        "nat" => Ok(Network::Nat),
        "none" => Ok(Network::None),
        other => Err(format!("`{other}` is not a network mode (expected nat or none)")),
    }
}

fn cp_side(text: &str) -> Result<CpSide, std::convert::Infallible> {
    Ok(parse_cp_side(text))
}

/// Splits a `cp` argument into a local path or `INSTANCE:PATH`.
///
/// The rule is scp's. Text without a colon is a local path. A colon after a path separator belongs to the file name.
/// A single ASCII letter, a colon, and then a slash, a backslash or nothing is a local Windows drive path. Everything
/// else before the first colon names an instance.
pub fn parse_cp_side(text: &str) -> CpSide {
    let local = || CpSide::Local(PathBuf::from(text));
    let Some((head, rest)) = text.split_once(':') else {
        return local();
    };
    if head.is_empty() || head.contains(['/', '\\']) {
        return local();
    }
    let is_drive = head.len() == 1 && head.as_bytes()[0].is_ascii_alphabetic();
    if is_drive && (rest.is_empty() || rest.starts_with(['/', '\\'])) {
        return local();
    }
    CpSide::Guest {
        instance: head.to_owned(),
        path: rest.to_owned(),
    }
}
