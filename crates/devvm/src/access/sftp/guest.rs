//! The guest side of a copy, as [`super::copy`] drives it: each step is asked of the guest's SFTP server through
//! [`super::remote::Remote`] on the runtime and waited for here.

use std::path::{Path, PathBuf};

use super::Sftp;
use super::copy::{ChangeDirModeOutcome, CopySide, MakeDirOutcome, Receives, slash_on_non_dir};
use super::local::HostSide;
use super::plan::{self, Item, Kind, Mode, ModeChange, Present};
use super::remote::Reading;
use crate::guest::GuestOs;
use crate::{Error, ErrorKind, Result};

/// The guest end of a copy.
pub(super) struct GuestSide<'a> {
    pub(super) sftp: &'a Sftp,
    pub(super) guest: &'a dyn GuestOs,
    /// Whether the source tree is told what each of its links leads to: only a host that makes the two kinds of link
    /// differently uses it, and asking for it can fail where the copy would not.
    pub(super) link_kinds: bool,
}

impl GuestSide<'_> {
    /// Streams the guest file `from` into `file`, the new host file `temp`, which becomes `to`.
    pub(super) fn download(
        &self,
        from: &str,
        file: std::fs::File,
        temp: &Path,
        to: &str,
        moved: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let (from, temp) = (from.to_owned(), temp.to_owned());
        self.sftp.call_counting(
            &format!("copying the guest file {} to {}", self.sftp.remote.shown(&from), to),
            moved,
            move |remote, bytes| remote.download(from, file, temp, bytes),
        )
    }

    fn reading(&self) -> Reading {
        Reading {
            link_kinds: self.link_kinds,
            permission_bits: self.guest.keeps_permission_bits(),
        }
    }
}

