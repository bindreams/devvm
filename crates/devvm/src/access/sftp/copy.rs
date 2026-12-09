//! The copy algorithm, written once for both directions. A [`CopySide`] is one end of a copy, the host or the guest;
//! [`copy`] reads the source side, checks everything against the destination side, and only then writes. Every rule of
//! the copy is in [`plan`] or here; a side supplies how its own file system is read and written, and its wording.
//!
//! Contract: both sides work by name, and nothing guards a copy against another account that changes entries in or above
//! the source or the destination meanwhile. Such an account can have the copy read, replace or change the mode and time
//! of anything the user could.

use super::partial_name;
use super::plan::{self, Beyond, Conflict, Item, Kind, Mode, ModeChange, Place, Present, Rules, Source, Twins};
use crate::progress::{Progress, Total, human_bytes};
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "copy_tests.rs"]
mod copy_tests;

/// One end of a copy.
pub(super) trait CopySide {
    /// A path on this side, in its own spelling.
    type Path: Clone;

    /// Whose paths and names these are in messages: `host` or `guest`.
    const NAME: &'static str;
    /// This side as the place a copy goes to, in a sentence: `this host` or `the guest`.
    const AS_DESTINATION: &'static str;
    /// The span of modification times that a source on this side can give SFTP, in words.
    const SOURCE_TIMES: &'static str;

    /// `path` in the words of a message.
    fn show(&self, path: &Self::Path) -> String;
    /// The entry `name` of the directory `base`.
    fn join(&self, base: &Self::Path, name: &str) -> Self::Path;
    /// The directory that holds `path`; `None` when there is none to make.
    fn parent(&self, path: &Self::Path) -> Option<Self::Path>;
    /// The last name of `path`, for a source that goes inside a directory; a usage error when it has none.
    fn file_name(&self, path: &Self::Path) -> Result<String>;
    /// The parts of `path` from the outermost, for [`plan::check_destination`]: each with the path that ends in it.
    fn chain(&self, path: &Self::Path) -> Vec<(Option<String>, Self::Path)>;

    /// Why `name` cannot be one file name in a directory on this side; `None` when it can.
    fn file_name_problem(&self, name: &str) -> Option<String>;

    // As a source -----------------------------------------------------------------------------------------------------

    /// The source `path`: a symlink is a link unless `follow`. A path that does not exist is an error.
    fn inspect(&self, path: &Self::Path, follow: bool) -> Result<Kind>;
    /// The tree below the directory `path`, parents before children, symlinks as links.
    fn walk(&self, path: &Self::Path) -> Result<Vec<Item>>;

    // As a destination ------------------------------------------------------------------------------------------------

    /// What `path` is. A symlink is reported as leading to a directory only when `follow` is set, which looks where
    /// it leads (and fails when that cannot be told); without it, every link is `Link(Beyond::NotDir)`, for a link that
    /// the copy replaces whatever is behind it.
    fn present(&self, path: &Self::Path, follow: bool) -> Result<Present>;
    /// The names the directory `dir` lists, less any this side cannot tell from another; `None` where the user may
    /// not list `dir`.
    fn names(&self, dir: &Self::Path) -> Result<Option<Vec<String>>>;
    /// Makes the one directory `path`, whose parent must exist, with the permission bits `mode` less the side's umask
    /// where the side keeps them; without a `mode`, with what the side gives a directory by default. A directory there
    /// already, however it came to be (a link to one counts), is [`MakeDirOutcome::Existed`]; something else there is
    /// an error.
    fn make_dir(&self, path: &Self::Path, mode: Option<Mode>) -> Result<MakeDirOutcome>;
    /// Changes the mode of the directory `path`, which the copy made, as `change` says, following no symlink: a link
    /// there, or anything else that is not a directory, is an error. What is at `path` by now may be another entry: the
    /// contract of the module.
    fn change_dir_mode(&self, path: &Self::Path, change: ModeChange) -> Result<ChangeDirModeOutcome>;
    /// Removes the symlink `path` (not what it leads to).
    fn remove_link(&self, path: &Self::Path) -> Result<()>;
    /// Makes `path` a symlink holding `text` in place of whatever is there. `what` names the source entry.
    fn put_link(&self, text: &str, to_dir: bool, path: &Self::Path, what: &str) -> Result<()>;
    /// Sets the modification time of the directory `path`, once its contents are written.
    fn set_dir_time(&self, path: &Self::Path, seconds: u32) -> Result<()>;
    /// Removes the empty directory `path`.
    fn remove_dir(&self, path: &Self::Path) -> Result<()>;
    /// Whether symlinks can be made in the directory `dir`: `None` when they can, else what was said. The probe is a
    /// link made there and removed.
    fn probe_links(&self, dir: &Self::Path) -> Result<Option<String>>;

