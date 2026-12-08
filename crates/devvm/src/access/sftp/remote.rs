//! The guest side of a copy: what the guest's SFTP server is asked, step by step. Each step is one future that runs on
//! the runtime; [`super::Sftp`] drives them.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::{Config, RawSftpSession, SftpSession};
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags, Packet, StatusCode};
use tokio::io::AsyncWriteExt;

use super::copy::{ChangeDirModeOutcome, MakeDirOutcome, not_writable};
use super::plan::{Beyond, Item, Kind, Mode, ModeChange, Present, base_name, check_listing, join, parent_of};
use super::typed::Typed;
use super::{Failed, LSETSTAT, Moved, NO_REQUEST_LIMIT_SECS, POSIX_RENAME, local_error, partial_name, pump};
use crate::access::session::watched::Watched;
use crate::access::session::{Inner, Transport, Watch, not_started};
use crate::guest::GuestOs;
use crate::host::names::NameFolding;
use crate::{Error, ErrorKind, Result};

/// How a guest source is read.
#[derive(Clone, Copy)]
pub(super) struct Reading {
    /// Whether each symlink is asked what it leads to; without it that is not looked at, and every link is a file link.
    pub link_kinds: bool,
    /// Whether the guest keeps permission bits ([`crate::guest::GuestOs::keeps_permission_bits`]). Where it keeps none,
    /// what it shows says only whether a file is executable.
    pub permission_bits: bool,
}

/// What the guest side of a transfer holds. Cheap to clone; every remote step gets one.
#[derive(Clone)]
pub(super) struct Remote {
    pub(super) inner: Arc<Inner>,
    pub(super) session: Arc<SftpSession>,
    /// A second SFTP channel, for what the high-level session does not send: the `posix-rename@openssh.com` and
    /// `lsetstat@openssh.com` extensions and a `mkdir` with attributes.
    raw: Arc<RawSftpSession>,
    /// Whether the server offers `lsetstat@openssh.com`.
    lsetstat: bool,
    /// Where the streams of the two SFTP channels record their end. The SFTP library answers no request that is
    /// registered after it handled the end of its stream, so a step waits on this as well as on its reply.
    pub(super) channel_end: Arc<Transport>,
    /// The guest whose paths the messages are written in; without one, a path is named as the server is asked for it.
    guest: Option<Arc<dyn GuestOs>>,
    /// What the user typed for the guest path of the copy, which the messages name instead of its normalised form.
    typed: Arc<Typed>,
}

impl Remote {
    pub(super) async fn connect(inner: Arc<Inner>) -> Result<Remote> {
        let channel_end = Transport::new();
        let started = Remote::start(inner.clone(), channel_end.clone());
        tokio::select! {
            biased;
            remote = started => remote,
            reason = channel_end.ended() => Err(not_started(channel_failure(&inner, "starting the SFTP subsystem", &reason))),
        }
    }

    async fn start(inner: Arc<Inner>, channel_end: Arc<Transport>) -> Result<Remote> {
        let config = Config {
            request_timeout_secs: NO_REQUEST_LIMIT_SECS,
            ..Config::default()
        };
        let stream = |inner: Arc<Inner>| {
            let channel_end = channel_end.clone();
            async move {
                let channel = inner
                    .handle
                    .channel_open_session()
                    .await
                    .map_err(|e| inner.channel_not_opened("opening the SFTP subsystem", &e))?;
                channel
                    .request_subsystem(true, "sftp")
                    .await
                    .map_err(|_| inner.connection_ended("opening the SFTP subsystem"))?;
                Ok::<_, Error>(Watched::named(channel.into_stream(), channel_end, "SFTP channel"))
            }
        };
        let session = SftpSession::new_with_config(stream(inner.clone()).await?, config.clone())
            .await
            .map_err(|e| Remote::start_error(&inner, e))?;
        let raw = RawSftpSession::new_with_config(stream(inner.clone()).await?, config);
        let version = raw.init().await.map_err(|e| Remote::start_error(&inner, e))?;
        Ok(Remote {
            inner,
            session: Arc::new(session),
            raw: Arc::new(raw),
            lsetstat: version.extensions.contains_key(LSETSTAT),
            channel_end,
            guest: None,
            typed: Arc::new(Typed::none()),
        })
    }

