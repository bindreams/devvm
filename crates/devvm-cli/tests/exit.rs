//! The exit contract, through the real binary and the real entry point.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Barrier};

use devvm::exit::{ExitStatus, ExitWidth};
use devvm::host_exit_width;
use devvm::progress::NullProgress;
use devvm::recipe::hash::LayerKey;
use devvm::store::fetch::{Artifact, Fetcher, Response, Resume, Transport};
use devvm::store::layers::{BuildRequest, Built, LayerStore, SystemClock};
use devvm::{Dirs, Error, ErrorKind, Result, Sha256};
use devvm_cli::Deps;
use serde_json::Value;

#[path = "support/error_line.rs"]
mod error_line;
use error_line::one_error_line;
#[path = "support/unicode.rs"]
mod unicode;
use unicode::UNICODE_DIR;
#[path = "support/isolate.rs"]
mod isolate;
use isolate::isolate;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "exit/macos_guest.rs"]
mod macos_guest;

const HELPER_VAR: &str = "DEVVM_CLI_TEST_HELPER";

fn main() {
    if let Some(name) = std::env::var_os(HELPER_VAR) {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let code = match name.to_str() {
            Some("panic-on-worker") => panic_on_workers(&args, 1),
            Some("panic-on-two-workers") => panic_on_workers(&args, 2),
            Some("panic-in-builder") => panic_in_builder(&args),
            Some("panic-on-drop") => panic_on_drop(&args),
            Some("fault-in-dispatch") => fault_in_dispatch(&args),
            Some("fixed-result") => fixed_result(&args),
            other => panic!("unknown helper {other:?}"),
        };
        std::process::exit(code);
    }
    skuld::run_all();
}

// Helpers =============================================================================================================

/// A transport whose `get` waits until `parties` threads are inside it, then panics.
struct PanickingTransport(Arc<Barrier>);

impl Transport for PanickingTransport {
    fn get(&self, _url: &str, _resume: Option<Resume>) -> Result<Response> {
        self.0.wait();
        panic!("injected transport fault");
    }
}

/// Runs the real entry point with an action that fetches through the real `Fetcher` on `parties` worker threads.
/// `args[0]` is the downloads directory; the rest are the CLI arguments.
fn panic_on_workers(args: &[String], parties: usize) -> i32 {
    let downloads = PathBuf::from(&args[0]);
    let cli_args: Vec<OsString> = args[1..].iter().map(OsString::from).collect();
    let deps = Deps {
        transport: Arc::new(PanickingTransport(Arc::new(Barrier::new(parties)))),
    };
    devvm_cli::main_entry_with(ExitWidth::LowByte, cli_args, deps, &|deps, _command, _verbose| {
        let workers: Vec<_> = (0..parties)
            .map(|i| {
                let fetcher = Fetcher::new(downloads.clone(), deps.transport.clone(), Arc::new(NullProgress));
                let artifact = Artifact {
                    url: format!("https://example.test/{i}"),
                    hash: Sha256::from_bytes([i as u8; 32]).into(),
                };
                std::thread::spawn(move || fetcher.fetch(&artifact))
            })
            .collect();
        for worker in workers {
            // The panic hook ends the process; reaching here would mean it did not.
            let _ = worker.join();
        }
        Err(Error::new(
            ErrorKind::Internal,
            "the panic hook did not end the process",
        ))
    })
}

/// Runs the real entry point with an action that panics inside a layer builder. `args[0]` is the home directory
/// whose layer store is used; the rest are the CLI arguments.
fn panic_in_builder(args: &[String]) -> i32 {
    let dirs = Dirs::under(Path::new(&args[0]));
    let cli_args: Vec<OsString> = args[1..].iter().map(OsString::from).collect();
    devvm_cli::main_entry_with(ExitWidth::LowByte, cli_args, Deps::real(), &|_, _, _| {
        let store = LayerStore::open(&dirs, Arc::new(SystemClock), Arc::new(NullProgress))?;
        store.build(&request(), None, |staging| {
            std::fs::write(staging.dir.path().join("half"), b"x").unwrap();
            panic!("injected builder fault");
        })?;
        Ok(ExitStatus::Code(0))
    })
}

/// A transport whose drop panics on another thread and waits for it, as the drop of a client that joins a runtime
/// thread can.
struct PanicOnDrop;

impl Transport for PanicOnDrop {
    fn get(&self, _url: &str, _resume: Option<Resume>) -> Result<Response> {
        unreachable!("the action never fetches")
    }
}

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        let _ = std::thread::spawn(|| panic!("injected drop fault")).join();
    }
}