impl CopySide for GuestSide<'_> {
    type Path = String;

    const NAME: &'static str = "guest";
    const AS_DESTINATION: &'static str = "the guest";
    const SOURCE_TIMES: &'static str = "1970 to 2038";

    fn show(&self, path: &String) -> String {
        self.sftp.remote.shown(path)
    }

    fn join(&self, base: &String, name: &str) -> String {
        plan::join(base, name)
    }

    /// `None` for `/`, `.` and a path that ends in `..`, whose names do not tell what holds it.
    fn parent(&self, path: &String) -> Option<String> {
        plan::base_name(path).filter(|name| !matches!(*name, "." | ".."))?;
        Some(plan::parent_of(path))
    }

    fn file_name(&self, path: &String) -> Result<String> {
        plan::base_name(path).map(str::to_owned).ok_or_else(|| {
            Error::new(
                ErrorKind::Usage,
                format!("the guest path {} has no file name to copy", self.show(path)),
            )
        })
    }

    fn chain(&self, path: &String) -> Vec<(Option<String>, String)> {
        plan::chain(path)
    }

    fn file_name_problem(&self, name: &str) -> Option<String> {
        self.guest.file_name_problem(name)
    }

    fn inspect(&self, path: &String, follow: bool) -> Result<Kind> {
        let inspect = |path: &String| {
            self.sftp
                .call(&format!("inspecting the guest path {}", self.show(path)), {
                    let path = path.clone();
                    let reading = self.reading();
                    move |remote| remote.inspect(path, follow, reading)
                })
        };
        if let Some(kind) = inspect(path)? {
            return Ok(kind);
        }
        // A server answers `file/` as it does a missing path, though it is there: the `/` is what it cannot take.
        let bare = path.trim_end_matches('/').to_owned();
        if follow && !bare.is_empty() && bare != *path && inspect(&bare)?.is_some_and(|kind| !kind.is_dir()) {
            return Err(slash_on_non_dir(Self::NAME, &self.show(path)));
        }
        Err(Error::new(
            ErrorKind::NotFound,
            format!("the guest source {} does not exist", self.show(path)),
        ))
    }

    fn walk(&self, dir: &String) -> Result<Vec<Item>> {
        self.sftp
            .call(&format!("listing the guest directory {}", self.show(dir)), {
                let dir = dir.clone();
                let reading = self.reading();
                move |remote| remote.walk(dir, reading)
            })
    }

    fn present(&self, path: &String, follow: bool) -> Result<Present> {
        self.sftp
            .call(&format!("inspecting the guest path {}", self.show(path)), {
                let path = path.clone();
                move |remote| remote.present(path, follow)
            })
    }

    fn names(&self, dir: &String) -> Result<Option<Vec<String>>> {
        self.sftp
            .call(&format!("listing the guest directory {}", self.show(dir)), {
                let dir = dir.clone();
                move |remote| remote.names(dir)
            })
    }

    /// A guest that keeps no permission bits is sent none, and makes the directory as it makes one by default.
    fn make_dir(&self, dir: &String, mode: Option<Mode>) -> Result<MakeDirOutcome> {
        let mode = mode.filter(|_| self.guest.keeps_permission_bits()).map(Mode::bits);
        self.sftp
            .call(&format!("creating the guest directory {}", self.show(dir)), {
                let dir = dir.clone();
                move |remote| remote.mkdir(dir, mode)
            })
    }

    fn change_dir_mode(&self, dir: &String, change: ModeChange) -> Result<ChangeDirModeOutcome> {
        if !self.guest.keeps_permission_bits() {
            return Ok(ChangeDirModeOutcome::NoBits);
        }
        self.sftp.call(
            &format!("setting the mode of the guest directory {}", self.show(dir)),
            {
                let dir = dir.clone();
                move |remote| remote.change_dir_mode(dir, change)
            },
        )
    }

    fn remove_link(&self, path: &String) -> Result<()> {
        self.sftp
            .call(&format!("replacing the guest symlink {}", self.show(path)), {
                let path = path.clone();
                move |remote| remote.remove_link(path)
            })
    }

    fn put_link(&self, text: &str, _to_dir: bool, path: &String, what: &str) -> Result<()> {
        self.sftp
            .call(&format!("copying {what} to the guest path {}", self.show(path)), {
                let (text, path, what) = (text.to_owned(), path.clone(), what.to_owned());
                move |remote| remote.put_link(text, path, what)
            })
    }

    fn set_dir_time(&self, path: &String, seconds: u32) -> Result<()> {
        self.sftp.call(
            &format!("setting the time of the guest directory {}", self.show(path)),
            {
                let path = path.clone();
                move |remote| remote.set_dir_time(path, seconds)
            },
        )
    }

    fn remove_dir(&self, path: &String) -> Result<()> {
        self.sftp
            .call(&format!("removing the guest directory {}", self.show(path)), {
                let path = path.clone();
                move |remote| remote.remove_dir(path)
            })
    }

    fn probe_links(&self, dir: &String) -> Result<Option<String>> {
        self.sftp.call(
            &format!("testing symlinks in the guest directory {}", self.show(dir)),
            {
                let dir = dir.clone();
                move |remote| remote.probe_links(dir)
            },
        )
    }
}

impl Receives<HostSide<'_>> for GuestSide<'_> {
    fn put_file(
        &self,
        source: &HostSide<'_>,
        from: &PathBuf,
        mode: Mode,
        mtime: Option<u32>,
        to: &String,
        moved: &mut dyn FnMut(u64),
    ) -> Result<()> {
        // A guest that keeps no permission bits is sent 0644, or 0755 for an executable file.
        let mode = if self.guest.keeps_permission_bits() {
            mode
        } else {
            Mode::fixed_file(mode.is_executable())
        }
        .bits();
        self.sftp.call_counting(
            &format!("copying {} to the guest path {}", source.show(from), self.show(to)),
            moved,
            {
                let (from, to) = (from.clone(), to.clone());
                move |remote, bytes| remote.put_file(from, to, mode, mtime, bytes)
            },
        )
    }

    fn describe(&self, from: &str, to: &str) -> String {
        format!("copying {from} to the guest ({to})")
    }
}