    /// `rel` below `base`.
    fn join_all(&self, base: &Self::Path, rel: &[String]) -> Self::Path {
        rel.iter().fold(base.clone(), |path, part| self.join(&path, part))
    }
}

/// What [`CopySide::make_dir`] did.
#[derive(Debug)]
pub(super) enum MakeDirOutcome {
    Made,
    Existed,
    /// Nothing is there and the side did not make it, which a missing parent may be the cause of: the error says why,
    /// for when it is not.
    Refused(Error),
}

/// What [`CopySide::change_dir_mode`] did.
#[derive(Debug)]
pub(super) enum ChangeDirModeOutcome {
    /// The side keeps no permission bits: nothing was changed.
    NoBits,
    /// The side keeps permission bits but shows the directory with none: nothing was changed.
    NotShown,
    /// The directory had the mode `had`, and has what the change made of it.
    Done { had: u32 },
    /// The side cannot change a mode without following a symlink, which the error says: nothing was changed.
    Kept(Error),
}

/// A [`CopySide`] that can take files from the side `S`. The two directions move bytes differently, and each reports
/// its own steps.
pub(super) trait Receives<S: CopySide>: CopySide {
    /// Writes the file `from` of `source` to `to` through a temporary file, which is created with the permission bits
    /// `mode` less this side's umask (where the side keeps them) and given the time `mtime`. Tells `moved` how many
    /// bytes each chunk written was.
    fn put_file(
        &self,
        source: &S,
        from: &S::Path,
        mode: Mode,
        mtime: Option<u32>,
        to: &Self::Path,
        moved: &mut dyn FnMut(u64),
    ) -> Result<()>;

    /// A copy of `from` to `to` in a sentence, for its progress.
    fn describe(&self, from: &str, to: &str) -> String;
}

/// What the destination being in the way means, in words.
fn conflict_error(conflict: Conflict, what: &str, side: &str, dest: &str) -> Error {
    let message = match conflict {
        Conflict::DirOntoNonDir => {
            format!("cannot copy {what} onto the {side} path {dest}, which is not a directory")
        }
        Conflict::SlashOnNonDir => {
            format!("cannot copy {what} to the {side} destination {dest}: it ends in `/` but is not a directory")
        }
    };
    Error::new(ErrorKind::Io, message)
}

/// The error for a source written with a trailing `/` that is not a directory.
pub(super) fn slash_on_non_dir(side: &str, source: &str) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("cannot copy the {side} source {source}: it ends in `/` but is not a directory"),
    )
}

/// The error for a file or directory that the side `side` refused to make in its directory `dir`, which this copy did
/// not make: the copy never changes the mode of such a directory. `said` is the side's own words for the refusal.
pub(super) fn not_writable(side: &str, dir: &str, said: &str) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("the {side} directory {dir} is not writable to you: {said}"),
    )
}

/// The line for the directories `unshown` the copy made whose modes it did not set, as the side shows them with no
/// permission bits; `None` when there are none. It names the first and counts the rest.
fn unshown_line<D: CopySide>(dst: &D, unshown: &[D::Path]) -> Option<String> {
    let (first, rest) = unshown.split_first()?;
    let (side, first) = (D::NAME, dst.show(first));
    Some(match rest.len() {
        0 => format!("the {side} directory {first} shows no permission bits: its mode was not set"),
        more => {
            format!("the {side} directory {first} and {more} more show no permission bits: their modes were not set")
        }
    })
}

/// The step of the error for a directory the copy made that the side cannot give owner bits back to.
const OWNER_BITS_TAKEN: &str = "the umask took the owner's write or search bit";