    /// Runs the step `operation` as [`Inner::guarded`] does, ending it too when an SFTP channel of this session ends.
    pub(super) async fn guarded<T>(&self, awaiting: &str, operation: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            result = self.inner.guarded(awaiting, Watch::Transport, operation) => result,
            reason = self.channel_end.ended() => Err(channel_failure(&self.inner, awaiting, &reason)),
        }
    }

    /// This remote, naming guest paths in its messages as `guest` writes them rather than as the server is asked, and
    /// the copy's own guest path as `typed` has it.
    pub(super) fn speaking(mut self, guest: Arc<dyn GuestOs>, typed: Typed) -> Remote {
        self.guest = Some(guest);
        self.typed = Arc::new(typed);
        self
    }

    /// The guest path `path`, which is in the server's words, as the user writes it.
    pub(super) fn shown(&self, path: &str) -> String {
        match &self.guest {
            Some(guest) => self.typed.name(guest.user_path(path)),
            None => path.to_owned(),
        }
    }

    fn start_error(inner: &Inner, e: SftpError) -> Error {
        sftp_error(inner, "starting the SFTP subsystem", e)
    }

    fn error(&self, awaiting: &str, e: SftpError) -> Error {
        sftp_error(&self.inner, awaiting, e)
    }

    /// `e`, the guest's answer to a request that makes `path`, as an error of `awaiting`. A refusal says that the
    /// directory that holds `path` is not writable to the user, with the server's words, or the name of its status
    /// where it sent none.
    pub(super) fn create_error(&self, path: &str, awaiting: &str, e: SftpError) -> Error {
        match e {
            SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
                let said = match status.error_message.as_str() {
                    "" => status.status_code.to_string(),
                    said => said.to_owned(),
                };
                not_writable("guest", &self.shown(&parent_of(path)), &said).with_source(SftpError::Status(status))
            }
            other => self.error(awaiting, other),
        }
    }

    /// An `io::Error` out of a guest file read, write or close.
    fn guest_io(&self, awaiting: &str, e: std::io::Error) -> Error {
        match e.get_ref().and_then(|inner| inner.downcast_ref::<SftpError>()) {
            Some(remote) => self.error(awaiting, remote.clone()),
            None => Error::io(ErrorKind::Io, format!("{awaiting}: the guest side failed: {e}"), e),
        }
    }
}

/// `e`, a failure of the SFTP library, as an error of the operation `awaiting`. A status is what the guest said. Any
/// other failure is a lost connection only if the connection has ended; otherwise the SFTP channel or the server on it
/// failed and the connection lives, which is not the same to the caller.
fn sftp_error(inner: &Inner, awaiting: &str, e: SftpError) -> Error {
    match e {
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => Error::new(
            ErrorKind::NotFound,
            format!(
                "{awaiting}: the guest has no such file or directory ({})",
                status.error_message
            ),
        ),
        SftpError::Status(status) => Error::new(
            ErrorKind::Io,
            format!(
                "{awaiting}: the guest said: {}: {}",
                status.status_code, status.error_message
            ),
        ),
        other => channel_failure(inner, awaiting, &other.to_string()),
    }
}

/// The error for an SFTP channel that failed, `cause` saying how, during `awaiting`: a lost connection if the
/// connection has ended, otherwise a failure of the channel or of the server on it, which the caller can tell apart.
fn channel_failure(inner: &Inner, awaiting: &str, cause: &str) -> Error {
    match inner.transport_end() {
        Some(_) => inner.connection_ended(&format!("{awaiting} ({cause})")),
        None => Error::new(
            ErrorKind::Io,
            format!("{awaiting}: the guest's SFTP channel failed while the connection is up ({cause})"),
        ),
    }
}

// Looking =============================================================================================================

impl Remote {
    /// The attributes of `path`, following symlinks; `None` when it does not exist.
    pub(super) async fn stat(&self, path: &str) -> Result<Option<FileAttributes>> {
        match self.session.metadata(path).await {
            Ok(attrs) => Ok(Some(attrs)),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
            Err(e) => Err(self.error(
                &format!("cannot inspect the guest path {path}", path = self.shown(path)),
                e,
            )),
        }
    }

