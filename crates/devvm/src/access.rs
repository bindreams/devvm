//! Reaching a running guest: instance keys, `ssh_config` entries and the embedded SSH client.

pub(crate) mod exec;
#[cfg(test)]
#[path = "access/heap_tests.rs"]
pub(crate) mod heap_tests;
pub(crate) mod keys;
pub(crate) mod paths;
pub(crate) mod runtime;
pub(crate) mod session;
pub(crate) mod sftp;
pub(crate) mod ssh_config;

pub(crate) use exec::ExecEnd;
pub(crate) use session::{
    Attempts, BootBound, Keepalive, PasswordTarget, SshSession, SshTarget, VmExit, WatchEnd, bound_passed, humanly,
    is_bound_passed, is_not_started, is_refused, is_vm_exited, not_started, refused, vm_exited,
};
