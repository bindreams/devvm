//! Every host but an Apple-silicon Mac: Virtualization.framework runs macOS guests there only.

use std::process::ExitCode;

pub fn main() -> ExitCode {
    eprintln!("devvm-vz-helper runs on Apple-silicon Macs only");
    ExitCode::from(2)
}