/// Runs the real entry point with dependencies whose drop panics. `args` are the CLI arguments.
fn panic_on_drop(args: &[String]) -> i32 {
    let cli_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let deps = Deps {
        transport: Arc::new(PanicOnDrop),
    };
    devvm_cli::main_entry_with(ExitWidth::LowByte, cli_args, deps, &|_, _, _| Ok(ExitStatus::Code(0)))
}

/// Runs the real entry point, `dispatch` included, with a transport that panics when the engine fetches through it.
/// `args` are the CLI arguments.
fn fault_in_dispatch(args: &[String]) -> i32 {
    let cli_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let deps = Deps {
        transport: Arc::new(PanickingTransport(Arc::new(Barrier::new(1)))),
    };
    devvm_cli::main_entry(ExitWidth::LowByte, cli_args, deps)
}

/// Runs the real entry point with an action that ends as `args[0]` says. The rest are the CLI arguments.
fn fixed_result(args: &[String]) -> i32 {
    let cli_args: Vec<OsString> = args[1..].iter().map(OsString::from).collect();
    let result = match args[0].as_str() {
        "guest-125" => Ok(ExitStatus::Code(125)),
        // What `Vm::run_to` returns when the host's stdout is closed while the command runs.
        "output-closed" => Err(Error::io(
            ErrorKind::Io,
            "writing the guest command's output failed, so the guest command was stopped",
            std::io::ErrorKind::BrokenPipe.into(),
        )),
        other => panic!("unknown result {other:?}"),
    };
    // The width `main` uses: under `LowByte` a guest's 125 exits as 1; the status file still says 125.
    devvm_cli::main_entry_with(host_exit_width(), cli_args, Deps::real(), &|_, _, _| result.clone())
}

fn request() -> BuildRequest {
    BuildRequest {
        key: layer_key(),
        source_label: "test source".to_owned(),
    }
}

fn layer_key() -> LayerKey {
    LayerKey::from_bytes([7; 16])
}

fn temp() -> skuld::TempDir {
    let dir = skuld::TempDir::new().unwrap();
    std::fs::create_dir(dir.join(UNICODE_DIR)).unwrap();
    dir
}

fn devvm(cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_devvm"));
    command.current_dir(cwd).args(args).env_remove("DEVVM_STATUS_FILE");
    isolate(&mut command, &cwd.join(UNICODE_DIR));
    for (key, value) in env {
        command.env(key, value);
    }
    command.stdin(Stdio::null()).output().unwrap()
}

fn status(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

// Tests ===============================================================================================================

#[skuld::test]
fn a_bad_flag_exits_125_with_one_error_line_and_a_status_file() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let output = devvm(
        &dir,
        &["--status-file", file.to_str().unwrap(), "build", "--bogus"],
        &[],
    );
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "usage");
    assert!(
        line.contains("--bogus") && line.contains("(see 'devvm --help')"),
        "{line}"
    );
    assert_eq!(status(&file)["devvm"]["kind"], "usage");
}

#[skuld::test]
fn a_missing_recipe_file_exits_125_with_one_error_line_and_a_status_file() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let output = devvm(
        &dir,
        &["--status-file", file.to_str().unwrap(), "build", "nothere.devvm.yaml"],
        &[],
    );
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "not-found");
    assert!(line.contains("nothere.devvm.yaml"), "{line}");
    let report = status(&file);
    assert_eq!(report["devvm"]["kind"], "not-found");
    assert!(
        report["devvm"]["message"]
            .as_str()
            .unwrap()
            .contains("nothere.devvm.yaml")
    );
}

/// Configures a QEMU of empty files for a command that [`isolate`] points at `home`: a build is refused where devvm has
/// no QEMU to run, and devvm publishes none for some of the hosts the tests run on.
fn configure_qemu(home: &Path) {
    let qemu = home.join("qemu");
    let exe = std::env::consts::EXE_SUFFIX;
    let tools = ["qemu-img", "qemu-system-x86_64", "qemu-system-aarch64"].map(|tool| format!("bin/{tool}{exe}"));
    let firmware = ["x86_64-code", "i386-vars", "aarch64-code", "arm-vars"].map(|name| format!("share/edk2-{name}.fd"));
    for dir in ["bin", "share"] {
        std::fs::create_dir_all(qemu.join(dir)).unwrap();
    }
    for file in tools.iter().chain(&firmware) {
        std::fs::write(qemu.join(file), b"").unwrap();
    }
    let config = home.join("config").join("devvm");
    std::fs::create_dir_all(&config).unwrap();
    let bin = serde_json::to_string(qemu.join("bin").to_str().unwrap()).unwrap();
    std::fs::write(config.join("config.yaml"), format!("qemu:\n  path: {bin}\n")).unwrap();
}

