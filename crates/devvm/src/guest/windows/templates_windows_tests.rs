//! The answer file's commands in the real `cmd.exe`, which Setup runs them with; a Windows host has it.

use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use super::specialize_marker;
use crate::backend::{SerialPort, VIRTIO_SERIAL_PORT};

/// Ends the command when the test does, including on a failed assertion: its retry loop has no end of its own.
struct KillsOnDrop(Child);

impl Drop for KillsOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The arm64 specialize marker is written again until the port takes it, and the command ends with status 0 then.
/// The port's name is replaced by a file in a directory that does not exist yet, which `cmd` cannot open. Its wait
/// between tries (`ping`) is a `ping.cmd` first on the PATH that says so on stderr, which the command does not
/// redirect: the test creates the directory only once the command has failed and gone on to wait, so a command that
/// ended instead of retrying is seen as that. The wait first switches the code page and says a line that is not UTF-8,
/// as `cmd` does on a console with an OEM code page: stderr is read as bytes.
#[skuld::test]
fn the_arm64_specialize_command_retries_while_the_port_is_missing_and_ends_once_it_is_written() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("ping.cmd"),
        b"@chcp 850 >nul\r\n@echo \x82 1>&2\r\n@echo waited 1>&2\r\n",
    )
    .unwrap();
    let port = dir.path().join("ports").join("port");

    let xml = specialize_marker(SerialPort::Virtio);
    let command = quick_xml::escape::unescape(&xml).unwrap();
    let device = format!(r"\\.\Global\{VIRTIO_SERIAL_PORT}");
    assert!(command.contains(&device), "{command}");
    let command = command.replace(&device, &port.display().to_string());
    let arguments = command.strip_prefix("cmd.exe ").unwrap();

    let caller = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&caller))).unwrap();
    // A console of its own: its `chcp` must not change the console the tests and the terminal share.
    let mut child = Command::new("cmd.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .raw_arg(arguments)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map(KillsOnDrop)
        .unwrap();
    let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
    // A failed redirect names its error on stderr first. End of file is the command ending without a retry.
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = stderr.read_until(b'\n', &mut line).unwrap();
        assert_ne!(read, 0, "the command ended with the port missing: {command}");
        if line.trim_ascii() == b"waited" {
            break;
        }
    }

    std::fs::create_dir(port.parent().unwrap()).unwrap();
    std::io::copy(&mut stderr, &mut std::io::sink()).unwrap();
    let status = child.0.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{command}");
    let written = std::fs::read(&port).unwrap();
    assert_eq!(written, b"\r\nDEVVM-PROGRESS=specialize\r\n");
}
