//! `devvm-vz-helper`: one macOS VM under Apple's Virtualization.framework, driven by devvm over a control socket. The VM
//! lives in this process; the process ends when the VM does. It logs with [`devvm_vz_helper::log!`].

#![deny(clippy::print_stderr)]

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "macos.rs"]
mod platform;

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[path = "unsupported.rs"]
mod platform;

fn main() -> std::process::ExitCode {
    platform::main()
}
