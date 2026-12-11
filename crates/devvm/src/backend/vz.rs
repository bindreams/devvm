//! Virtualization.framework: macOS guests, each in a `devvm-vz-helper` process driven over a control socket.

mod checks;
pub(crate) mod control;
pub(crate) mod install;
pub(crate) mod storage;