/// Makes the directory `path` and its missing parents, one at a time, and returns whether it made `path`. `path` gets
/// `mode`, as [`CopySide::make_dir`] gives it; without one, it is made as a parent is. A parent gets what the side
/// gives a directory by default, with the owner's write and search bits where the umask took them
/// ([`ModeChange::ForParent`]), as `mkdir -p` does, so the copy can go on inside it.
///
/// A directory that someone else makes in between is found, not fought: the guest is asked for a directory before it is
/// looked at; the host looks first, and again when it could not make one.
pub(super) fn create_dir<D: CopySide>(dst: &D, path: &D::Path, mode: Option<Mode>) -> Result<bool> {
    // The directories the side refused, `path` first, and what it said about `path`.
    let mut missing = Vec::new();
    let mut first_refusal = None;
    let mut here = path.clone();
    let mut made = loop {
        let wanted = if missing.is_empty() { mode } else { None };
        match dst.make_dir(&here, wanted)? {
            MakeDirOutcome::Made => break true,
            MakeDirOutcome::Existed => break false,
            MakeDirOutcome::Refused(error) => {
                let Some(parent) = dst.parent(&here) else {
                    // A root, `.` or a path ending in `..` that is missing: there is no parent left to try.
                    return Err(first_refusal.unwrap_or(error));
                };
                first_refusal.get_or_insert(error);
                missing.push(here);
                here = parent;
            }
        }
    };
    if made && (!missing.is_empty() || mode.is_none()) {
        lend_parent(dst, &here)?;
    }
    // The last one made is `path`.
    while let Some(dir) = missing.pop() {
        let wanted = if missing.is_empty() { mode } else { None };
        made = match dst.make_dir(&dir, wanted)? {
            MakeDirOutcome::Made => true,
            MakeDirOutcome::Existed => false,
            MakeDirOutcome::Refused(error) => return Err(error),
        };
        if made && wanted.is_none() {
            lend_parent(dst, &dir)?;
        }
    }
    Ok(made)
}

/// Gives the parent `dir`, which the copy made, the owner's write and search bits where the umask took them.
fn lend_parent<D: CopySide>(dst: &D, dir: &D::Path) -> Result<()> {
    match dst.change_dir_mode(dir, ModeChange::ForParent)? {
        ChangeDirModeOutcome::Done { .. } | ChangeDirModeOutcome::NoBits | ChangeDirModeOutcome::NotShown => Ok(()),
        ChangeDirModeOutcome::Kept(cause) => Err(cause.with_step(OWNER_BITS_TAKEN)),
    }
}

/// `path`, or the nearest directory above it that is there (a link to one counts): where what is missing of `path` is
/// made. A file, or a link that leads to no directory, is in a directory, which is the answer; the copy replaces or
/// refuses what is in the way. A look that fails is the error, never a part found absent.
pub(super) fn nearest_dir<D: CopySide>(dst: &D, path: &D::Path) -> Result<D::Path> {
    let mut here = path.clone();
    loop {
        let in_the_way = match dst.present(&here, true)? {
            Present::Dir | Present::Link(Beyond::Dir) => return Ok(here),
            Present::File | Present::Link(Beyond::NotDir) => true,
            Present::Nothing => false,
        };
        let Some(parent) = dst.parent(&here) else {
            return Err(Error::new(
                ErrorKind::NotFound,
                format!("the {} has no directory at or above {}", D::NAME, dst.show(path)),
            ));
        };
        if in_the_way {
            return Ok(parent);
        }
        here = parent;
    }
}

/// The first two entries of `sets` (sets of [`plan::twins`] of one source directory) whose names the destination
/// directory `dir` takes for one; `None` when it tells every two apart. A set whose names `dir` lists, each as an entry
/// of its own, is told apart; a `dir` the user may not list lists none. The others are asked of a fresh directory made
/// where `dir` is, or would be made (a new directory takes after the one it is made in): each name is made there in
/// turn, looked for by the later names, and removed. A failure names `dir`.
pub(super) fn taken_for_one<'a, D: CopySide>(
    dst: &D,
    dir: &D::Path,
    sets: &[&Twins<'a>],
) -> Result<Option<[&'a [String]; 2]>> {
    ask_names(dst, dir, sets).map_err(|error| {
        let kind = error.kind();
        error.with_context(
            kind,
            format_args!(
                "cannot test which names the {} directory {} takes for one",
                D::NAME,
                dst.show(dir)
            ),
        )
    })
}