    /// The attributes of `path` itself, a symlink not followed; `None` when it does not exist.
    pub(super) async fn lstat(&self, path: &str) -> Result<Option<FileAttributes>> {
        match self.session.symlink_metadata(path).await {
            Ok(attrs) => Ok(Some(attrs)),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
            Err(e) => Err(self.error(
                &format!("cannot inspect the guest path {path}", path = self.shown(path)),
                e,
            )),
        }
    }

    /// Whether the symlink `path` leads to a directory. A dangling link leads to none; a target that cannot be looked
    /// at (a loop, no permission) is an error.
    async fn leads_to_dir(&self, path: &str) -> Result<bool> {
        match self.stat(path).await? {
            Some(attrs) => Ok(attrs.file_type().is_dir()),
            None => {
                self.refuse_loop(path).await?;
                Ok(false)
            }
        }
    }

    /// `path` with the directory that holds it resolved by the guest, so a symlink among its parents is followed, and
    /// a `..` in it is read against the directory it really follows. `None` when that directory does not exist.
    async fn beside_real_parent(&self, path: &str) -> Result<Option<String>> {
        let canonical = |what: String, path: String| async move {
            match self.session.canonicalize(path).await {
                Ok(real) => Ok(Some(real)),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
                Err(e) => Err(self.error(&format!("cannot inspect the guest path {what}"), e)),
            }
        };
        match base_name(path) {
            Some(name) if name != "." && name != ".." => {
                let parent = parent_of(path);
                let real = canonical(self.shown(&parent), parent).await?;
                Ok(real.map(|parent| join(&parent, name)))
            }
            // `a/..` and `/` are directories, not links.
            _ => canonical(self.shown(path), path.to_owned()).await,
        }
    }

    /// Fails if the symlink `link`, which leads to nothing, is a loop. OpenSSH's `sftp-server` answers "no such file"
    /// for a loop as it does for a link to nothing, so the links are followed by hand until one is met twice or the
    /// chain ends. A link is told by where it really is, with its parents resolved by the guest: a `..` in what it
    /// holds is read against that directory, not against the names it was reached by. A parent that does not resolve
    /// is followed the same way, so a link that leads through itself (`l` holding `l/l`) is a loop.
    async fn refuse_loop(&self, link: &str) -> Result<()> {
        let mut seen = HashSet::new();
        let mut here = link.to_owned();
        loop {
            let Some(real) = self.beside_real_parent(&here).await? else {
                // The directory that holds `here` does not resolve: it is missing, or it is a link that loops (the
                // guest answers "no such file" for both). Follow it as a link, with the same links already met.
                let parent = parent_of(&here);
                if parent == here {
                    return Ok(());
                }
                here = parent;
                continue;
            };
            if !seen.insert(real.clone()) {
                break;
            }
            let Some(attrs) = self.lstat(&real).await? else {
                return Ok(());
            };
            if attrs.file_type() != FileType::Symlink {
                return Ok(());
            }
            let target = self.session.read_link(real.as_str()).await.map_err(|e| {
                self.error(
                    &format!("cannot read the guest symlink {real}", real = self.shown(&real)),
                    e,
                )
            })?;
            here = if target.starts_with('/') {
                target
            } else {
                join(&parent_of(&real), &target)
            };
        }
        Err(Error::new(
            ErrorKind::Io,
            format!(
                "cannot look where the guest symlink {link} leads: too many levels of symbolic links",
                link = self.shown(link)
            ),
        ))
    }

    /// Whether the symlink `path` of a source tree leads to a directory, as far as the guest says: the link is copied
    /// as it is, so a target that does not exist or loops (the server's "no such file") counts as none. A target the
    /// guest refuses to look at is an error: the kind of link to make cannot be chosen.
    async fn source_leads_to_dir(&self, path: &str) -> Result<bool> {
        Ok(self.stat(path).await?.is_some_and(|attrs| attrs.file_type().is_dir()))
    }

    /// What the destination `path` is. A symlink is reported as leading to a directory only when `follow` is set, which
    /// looks where it leads (and fails when that cannot be told); without it, every link is `Link(Beyond::NotDir)`, for
    /// a link that the copy replaces whatever is behind it.
    pub(super) async fn present(self, path: String, follow: bool) -> Result<Present> {
        let Some(attrs) = self.lstat(&path).await? else {
            return Ok(Present::Nothing);
        };
        Ok(match attrs.file_type() {
            FileType::Dir => Present::Dir,
            FileType::Symlink if follow && self.leads_to_dir(&path).await? => Present::Link(Beyond::Dir),
            FileType::Symlink => Present::Link(Beyond::NotDir),
            FileType::File | FileType::Other => Present::File,
        })
    }