/// Runs `devvm <args>` in `cwd` on the roots below `home`, through the real entry point with a transport that panics when
/// anything is fetched.
fn devvm_that_cannot_fetch(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(HELPER_VAR, "fault-in-dispatch")
        .env_remove("DEVVM_STATUS_FILE")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null());
    isolate(&mut command, home);
    command.output().unwrap()
}

/// `up` and `run` of `reference` with `--network none`.
fn commands_with_no_network(reference: &str) -> [Vec<&str>; 2] {
    [
        vec!["up", reference, "--name", "box", "--network", "none"],
        vec!["run", reference, "--network", "none", "--", "true"],
    ]
}

/// A guest that can do without a network is not refused one: the command goes on to fetch it.
#[skuld::test]
fn up_and_run_of_a_linux_guest_with_no_network_go_on_to_the_download() {
    let dir = temp();
    let home = dir.join(UNICODE_DIR);
    configure_qemu(&home);
    for args in commands_with_no_network("ubuntu-24.04") {
        let output = devvm_that_cannot_fetch(&home, &home, &args);
        let line = one_error_line(&output, "panic");
        assert!(line.contains("injected transport fault"), "{args:?}: {line}");
    }
}

#[skuld::test]
fn a_fault_injected_through_deps_reaches_the_engines_fetch() {
    let dir = temp();
    let home = dir.join(UNICODE_DIR);
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("r.devvm.yaml"),
        "from: ubuntu-24.04\nsteps:\n  - run: 'true'\n",
    )
    .unwrap();
    configure_qemu(&home);
    let output = devvm_that_cannot_fetch(&home, &project, &["build", "r.devvm.yaml"]);
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "panic");
    assert!(line.contains("injected transport fault"), "{line}");
}

#[skuld::test]
fn a_guest_that_exits_125_yields_a_guest_status_file() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "fixed-result")
        .args(["guest-125", "--status-file", file.to_str().unwrap(), "ls"])
        .output()
        .unwrap();
    let expected = match host_exit_width() {
        ExitWidth::Full32 => 125,
        ExitWidth::LowByte => 1,
    };
    assert_eq!(output.status.code(), Some(expected));
    assert_eq!(status(&file)["guest"]["code"], 125);
    assert!(status(&file).get("devvm").is_none());
}

#[skuld::test]
fn a_closed_output_exits_125_with_an_io_status_file_and_one_line() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "fixed-result")
        .args(["output-closed", "--status-file", file.to_str().unwrap(), "ls"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "io");
    assert!(line.contains("the guest command was stopped"), "{line}");
    let report = status(&file);
    assert_eq!(report["devvm"]["kind"], "io");
    assert!(report.get("guest").is_none());
}

#[skuld::test]
fn a_panic_on_a_worker_thread_exits_125_with_one_error_line_and_a_status_file() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let downloads = dir.join(UNICODE_DIR).join("downloads");
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "panic-on-worker")
        .args([
            downloads.to_str().unwrap(),
            "--status-file",
            file.to_str().unwrap(),
            "build",
            "ubuntu-24.04",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "panic");
    assert!(line.contains("injected transport fault"), "{line}");
    let report = status(&file);
    assert_eq!(report["devvm"]["kind"], "panic");
    assert!(
        report["devvm"]["message"]
            .as_str()
            .unwrap()
            .contains("injected transport fault")
    );
}

