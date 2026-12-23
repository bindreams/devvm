//! Reaching a running guest: instance keys, `ssh_config` entries and the embedded SSH client.

pub(crate) mod boot_log;
pub(crate) mod exec;
pub(crate) mod failure;
#[cfg(test)]
#[path = "access/heap_tests.rs"]
pub(crate) mod heap_tests;
pub(crate) mod keys;
pub(crate) mod paths;
pub(crate) mod runtime;
pub(crate) mod session;
pub(crate) mod sftp;
pub(crate) mod ssh_config;

pub(crate) use exec::{CommandLine, ExecChannel, ExecEnd};
pub(crate) use failure::{RequestError, WaitError};
pub(crate) use session::{
    Attempts, BootWait, Deadline, Keepalive, PasswordTarget, SshSession, SshTarget, VmExit, WatchEnd, humanly,
    is_not_started, is_vm_exited, is_worth_another_try, vm_exited,
};