    /// The tree entry at `path`, given its attributes (not followed through a symlink).
    pub(super) async fn kind_of(&self, path: &str, attrs: &FileAttributes, reading: Reading) -> Result<Kind> {
        // OpenSSH sends a time before 1970 as the 32-bit two's complement of its seconds, which reads as a date after
        // 2038. The two cannot be told apart, so a time past 2038 is not trusted.
        let mtime = attrs.mtime.filter(|seconds| i32::try_from(*seconds).is_ok());
        let mode = attrs.permissions.filter(|_| reading.permission_bits).map(Mode::of);
        match attrs.file_type() {
            FileType::Dir => Ok(Kind::Dir {
                mode: mode.unwrap_or(Mode::FIXED_DIR),
                mtime,
            }),
            FileType::File => Ok(Kind::File {
                mode: mode.unwrap_or_else(|| {
                    Mode::fixed_file(attrs.permissions.is_some_and(|shown| Mode::of(shown).is_executable()))
                }),
                mtime,
                size: attrs.len(),
            }),
            FileType::Symlink => {
                let target = self.session.read_link(path).await.map_err(|e| {
                    self.error(
                        &format!("cannot read the guest symlink {path}", path = self.shown(path)),
                        e,
                    )
                })?;
                if target.contains('\u{fffd}') {
                    return Err(Error::new(
                        ErrorKind::Io,
                        format!(
                            "the guest symlink {path} holds a target that is not valid UTF-8 or contains U+FFFD, \
                             which SFTP cannot tell apart",
                            path = self.shown(path)
                        ),
                    ));
                }
                let to_dir = reading.link_kinds && self.source_leads_to_dir(path).await?;
                Ok(Kind::Link { target, to_dir })
            }
            FileType::Other => Err(Error::new(
                ErrorKind::Io,
                format!(
                    "the guest path {path} is neither a regular file, a directory nor a symlink",
                    path = self.shown(path)
                ),
            )),
        }
    }

    /// The source `path`: a symlink is a link unless `follow` (the user wrote a trailing `/`). `None` when it does not
    /// exist.
    pub(super) async fn inspect(self, path: String, follow: bool, reading: Reading) -> Result<Option<Kind>> {
        let attrs = if follow {
            self.stat(&path).await?
        } else {
            self.lstat(&path).await?
        };
        match attrs {
            Some(attrs) => self.kind_of(&path, &attrs, reading).await.map(Some),
            None => Ok(None),
        }
    }

    /// The guest tree below `dir`, parents before children, symlinks as links.
    pub(super) async fn walk(self, dir: String, reading: Reading) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        let mut pending = vec![(dir, Vec::<String>::new())];
        while let Some((path, rel)) = pending.pop() {
            let awaiting = format!("cannot list the guest directory {path}", path = self.shown(&path));
            let listing = self
                .session
                .read_dir(path.as_str())
                .await
                .map_err(|e| self.error(&awaiting, e))?;
            let mut entries: Vec<_> = listing.map(|entry| (entry.file_name(), entry.metadata())).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let names: Vec<String> = entries.iter().map(|entry| entry.0.clone()).collect();
            check_listing(&self.shown(&path), &names)?;
            let mut dirs = Vec::new();
            for (name, listed) in entries {
                let child = join(&path, &name);
                // A server that lists no attributes is asked.
                let attrs = if listed.permissions.is_some() {
                    listed
                } else {
                    self.lstat(&child).await?.ok_or_else(|| {
                        Error::new(
                            ErrorKind::Io,
                            format!(
                                "the guest path {child} vanished while it was listed",
                                child = self.shown(&child)
                            ),
                        )
                    })?
                };
                let kind = self.kind_of(&child, &attrs, reading).await?;
                let mut child_rel = rel.clone();
                child_rel.push(name);
                if kind.is_dir() {
                    dirs.push((child, child_rel.clone()));
                }
                items.push(Item { rel: child_rel, kind });
            }
            // Pushed in reverse so the first directory is walked first.
            pending.extend(dirs.into_iter().rev());
        }
        Ok(items)
    }
}

// Writing =============================================================================================================

