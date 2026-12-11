//! Virtualization.framework: macOS guests, each in a `devvm-vz-helper` process driven over a control socket.

pub(crate) mod control;
pub(crate) mod install;
pub(crate) mod storage;