#[skuld::test]
fn simultaneous_panics_print_one_line() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("status.json");
    let downloads = dir.join(UNICODE_DIR).join("downloads");
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "panic-on-two-workers")
        .args([
            downloads.to_str().unwrap(),
            "--status-file",
            file.to_str().unwrap(),
            "build",
            "ubuntu-24.04",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    one_error_line(&output, "panic");
    assert_eq!(status(&file)["devvm"]["kind"], "panic");
}

#[skuld::test]
fn status_file_env_var_is_used_without_the_flag() {
    let dir = temp();
    let file = dir.join(UNICODE_DIR).join("from-env.json");
    let output = devvm(&dir, &["build", "--bogus"], &[("DEVVM_STATUS_FILE", &file)]);
    assert_eq!(output.status.code(), Some(125));
    assert_eq!(status(&file)["devvm"]["kind"], "usage");
}

#[skuld::test]
fn help_and_version_exit_0_without_error_lines() {
    let dir = temp();
    for flag in ["--help", "--version"] {
        let output = devvm(&dir, &[flag], &[]);
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert!(!output.stdout.is_empty(), "{flag}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("devvm-error"),
            "{flag}"
        );
    }
}

/// A successful `--help` or `--version` is no command's outcome: it writes no status file, and a status file that
/// could not be written does not fail it.
#[skuld::test]
fn help_and_version_write_no_status_file() {
    let dir = temp();
    let status_dir = dir.join("status");
    std::fs::create_dir(&status_dir).unwrap();
    let file = status_dir.join("status.json");
    let unwritable = dir.join("no such dir").join("status.json");
    for flag in ["--help", "--version"] {
        let output = devvm(&dir, &["--status-file", file.to_str().unwrap(), flag], &[]);
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert_eq!(std::fs::read_dir(&status_dir).unwrap().count(), 0, "{flag}");

        let output = devvm(&dir, &["--status-file", unwritable.to_str().unwrap(), flag], &[]);
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert!(
            output.stderr.is_empty(),
            "{flag}: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[skuld::test]
fn help_whose_output_is_lost_exits_125_with_an_io_line() {
    let dir = temp();
    // The only reader is gone before the child starts, so its first write fails.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = Command::new(env!("CARGO_BIN_EXE_devvm"));
    command
        .current_dir(&dir)
        .arg("--help")
        .env_remove("DEVVM_STATUS_FILE")
        .stdout(writer);
    isolate(&mut command, &dir.join(UNICODE_DIR));
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(125));
    one_error_line(&output, "io");
}

#[skuld::test]
fn an_unwritable_status_file_still_exits_125_with_one_line() {
    let dir = temp();
    let file = dir.join("no such dir").join("status.json");
    let output = devvm(
        &dir,
        &["--status-file", file.to_str().unwrap(), "build", "--bogus"],
        &[],
    );
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "status-file");
    assert!(line.contains("original: usage:"), "{line}");
}

/// Under the CLI the panic hook ends the process without unwinding, so a builder's staging directory is not removed
/// by its destructor; the next build of the key sweeps it.
#[skuld::test]
fn a_builder_panic_leaves_its_staging_dir_for_the_next_build_to_sweep() {
    let dir = temp();
    let home = dir.join(UNICODE_DIR);
    let file = home.join("status.json");
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "panic-in-builder")
        .args([
            home.to_str().unwrap(),
            "--status-file",
            file.to_str().unwrap(),
            "build",
            "ubuntu-24.04",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "panic");
    assert!(line.contains("injected builder fault"), "{line}");

    let dirs = Dirs::under(&home);
    let key_dir = dirs.layers().join(layer_key().to_string());
    let staging = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".staging-"))
            .count()
    };
    assert_eq!(staging(&key_dir), 1, "the hook exits without running destructors");

    let store = LayerStore::open(&dirs, Arc::new(SystemClock), Arc::new(NullProgress)).unwrap();
    store.build(&request(), None, |_| Ok(Built::default())).unwrap();
    assert_eq!(staging(&key_dir), 0, "the next build sweeps what the dead one left");
}

/// The drop of the dependencies runs before the panic hook's lock is taken: a panic in it must still reach the hook,
/// whichever way the command line ends.
fn assert_panic_in_drop_exits_125(cli_args: &[&str]) {
    let output = Command::new(std::env::current_exe().unwrap())
        .env(HELPER_VAR, "panic-on-drop")
        .args(cli_args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let line = one_error_line(&output, "panic");
    assert!(line.contains("injected drop fault"), "{line}");
}

#[skuld::test]
fn a_panic_in_the_drop_of_the_dependencies_after_a_command_exits_125() {
    assert_panic_in_drop_exits_125(&["build", "ubuntu-24.04"]);
}

#[skuld::test]
fn a_panic_in_the_drop_of_the_dependencies_after_help_exits_125() {
    assert_panic_in_drop_exits_125(&["--help"]);
}

#[skuld::test]
fn a_panic_in_the_drop_of_the_dependencies_after_a_usage_error_exits_125() {
    assert_panic_in_drop_exits_125(&["build", "--bogus"]);
}
