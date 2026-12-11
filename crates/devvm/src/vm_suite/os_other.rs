//! What the tests ask the OS about a process they did not write. This host has no accelerator devvm uses, so the VM tests
//! fail before they ask; these answers only keep the suite compiling.

use std::process::ExitStatus;

pub enum Watch {}

impl Watch {
    pub fn new(_pid: u32) -> std::io::Result<Watch> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    pub fn exit_status(&self) -> ExitStatus {
        match *self {}
    }
}