impl Remote {
    /// Makes the one directory `path`, whose parent must exist, with `mode` if given (less the server's umask). It asks
    /// first and looks only after a failure: a server says just "failure" for a directory that is there.
    pub(super) async fn mkdir(self, path: String, mode: Option<u32>) -> Result<MakeDirOutcome> {
        let path = path.as_str();
        let attrs = FileAttributes {
            permissions: mode,
            ..FileAttributes::empty()
        };
        let Err(refused) = self.raw.mkdir(path, attrs).await else {
            return Ok(MakeDirOutcome::Made);
        };
        match self.stat(path).await? {
            Some(attrs) if attrs.file_type().is_dir() => Ok(MakeDirOutcome::Existed),
            Some(_) => Err(Error::new(
                ErrorKind::Io,
                format!(
                    "the guest path {path} exists and is not a directory",
                    path = self.shown(path)
                ),
            )),
            None => Ok(MakeDirOutcome::Refused(self.create_error(
                path,
                &format!("cannot create the guest directory {path}", path = self.shown(path)),
                refused,
            ))),
        }
    }

    /// Changes the mode of the directory `path` as `change` says, from the one the guest shows it with. The change is
    /// asked with `lsetstat@openssh.com`, which follows no symlink: plain `setstat` would change what a link put at
    /// `path` since the look leads to. The look and the change are two requests by path (OpenSSH changes no mode
    /// through a directory handle), so an entry put at `path` between them gets the mode. A guest that offers no such
    /// request keeps the mode.
    pub(super) async fn change_dir_mode(self, path: String, change: ModeChange) -> Result<ChangeDirModeOutcome> {
        let shown = format!("the guest directory {path}", path = self.shown(&path));
        let awaiting = format!("cannot set the mode of {shown}");
        let Some(attrs) = self.lstat(&path).await? else {
            return Err(Error::new(ErrorKind::NotFound, format!("{awaiting}: it is gone")));
        };
        // SFTP carries the file type in the permissions, so without them neither type nor mode is known.
        let Some(had) = attrs.permissions else {
            return Ok(ChangeDirModeOutcome::NotShown);
        };
        if attrs.file_type() != FileType::Dir {
            return Err(Error::new(ErrorKind::Io, format!("{awaiting}: it is not a directory")));
        }
        let wanted = change.apply(had);
        if wanted == had & 0o7777 {
            return Ok(ChangeDirModeOutcome::Done { had });
        }
        if !self.lsetstat {
            let cause = Error::new(
                ErrorKind::Io,
                format!("{awaiting}: the guest's SFTP server offers no {LSETSTAT}"),
            );
            return Ok(ChangeDirModeOutcome::Kept(cause));
        }
        self.lsetstat(&path, wanted)
            .await
            .map_err(|e| self.error(&awaiting, e))?;
        Ok(ChangeDirModeOutcome::Done { had })
    }

    /// Sets the mode of `path` itself to `mode`, a symlink not followed.
    pub(super) async fn lsetstat(&self, path: &str, mode: u32) -> std::result::Result<(), SftpError> {
        let attrs = FileAttributes {
            permissions: Some(mode),
            ..FileAttributes::empty()
        };
        let mut data = Vec::new();
        data.extend_from_slice(&(path.len() as u32).to_be_bytes());
        data.extend_from_slice(path.as_bytes());
        data.extend_from_slice(&russh_sftp::ser::to_bytes(&attrs)?);
        match self.raw.extended(LSETSTAT, data).await? {
            Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(()),
            Packet::Status(status) => Err(SftpError::Status(status)),
            _ => Err(SftpError::UnexpectedPacket),
        }
    }

    /// Removes the symlink `path`.
    pub(super) async fn remove_link(self, path: String) -> Result<()> {
        self.session.remove_file(path.as_str()).await.map_err(|e| {
            self.error(
                &format!("cannot replace the guest symlink {path}", path = self.shown(&path)),
                e,
            )
        })
    }

    async fn posix_rename(&self, from: &str, to: &str) -> Result<()> {
        let mut data = Vec::new();
        for text in [from, to] {
            data.extend_from_slice(&(text.len() as u32).to_be_bytes());
            data.extend_from_slice(text.as_bytes());
        }
        let awaiting = format!(
            "cannot move {from} to {to} on the guest",
            from = self.shown(from),
            to = self.shown(to)
        );
        match self.raw.extended(POSIX_RENAME, data).await {
            Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => Ok(()),
            Ok(Packet::Status(status)) => Err(self.error(&awaiting, SftpError::Status(status))),
            Ok(_) => Err(Error::new(ErrorKind::Io, format!("{awaiting}: unexpected reply"))),
            Err(e) => Err(self.error(&awaiting, e)),
        }
    }