/// [`taken_for_one`], its failure as the step that failed said it.
fn ask_names<'a, D: CopySide>(dst: &D, dir: &D::Path, sets: &[&Twins<'a>]) -> Result<Option<[&'a [String]; 2]>> {
    let listed = match dst.present(dir, true)? {
        Present::Dir | Present::Link(Beyond::Dir) => dst.names(dir)?.unwrap_or_default(),
        Present::Nothing | Present::File | Present::Link(Beyond::NotDir) => Vec::new(),
    };
    let unlisted: Vec<&Twins> = sets
        .iter()
        .copied()
        .filter(|set| {
            !set.entries
                .iter()
                .all(|entry| listed.iter().any(|name| name == name_of(entry)))
        })
        .collect();
    if unlisted.is_empty() {
        return Ok(None);
    }
    let probe = dst.join(&nearest_dir(dst, dir)?, &partial_name());
    make_new_dir(dst, &probe)?;
    let mut found = Ok(None);
    for set in unlisted {
        found = first_taken_for_one(dst, &probe, set);
        if !matches!(found, Ok(None)) {
            break;
        }
    }
    removing(dst, &probe, found)
}

/// The first two entries of `set` whose names the empty directory `probe` takes for one.
fn first_taken_for_one<'a, D: CopySide>(
    dst: &D,
    probe: &D::Path,
    set: &Twins<'a>,
) -> Result<Option<[&'a [String]; 2]>> {
    for (i, entry) in set.entries.iter().enumerate() {
        let made = dst.join(probe, name_of(entry));
        make_new_dir(dst, &made)?;
        let found = (|| {
            for later in &set.entries[i + 1..] {
                if dst.present(&dst.join(probe, name_of(later)), false)? != Present::Nothing {
                    return Ok(Some(*later));
                }
            }
            Ok(None)
        })();
        if let Some(later) = removing(dst, &made, found)? {
            return Ok(Some([entry, later]));
        }
    }
    Ok(None)
}

/// `done`, a step taken in the test directory `made`, once `made` is removed: a failed removal is the error where the
/// step succeeded, and is named after the step's failure.
fn removing<T, D: CopySide>(dst: &D, made: &D::Path, done: Result<T>) -> Result<T> {
    let removed = dst.remove_dir(made);
    match (done, removed) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), removed) => Err(error.after_cleanup(
            &format!("the {} directory {}", D::NAME, dst.show(made)),
            removed.map_err(|e| e.message().to_owned()),
        )),
    }
}

/// Makes the directory `path`, which must not be there.
fn make_new_dir<D: CopySide>(dst: &D, path: &D::Path) -> Result<()> {
    match dst.make_dir(path, None)? {
        MakeDirOutcome::Made => Ok(()),
        MakeDirOutcome::Refused(error) => Err(error),
        MakeDirOutcome::Existed => Err(Error::new(
            ErrorKind::Io,
            format!("the {} directory {} is there already", D::NAME, dst.show(path)),
        )),
    }
}

/// The name of the tree entry `rel`.
fn name_of(rel: &[String]) -> &str {
    rel.last().expect("a tree entry has a name")
}

/// The bytes a copy of `top` and `items` moves: the sum of the file sizes, `u64::MAX` where the sum is past it.
fn byte_total(top: &Kind, items: &[Item]) -> u64 {
    std::iter::once(top)
        .chain(items.iter().map(|item| &item.kind))
        .fold(0, |sum, kind| match kind {
            Kind::File { size, .. } => sum.saturating_add(*size),
            Kind::Dir { .. } | Kind::Link { .. } => sum,
        })
}

