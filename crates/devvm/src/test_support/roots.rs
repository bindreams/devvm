//! Where the VM tests keep their files: the XDG roots below a directory named `UNICODE_DIR`, so each
//! path devvm builds in these tests carries it.
//!
//! The lib declares this file as a module of `test_support`, and `devvm-cli/tests/vm_cli.rs` includes it by `#[path]`,
//! so there is one base picker. The including module names `UNICODE_DIR` and the crate root names `test_groups` and
//! `Dirs`.
//!
//! A process's own directories are in a new directory in `C:\Users` where the `unicode_base` group is on (the literal
//! location of a user's directories; a hosted runner is elevated and can make it), and in the temporary directory where
//! it is off. What outlives a process, the cache every process shares ([`shared_cache`]) and the socket directories
//! ([`socket_dir`]), is beside the user's own devvm cache either way: a temporary directory is swept by age (Storage
//! Sense, systemd-tmpfiles), which deletes an old directory's contents while a process uses them.

#![allow(dead_code, reason = "each including test binary uses part of it")]

use std::path::{Path, PathBuf};

use super::UNICODE_DIR;
use crate::Dirs;
use crate::test_groups::unicode_base;

/// The directory a process's own roots go below where `unicode_base` is on.
pub(crate) const USERS: &str = r"C:\Users";

/// The name of the cache directory every test process shares, in a directory named `UNICODE_DIR`.
const SHARED_CACHE: &str = "devvm-test-cache";

/// Where the directory that holds a process's own directories is made: `C:\Users` where `unicode_base` is on, else the
/// temporary directory. Errors where the group is on on a non-Windows host: `C:\Users` there is a relative path.
pub(crate) fn base_dir() -> Result<PathBuf, String> {
    match unicode_base::enabled() {
        Ok(()) if cfg!(windows) => Ok(PathBuf::from(USERS)),
        Ok(()) => Err(format!(
            r"the base is C:\Users, which only Windows has; {}",
            unicode_base::OPT_OUT
        )),
        Err(_) => Ok(std::env::temp_dir()),
    }
}

/// The cache directory every test process shares (`XDG_CACHE_HOME` of [`XdgRoots`]), not made:
/// `<UNICODE_DIR>/devvm-test-cache` in the directory that holds the user's own devvm cache (`XDG_CACHE_HOME`, else
/// `<home>/.cache`), whatever `unicode_base` is; beside that cache, never in it. The QEMU build and the Ubuntu image are
/// fetched into it once per machine. Errors where the user's cache cannot be located.
pub(crate) fn shared_cache() -> Result<PathBuf, String> {
    let user =
        Dirs::from_env().map_err(|e| format!("cannot locate the user's cache for the tests' shared one: {e}"))?;
    let parent = user
        .cache
        .parent()
        .expect("devvm's cache is the `devvm` directory of a parent");
    Ok(parent.join(UNICODE_DIR).join(SHARED_CACHE))
}

/// Shorter fallbacks for [`socket_dir`], each with a space and non-ASCII characters like `UNICODE_DIR`: the first also
/// has a character outside the Basic Multilingual Plane (a UTF-16 surrogate pair).
const SHORT_SOCKET_DIRS: [&str; 2] = ["\u{e9} \u{4e16}\u{1f600}", "\u{e9} \u{4e16}"];

/// Whether a socket path in the deepest layout a test makes below `dir` is within `path_max` bytes. The literals are
/// the names a test draws: `r` and 6 hex (`scratch_name` in `test_support/qemu.rs`), the `devvm` directory an engine
/// makes in it, and 16 hex and `.sock` (`QmpEndpoint::drawn`). One predicate for the lib and `vm_cli.rs`, so both pick
/// the same directory when they pass the same `path_max`.
pub(crate) fn fits(dir: &Path, path_max: usize) -> bool {
    let deepest = dir.join("r000000").join("devvm").join("0000000000000000.sock");
    deepest.as_os_str().as_encoded_bytes().len() <= path_max
}