    /// Writes with `write` to a temporary file beside `target`, then renames it over `target`; the temporary file is
    /// gone when this fails.
    async fn replace_with<F, Fut>(&self, target: &str, write: F) -> Result<()>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let temp = join(&parent_of(target), &partial_name());
        let written = write(temp.clone()).await;
        let moved = match written {
            Ok(()) => self.posix_rename(&temp, target).await,
            Err(e) => Err(e),
        };
        match moved {
            Ok(()) => Ok(()),
            Err(e) => {
                // A temporary that was never created is as good as removed.
                let cleanup = match self.session.remove_file(temp.as_str()).await {
                    Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
                    other => other,
                };
                Err(e.after_cleanup(&format!("the guest file {temp}", temp = self.shown(&temp)), cleanup))
            }
        }
    }

    /// Streams `local` to the guest file `target`, created with the permission bits `mode` (the server's umask
    /// applies to them).
    pub(super) async fn put_file(
        self,
        local: PathBuf,
        target: String,
        mode: u32,
        mtime: Option<u32>,
        moved: Moved,
    ) -> Result<()> {
        self.replace_with(&target, |temp| self.upload_to(&local, temp, mode, mtime, &moved))
            .await
    }

    async fn upload_to(&self, local: &Path, temp: String, mode: u32, mtime: Option<u32>, moved: &Moved) -> Result<()> {
        let awaiting = format!("cannot write the guest file {temp}", temp = self.shown(&temp));
        // No later setstat: that would bypass the server's umask.
        let attributes = FileAttributes {
            permissions: Some(mode),
            ..FileAttributes::default()
        };
        let mut file = self
            .session
            .open_with_flags_and_attributes(
                temp.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                attributes,
            )
            .await
            .map_err(|e| self.create_error(&temp, &awaiting, e))?;
        let source = tokio::fs::File::open(local)
            .await
            .map_err(|e| local_error("cannot read", local.display(), e))?;
        pump(source, &mut file, moved).await.map_err(|failed| match failed {
            Failed::Read(e) => local_error("cannot read", local.display(), e),
            Failed::Write(e) => self.guest_io(&awaiting, e),
        })?;
        // Shutting down flushes and closes the handle: a failed write may only show here.
        file.shutdown().await.map_err(|e| self.guest_io(&awaiting, e))?;
        if let Some(time) = mtime {
            let times = FileAttributes {
                atime: Some(time),
                mtime: Some(time),
                ..FileAttributes::default()
            };
            self.session.set_metadata(temp.as_str(), times).await.map_err(|e| {
                self.error(
                    &format!("cannot set the time of the guest file {temp}", temp = self.shown(&temp)),
                    e,
                )
            })?;
        }
        Ok(())
    }

    /// Makes `target` a symlink holding `text`, in place of whatever file or symlink is there.
    pub(super) async fn put_link(self, text: String, target: String, what: String) -> Result<()> {
        let awaiting = format!(
            "cannot copy {what} to the guest symlink {target}",
            target = self.shown(&target)
        );
        let this = &self;
        self.replace_with(&target, |temp| async move {
            // OpenSSH's sftp-server reads the symlink request the other way round from the draft: what the link holds
            // first, where it is made second. The library names its arguments after the draft.
            this.session
                .symlink(text.as_str(), temp.as_str())
                .await
                .map_err(|e| this.error(&awaiting, e))
        })
        .await
    }

    /// Whether the guest can make symlinks where a copy to `dest` would: `None` when it can, else what it said. The
    /// probe is a link made and removed beside where the copy writes.
    pub(super) async fn probe_links(self, dest: String) -> Result<Option<String>> {
        let dir = self.nearest_dir(dest).await?;
        let probe = join(&dir, &partial_name());
        match self.session.symlink(".", probe.as_str()).await {
            Ok(()) => {}
            Err(SftpError::Status(status)) => {
                return Ok(Some(format!(
                    "the guest said: {}: {}",
                    status.status_code, status.error_message
                )));
            }
            Err(e) => {
                return Err(self.error(
                    &format!(
                        "cannot test symlinks in the guest directory {dir}",
                        dir = self.shown(&dir)
                    ),
                    e,
                ));
            }
        }
        self.session.remove_file(probe.as_str()).await.map_err(|e| {
            self.error(
                &format!("cannot remove the test symlink {probe}", probe = self.shown(&probe)),
                e,
            )
        })?;
        Ok(None)
    }

    /// Which names the guest directory `dest`, or the nearest one above it that exists, takes for one. The probe is a
    /// file made there and removed, whose name has letters and a composed `é`: the directory ignores case where its
    /// other case is found, and normalization where its decomposed form is.
    pub(super) async fn name_folding(self, dest: String) -> Result<NameFolding> {
        let dir = self.nearest_dir(dest).await?;
        let stem = partial_name();
        let probe = join(&dir, &format!("{stem}-\u{e9}"));
        let other_case = join(&dir, &format!("{}-\u{e9}", stem.to_ascii_uppercase()));
        let decomposed = join(&dir, &format!("{stem}-e\u{301}"));
        let awaiting = format!(
            "cannot test which names the guest directory {dir} takes for one",
            dir = self.shown(&dir)
        );
        self.session
            .open_with_flags(
                probe.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
            .map_err(|e| self.create_error(&probe, &awaiting, e))?
            .shutdown()
            .await
            .map_err(|e| self.guest_io(&awaiting, e))?;
        let found = async { Ok((self.lstat(&other_case).await?, self.lstat(&decomposed).await?)) }.await;
        let removed = self.session.remove_file(probe.as_str()).await.map_err(|e| {
            self.error(
                &format!("cannot remove the test file {probe}", probe = self.shown(&probe)),
                e,
            )
        });
        let (other_case, decomposed): (Option<FileAttributes>, Option<FileAttributes>) = found?;
        removed?;
        Ok(NameFolding {
            case: other_case.is_some(),
            normalization: decomposed.is_some(),
        })
    }

    /// `dest`, or the nearest directory above it that exists.
    async fn nearest_dir(&self, dest: String) -> Result<String> {
        let mut dir = dest;
        loop {
            match self.stat(&dir).await? {
                Some(attrs) if attrs.file_type().is_dir() => return Ok(dir),
                _ => {
                    let parent = parent_of(&dir);
                    if parent == dir {
                        return Err(Error::new(
                            ErrorKind::Io,
                            format!(
                                "the guest has no existing directory above {dir}",
                                dir = self.shown(&dir)
                            ),
                        ));
                    }
                    dir = parent;
                }
            }
        }
    }

    /// Sets the modification time of the guest directory `path`, after its children are written.
    pub(super) async fn set_dir_time(self, path: String, seconds: u32) -> Result<()> {
        let times = FileAttributes {
            atime: Some(seconds),
            mtime: Some(seconds),
            ..FileAttributes::default()
        };
        self.session.set_metadata(path.as_str(), times).await.map_err(|e| {
            self.error(
                &format!(
                    "cannot set the time of the guest directory {path}",
                    path = self.shown(&path)
                ),
                e,
            )
        })
    }
}

// Reading =============================================================================================================

impl Remote {
    /// Streams the guest file `remote` into `local`, the new host file `temp`.
    pub(super) async fn download(
        self,
        remote: String,
        local: std::fs::File,
        temp: PathBuf,
        moved: Moved,
    ) -> Result<()> {
        let awaiting = format!("cannot read the guest file {remote}", remote = self.shown(&remote));
        let file = self
            .session
            .open(remote.as_str())
            .await
            .map_err(|e| self.error(&awaiting, e))?;
        let mut local = tokio::fs::File::from_std(local);
        pump(file, &mut local, &moved).await.map_err(|failed| match failed {
            Failed::Read(e) => self.guest_io(&awaiting, e),
            Failed::Write(e) => local_error("cannot write", temp.display(), e),
        })?;
        local
            .shutdown()
            .await
            .map_err(|e| local_error("cannot finish", temp.display(), e))
    }

    /// The guest user's home directory.
    pub(super) async fn home(self) -> Result<String> {
        self.session
            .canonicalize(".")
            .await
            .map_err(|e| self.error("cannot find the guest home directory", e))
    }
}