/// The announcement of a copy: what the walk found. The sizes are what the guest reports, so a sum past `u64::MAX` is
/// announced as more than that, not wrapped or refused.
fn total(top: &Kind, items: &[Item]) -> String {
    let (mut files, mut dirs, mut links) = (0u64, 0u64, 0u64);
    let mut bytes = Some(0u64);
    for kind in std::iter::once(top).chain(items.iter().map(|item| &item.kind)) {
        match kind {
            Kind::Dir { .. } => dirs += 1,
            Kind::File { size, .. } => {
                files += 1;
                bytes = bytes.and_then(|sum| sum.checked_add(*size));
            }
            Kind::Link { .. } => links += 1,
        }
    }
    let size = match bytes {
        Some(bytes) => human_bytes(bytes),
        None => format!("more than {}", human_bytes(u64::MAX)),
    };
    format!(
        "{files} files ({size}), {links} symlinks, {} directories",
        dirs.saturating_sub(u64::from(top.is_dir()))
    )
}

/// Makes `path` a directory for the tree entry `what`: a missing one is made with its parents ([`create_dir`]), a symlink
/// is replaced by a directory (or followed, when `follow`), a file is an error. A directory it makes gets `mode` with
/// the owner's bits added, so the copy can fill it. Returns whether it made `path`.
///
/// The directory is made by one call that fails if it exists, and a call that found it there is looked at again, so
/// a directory or a link that appears between the look and the call is neither counted as made nor written through.
fn put_dir<D: CopySide>(dst: &D, path: &D::Path, follow: bool, what: &str, mode: Mode) -> Result<bool> {
    loop {
        match dst.present(path, follow)? {
            Present::Dir => return Ok(false),
            Present::Link(Beyond::Dir) if follow => return Ok(false),
            Present::Link(_) if !follow => dst.remove_link(path)?,
            Present::Nothing => {}
            Present::File | Present::Link(_) => {
                return Err(conflict_error(Conflict::DirOntoNonDir, what, D::NAME, &dst.show(path)));
            }
        }
        if create_dir(dst, path, Some(mode.while_filled()))? {
            return Ok(true);
        }
    }
}

/// A directory the copy made, and what it gets once it is filled.
struct Filled<P> {
    path: P,
    mtime: Option<u32>,
    /// The mode, where it is not the one the directory has while it is filled.
    mode: Option<u32>,
}

/// Makes `path` the directory for the tree entry `what` ([`put_dir`]) from a source with `mode` and `mtime`. A
/// directory that was there, or that a followed symlink leads to, is filled as it is, its mode never changed. One the
/// copy makes gets the owner bits filling needs where the umask took them ([`plan::while_filling`]), and is returned
/// with what it gets once filled: `mtime`, and `mode` as the umask left it. A side that cannot give those owner bits
/// back fails the copy; a directory it shows with no bits is added to `unshown`.
fn enter_dir<D: CopySide>(
    dst: &D,
    path: &D::Path,
    follow: bool,
    what: &str,
    (mode, mtime): (Mode, Option<u32>),
    unshown: &mut Vec<D::Path>,
) -> Result<Option<Filled<D::Path>>> {
    if !put_dir(dst, path, follow, what, mode)? {
        return Ok(None);
    }
    let after = match dst.change_dir_mode(path, ModeChange::ForFilling)? {
        ChangeDirModeOutcome::NoBits => None,
        ChangeDirModeOutcome::NotShown => {
            unshown.push(path.clone());
            None
        }
        ChangeDirModeOutcome::Done { had } => plan::after_filling(mode, had),
        // Filling changes only a mode that lacks the owner's write or search bit.
        ChangeDirModeOutcome::Kept(cause) => return Err(cause.with_step(OWNER_BITS_TAKEN)),
    };
    Ok(Some(Filled {
        path: path.clone(),
        mtime,
        mode: after,
    }))
}