/// The directory control sockets go in during tests, not made: the first that [`fits`] `path_max` of the directory
/// [`shared_cache`] is in (`<UNICODE_DIR>`) and the shorter [`SHORT_SOCKET_DIRS`] beside it (a long home path).
/// Never the directory holding the user's devvm cache itself, whose `devvm` a runtime directory would then be. The
/// roots' own directories are too long for a socket path, so a runtime directory is this one. Errors where the user's
/// cache cannot be located, or where none fits (naming the directory they would be in, and XDG_CACHE_HOME).
pub(crate) fn socket_dir(path_max: usize) -> Result<PathBuf, String> {
    let cache = shared_cache()?;
    let unicode = cache.parent().expect("the shared cache is in a directory");
    let beside = unicode.parent().expect("the shared cache's directory is in one");
    std::iter::once(unicode.to_path_buf())
        .chain(SHORT_SOCKET_DIRS.iter().map(|short| beside.join(short)))
        .find(|dir| fits(dir, path_max))
        .ok_or_else(|| {
            format!(
                "{} ({} bytes) is too long for the tests' control sockets, whose paths are at most {path_max} bytes; \
                 set XDG_CACHE_HOME to a shorter directory",
                beside.display(),
                beside.as_os_str().len()
            )
        })
}

/// Whether `path` has a space and a character outside ASCII.
pub(crate) fn has_space_and_non_ascii(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.contains(' ') && !path.is_ascii()
}

/// A process's XDG directories: `config`, `data` and `state` are below `top`, and removed with it when this is dropped;
/// `cache` is [`shared_cache`], which every process shares and nothing removes, so the QEMU build and the Ubuntu image
/// are fetched once per machine.
pub(crate) struct XdgRoots {
    _held: skuld::TempDir,
    /// `<UNICODE_DIR>` in a new directory in [`base_dir`]; new, so a sweep by age does not empty it as it could an old
    /// one found in the base.
    pub top: PathBuf,
    /// The environment variables that name the roots: the four `XDG_*_HOME` ones, and `XDG_RUNTIME_DIR` when `new` was
    /// given a runtime directory.
    pub vars: Vec<(String, PathBuf)>,
}

impl XdgRoots {
    /// Makes the roots. `run` is `XDG_RUNTIME_DIR`: a short directory, because a control socket path is limited;
    /// `None` leaves it unnamed. A directory in [`base_dir`] that cannot be made is an error naming it and how to turn
    /// the group off; a shared cache that cannot be made is an error naming it and what locates it.
    pub(crate) fn new(run: Option<&Path>) -> Result<XdgRoots, String> {
        let base = base_dir()?;
        let make = |dir: &Path| {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot make {}: {e}; {}", dir.display(), unicode_base::OPT_OUT))
        };
        let held = skuld::TempDir::new_in(&base).map_err(|e| {
            format!(
                "cannot make a run directory in {}: {e}; {}",
                base.display(),
                unicode_base::OPT_OUT
            )
        })?;
        let top = held.path().join(UNICODE_DIR);
        make(&top)?;
        let own: Vec<(String, PathBuf)> = ["config", "data", "state"]
            .iter()
            .map(|name| (format!("XDG_{}_HOME", name.to_uppercase()), top.join(name)))
            .collect();
        for (_, dir) in &own {
            make(dir)?;
        }
        let cache = shared_cache()?;
        std::fs::create_dir_all(&cache).map_err(|e| {
            format!(
                "cannot make the tests' shared cache {}: {e}; it is beside devvm's cache, in XDG_CACHE_HOME, else \
                 <home>/.cache",
                cache.display()
            )
        })?;
        let vars = own
            .into_iter()
            .chain([("XDG_CACHE_HOME".to_owned(), cache)])
            .chain(run.map(|run| ("XDG_RUNTIME_DIR".to_owned(), run.to_path_buf())))
            .collect();
        Ok(XdgRoots { top, _held: held, vars })
    }

    /// The root `XDG_<name>_HOME` names (`name` in upper case), or `XDG_RUNTIME_DIR`.
    pub(crate) fn var(&self, name: &str) -> Option<&Path> {
        self.vars
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, dir)| dir.as_path())
    }
}
