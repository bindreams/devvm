//! The VZ backend as the VZ suite and its helper processes build it.

use std::path::Path;
use std::sync::Arc;

use crate::backend::vz::backend::VzBackend;
use crate::backend::vz::install::LazyHelper;
use crate::backend::vz::storage::{DISK, VzStorage};
use crate::backend::{DeviceProfile, DiskBus, Endpoint, MachineSpec, NetModel, SerialPort, Video};
use crate::contain::Lifetime;
use crate::host::{self, Accel};
use crate::instance::record::InstanceId;
use crate::progress::Progress;
use crate::test_support::fixtures::{TO_THE_END, stderr_progress};
use crate::test_support::qemu::helper_at;
use crate::{Arch, Network};

/// A VZ backend that runs the helper at `helper`, keeps its control sockets in `run` and tells `progress`.
pub fn backend_over(helper: &Path, run: &Path, progress: Arc<dyn Progress>) -> VzBackend {
    backend_with(helper_at(helper), run, progress)
}

/// [`backend_over`] with the helper `helper` resolves.
pub fn backend_with(helper: Arc<LazyHelper>, run: &Path, progress: Arc<dyn Progress>) -> VzBackend {
    VzBackend::new(
        helper,
        Arc::new(VzStorage::new(host::current())),
        host::current(),
        Ok(run.to_path_buf()),
        progress,
    )
}

/// A spec for a macOS machine in `dir`, with SSH relayed to the guest.
pub fn spec_in(dir: &Path, id: InstanceId, lifetime: Lifetime) -> MachineSpec {
    MachineSpec {
        id,
        dir: dir.to_path_buf(),
        arch: Arch::Arm64,
        accel: Accel::Hvf,
        cpus: 2,
        memory: 4 << 30,
        network: Network::Nat,
        disk: dir.join(DISK),
        media: Vec::new(),
        profile: DeviceProfile {
            disk: DiskBus::Virtio,
            net: NetModel::Virtio,
            video: Video::None,
            serial: SerialPort::Uart,
            no_reboot: false,
        },
        firmware: None,
        forwards: vec![Endpoint::Normal],
        serial_log: dir.join("serial.log"),
        lifetime,
    }
}

/// Helper `vz-launcher <helper> <instance dir> <instance id> <run dir>`: launches an `OutlivesOwner` [`spec_in`]
/// machine, resumes and releases it, prints its record and exits, leaving the machine running. The disk was made by
/// the test.
pub(crate) fn vz_launcher(args: &[String]) {
    use crate::backend::Backend;
    let backend = backend_over(Path::new(&args[0]), Path::new(&args[3]), stderr_progress());
    let id = args[2].parse().expect("the instance id");
    let spec = spec_in(Path::new(&args[1]), id, Lifetime::OutlivesOwner);
    let mut machine = backend.launch(&spec).expect("the machine should launch");
    machine.resume().expect("the machine should resume");
    machine.release().expect("the machine should release");
    println!("{}", serde_json::to_string(&machine.record()).unwrap());
}

/// Helper `vz-instance <stop|start> <name>`: does that to the instance with the engine that the environment names, as a
/// `devvm` command does. A failure is printed, and the exit code is then 1.
pub(crate) fn vz_instance(args: &[String]) {
    let transport = crate::store::fetch::HttpTransport::new().expect("an HTTP client");
    let engine = crate::engine::Engine::from_env_stderr(Arc::new(transport)).expect("an engine");
    let instance = engine.instance(&args[1]).expect("the instance");
    let ended = match args[0].as_str() {
        "stop" => instance.stop(&TO_THE_END),
        "start" => instance.start(),
        other => panic!("no such command: {other}"),
    };
    if let Err(error) = ended {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