/// Gives the directories `dirs` that the copy made what they get once filled, deepest first: a directory is listed
/// before its children, which it may no longer let the copy reach. A time is set only when the copy is `complete`.
/// Every directory is finished; the first failure is the error, and each later one a line to `progress`. A directory
/// whose mode the side kept, as it cannot change one without following a symlink, is a line too. Those it shows with no
/// bits, here or while they were filled (`unshown`), are one line together, and a debug line each when they are several.
fn finish<D: CopySide>(
    dst: &D,
    dirs: Vec<Filled<D::Path>>,
    complete: bool,
    mut unshown: Vec<D::Path>,
    progress: &dyn Progress,
) -> Result<()> {
    let mut first = Ok(());
    let mut failed = |result: Result<()>| {
        if let Err(error) = result {
            match first {
                Ok(()) => first = Err(error),
                Err(_) => progress.warn(error.message()),
            }
        }
    };
    for dir in dirs.into_iter().rev() {
        if complete && let Some(seconds) = dir.mtime {
            failed(dst.set_dir_time(&dir.path, seconds));
        }
        if let Some(mode) = dir.mode {
            let moded = dst.change_dir_mode(&dir.path, ModeChange::To(mode));
            failed(moded.map(|outcome| match outcome {
                ChangeDirModeOutcome::Done { .. } | ChangeDirModeOutcome::NoBits => {}
                ChangeDirModeOutcome::NotShown => unshown.push(dir.path),
                ChangeDirModeOutcome::Kept(cause) => progress.warn(cause.message()),
            }));
        }
    }
    if let Some(line) = unshown_line(dst, &unshown) {
        progress.warn(&line);
        if unshown.len() > 1 {
            for path in &unshown {
                progress.debug(&format!("mode not set: the {} directory {}", D::NAME, dst.show(path)));
            }
        }
    }
    first
}

/// Makes `to` the tree entry `kind` copied from `from`. Returns a directory the copy made ([`enter_dir`]).
fn put_item<S, D>(
    src: &S,
    dst: &D,
    kind: &Kind,
    from: &S::Path,
    to: &D::Path,
    moved: &mut dyn FnMut(u64),
    unshown: &mut Vec<D::Path>,
) -> Result<Option<Filled<D::Path>>>
where
    S: CopySide,
    D: Receives<S>,
{
    let what = format!("the {} {} {}", S::NAME, kind.noun(), src.show(from));
    match kind {
        Kind::Dir { mode, mtime } => enter_dir(dst, to, false, &what, (*mode, *mtime), unshown),
        Kind::Link { target, to_dir } => dst.put_link(target, *to_dir, to, &what).map(|()| None),
        Kind::File { mode, mtime, .. } => dst.put_file(src, from, *mode, *mtime, to, moved).map(|()| None),
    }
}

/// Copies the file, symlink or directory `from` of `src` (a symlink is followed when `follow`) to the destination
/// `dest` of `dst`, written with a trailing `/` when `slash`. `dest` has no trailing `/` and no `.` or `..` segment.
///
/// Names of one source directory that the destination directory takes for one are refused, as that directory answers
/// ([`taken_for_one`]).
///
/// Contract: a copied tree has no name ending in a dot or a space and no Windows device name. Nothing checks this, and
/// a tree that breaks it may be copied wrongly.
pub(super) fn copy<S, D>(
    src: &S,
    from: &S::Path,
    follow: bool,
    dst: &D,
    dest: &D::Path,
    slash: bool,
    progress: &dyn Progress,
) -> Result<()>
where
    S: CopySide,
    D: Receives<S>,
{
    let top = src.inspect(from, follow)?;
    // The `/` that made the copy follow a link also asks for a directory, as it does for `cp`.
    if follow && !top.is_dir() {
        return Err(slash_on_non_dir(S::NAME, &src.show(from)));
    }
    let items = if top.is_dir() { src.walk(from)? } else { Vec::new() };
    let rules = Rules {
        from: S::NAME,
        to: D::AS_DESTINATION,
        problem: &|name| dst.file_name_problem(name),
        times: S::SOURCE_TIMES,
    };
    plan::check_names(&items, &rules)?;
    plan::check_destination(&dst.chain(dest), &rules, &mut |path| dst.present(path, true), &|path| {
        dst.show(path)
    })?;
    let present = dst.present(dest, true)?;
    let what = format!("the {} {} {}", S::NAME, top.noun(), src.show(from));
    let source = match &top {
        Kind::Dir { mode, mtime } => Source::Dir((*mode, *mtime)),
        Kind::File { .. } | Kind::Link { .. } => Source::Entry,
    };
    let placed = plan::place(source, slash, present)
        .map_err(|conflict| conflict_error(conflict, &what, D::NAME, &dst.show(dest)))?;
    // Where a file or link goes, and the one entry that stands for it in the checks.
    let single = match placed {
        Place::Root(_) => None,
        Place::At => Some((dest.clone(), Vec::new())),
        Place::Inside => {
            let name = src.file_name(from)?;
            plan::check_name(&name, &rules)?;
            let entry = Item {
                rel: vec![name.clone()],
                kind: top.clone(),
            };
            Some((dst.join(dest, &name), vec![entry]))
        }
    };
    let source_path = |rel: &[String]| src.show(&src.join_all(from, rel));
    let dest_path = |rel: &[String]| dst.join_all(dest, rel);
    let (checked, root_fresh) = match &single {
        Some((_, entries)) => (entries, false),
        None => (&items, plan::root_is_fresh(present)),
    };
    let created = plan::check_clashes(
        checked,
        root_fresh,
        &rules,
        &mut |rel| dst.present(&dest_path(rel), false),
        &|rel| (source_path(rel), dst.show(&dest_path(rel))),
    )?;
    if single.is_none() {
        let sets = plan::twins(&items);
        // The sets of each directory, in the order of their first.
        let mut by_dir: Vec<(&[String], Vec<&Twins>)> = Vec::new();
        for set in &sets {
            match by_dir.iter_mut().find(|(dir, _)| *dir == set.dir) {
                Some((_, of_dir)) => of_dir.push(set),
                None => by_dir.push((set.dir, vec![set])),
            }
        }
        for (rel, of_dir) in by_dir {
            let dir = dest_path(rel);
            if let Some([a, b]) = taken_for_one(dst, &dir, &of_dir)? {
                return Err(plan::twins_refusal(
                    &rules,
                    [&source_path(a), &source_path(b)],
                    &dst.show(&dir),
                ));
            }
        }
    }
    // Last: the probe makes a link, which no failing check may leave behind.
    if let Some(link) = plan::first_link(&top, &items, &source_path)
        && let Some(cause) = dst.probe_links(&nearest_dir(dst, dest)?)?
    {
        return Err(plan::link_refusal(&rules, &link, &cause));
    }
    let target = single.as_ref().map_or(dest, |(target, _)| target);
    let what_moves = dst.describe(&src.show(from), &dst.show(target));
    let announcement = format!("{what_moves}: {}", total(&top, &items));
    // A copy with no bytes has nothing to count: its announcement is the whole report.
    let bytes = byte_total(&top, &items);
    let task = if bytes == 0 {
        progress.message(&announcement);
        None
    } else {
        progress.debug(&announcement);
        Some(progress.task(what_moves, Total::Bytes(bytes)))
    };
    // What the files have moved so far, as they are written; a file that grew since the walk does not pass the total.
    let mut so_far = 0u64;
    let mut moved = |chunk: u64| {
        if let Some(task) = &task {
            so_far = so_far.saturating_add(chunk);
            task.set(so_far.min(bytes));
        }
    };
    for note in plan::time_notes(&rules, &top, &items, &created, &source_path) {
        progress.warn(&note);
    }
    match placed {
        Place::Root(source) => {
            let mut dirs = Vec::new();
            let mut unshown = Vec::new();
            let mut fill = || {
                dirs.extend(enter_dir(dst, dest, true, &what, source, &mut unshown)?);
                for item in &items {
                    let to = dest_path(&item.rel);
                    dirs.extend(put_item(
                        src,
                        dst,
                        &item.kind,
                        &src.join_all(from, &item.rel),
                        &to,
                        &mut moved,
                        &mut unshown,
                    )?);
                }
                Ok(())
            };
            let filled: Result<()> = fill();
            match filled {
                Ok(()) => finish(dst, dirs, true, unshown, progress)?,
                // The directories made so far still get their modes.
                Err(error) => {
                    return Err(match finish(dst, dirs, false, unshown, progress) {
                        Ok(()) => error,
                        Err(also) => error.with_step_naming(&also, |inner| {
                            format!("finishing the directories it filled failed as well ({inner})")
                        }),
                    });
                }
            }
        }
        Place::At | Place::Inside => {
            if let Some(dir) = dst.parent(target) {
                create_dir(dst, &dir, None)?;
            }
            // A file or a link: no directory for `unshown`.
            put_item(src, dst, &top, from, target, &mut moved, &mut Vec::new())?;
        }
    }
    if let Some(task) = task {
        task.finish();
    }
    Ok(())
}
