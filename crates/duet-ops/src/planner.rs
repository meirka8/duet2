// SPDX-License-Identifier: MIT
//! [`plan_copy`] — T-5.1.1's async, cancellable source walk (design.md
//! §9.3: "A job is a `Plan`... produced by walking the source set. Planning
//! is itself async and cancellable and produces the totals (files, bytes)
//! that make honest progress possible.").
//!
//! T-2.3.1 already delivered [`Plan`]/[`Step`]'s data shape (see
//! [`crate::plan`]'s own doc comment); this module is the walk that
//! actually produces one, by descending through [`duet_vfs::FileSystem`]
//! (never `std::fs` directly -- see this crate's `Cargo.toml` for why).
//!
//! # Scope cuts made here, disclosed rather than silently assumed
//!
//! T-5.1.1's own AC ("planning 100k files completes in ≤ 2s... a plan is
//! serialisable") doesn't require everything design.md §9.3's "Planning"
//! paragraph mentions in the same breath -- some of that prose maps to
//! later, separately-scoped tasks:
//!
//! - **Always [`Step::CopyFile`], never [`Step::Reflink`].** Deciding
//!   *whether* a reflink applies (same filesystem, backend advertises
//!   `Caps::REFLINK`) is the copy-strategy ladder's job (T-5.1.4, design.md
//!   §9.3's "Copy strategy ladder" section, its own dedicated task) --
//!   folding that probe into the walk here would mean a second `stat`-class
//!   call per destination purely to pick a `Step` variant the executor
//!   could just as easily reinterpret at execution time from `Caps` it
//!   already has to consult anyway.
//! - **No destination conflict pre-check**, so every emitted step's
//!   `conflict` field is `None`. [`Step`]'s own doc comment establishes
//!   this is a safe, well-defined state ("the executor still has to
//!   re-check immediately before acting" regardless of what the planner
//!   found), and T-5.1.9 ("Conflict resolution engine") is the task that
//!   actually owns interactive conflict handling. Adding a `stat` per
//!   destination here would double this walk's I/O for a signal the
//!   executor already has to reverify at execution time anyway -- exactly
//!   the kind of budget risk that would jeopardize the ≤2s/100k-files AC
//!   for a result nothing downstream can trust unconditionally.
//!
//! # Entries that are neither a directory nor a regular file (FR-OPS-01)
//!
//! Nothing in the source set is left out without a step that says so --
//! see [`non_regular_step`], shared with [`crate::mover`]:
//!
//! - **A symlink is recreated, never followed.** It becomes a
//!   [`Step::Symlink`] carrying the source link's own text (relative,
//!   dangling, pointing at a directory: all the same to it), so the copy
//!   holds a link and not a second copy of whatever the link pointed at.
//!   The walk lists with `follow_symlinks: false` and only ever descends
//!   into a real directory, so a link to a directory is one step and
//!   cannot lead the walk out of the source tree or around a loop.
//! - **A fifo, socket or device node is not copied, and is reported.** It
//!   becomes a [`Step::Skip`] whose reason ends up in the job's report.
//!   There is no faithful way to copy one, and saying nothing (what this
//!   module did until the Gate G3 audit) made the job claim a complete
//!   copy it had not made.
//!
//! Both kinds are barrier steps, so like `SetMeta` and `Link` they are
//! emitted after the walk rather than between the `CopyFile`s they would
//! otherwise split into separate batches.
//!
//! A recreated link gets no `SetMeta` of its own. `FileSystem::set_meta`
//! follows a link in places (Linux has no `lchmod`, so `LocalFs`'s mode
//! change lands on whatever the link points at), and a plan must never
//! aim a metadata write at a link for that reason: it would alter a file
//! outside the copy. So the copy of a link has a fresh timestamp and the
//! copying user as its owner (`documentation/known_issues.md`).
//!
//! # Items with the same name
//!
//! Every top-level source goes into `dest_dir` under its own name (but for a
//! single one that is given a new name, [`Target`]). From a
//! panel listing one folder the names are distinct; from a flat list --
//! Find Files results fed to a panel, the branch view -- they need not be:
//! `a/mod.rs`, `b/mod.rs` and `c/mod.rs` all want `dest_dir/mod.rs`.
//! Planned naively, each would replace the one before it (with "overwrite
//! all"), and in a move each source would be removed after its copy: one
//! file survives out of three. Under "ask", the prompt would compare a file
//! with one the same job had written a moment earlier.
//!
//! So the second and later items that want a name already taken are
//! renamed here, at plan time, with the numbering `AutoRename` uses:
//! `mod.rs`, `mod (2).rs`, `mod (3).rs` ([`top_level_destinations`]). Plan
//! time is the right place: every step that concerns the item -- the copy,
//! its `Verify`, its `SetMeta`, the `CreateDir`s and copies of a directory's
//! whole subtree, the gated `Remove` of a move -- is built from the renamed
//! destination, and the plan is journaled whole in `JobStarted`, so a
//! resume or a re-run, which only ever run steps of this plan, can never
//! pick a different name. The plan lists each rename ([`Plan::renamed`]:
//! the count for a dialog), and the job's report lists each renamed item
//! that was carried over, with the sentence to show.
//!
//! - **Directories** are renamed too, never merged: merging `a/src/` and
//!   `b/src/` would interleave two trees and then collide on every file the
//!   two have in common. `b/src/` becomes `src (2)/`, whole.
//! - **A file and a directory** of the same name: the later one is renamed,
//!   whichever kind it is. So is a symlink or a special file.
//! - **Only the top level is renamed.** Below it, every entry of one
//!   directory has a distinct name already, and distinct top-level names
//!   give disjoint subtrees.
//! - A destination that already existed before the job is not this job's
//!   business to rename: the first item that wants it goes through the
//!   ordinary conflict policy, unchanged. The executor refuses, as a
//!   backstop, to overwrite anything the job itself wrote, whatever the
//!   policy (`crate::executor`, "A job never overwrites its own output"):
//!   that covers what a plan cannot see, such as `README.md` and
//!   `readme.md` meeting on a filesystem that ignores case.
//! - **Files out of an archive** are copied in another order, without what is
//!   protected by an unknown password, without links that lead out of the copy,
//!   and with a mode under the umask: see `foreign`.

mod foreign;

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{EntryKind, ErrorKind, MetaPatch, Metadata, VPath, VfsError};
use duet_vfs::{FileSystem, ListFields, ListOpts, Mode};
use futures_util::StreamExt;

use crate::anchor::AnchorBuilder;
use crate::conflict::ConflictPolicy;
use crate::destination::{Destination, OtherDrive, ShownFolder, Target};
use crate::job::JobKind;
use crate::plan::{Plan, PlanOptions, SameNameRename};
use crate::step::{Step, VerifyAlgorithm};

/// A cheaply cloneable flag a caller uses to ask an in-progress
/// [`plan_copy`] walk to stop.
///
/// Mirrors `duet-index`'s `DirSizeService`/`SizeHandle` cancellation shape
/// (`Arc<AtomicBool>`, polled between syscalls, "stops within a handful of
/// syscalls of the request" -- see `duet_index::size_service`'s own doc
/// comment) rather than introducing `tokio-util`'s `CancellationToken`: no
/// crate in this workspace depends on `tokio-util` directly today (it's
/// present only transitively), and a plain atomic flag is simpler and
/// already-precedented for exactly this "cooperative, checked-between-
/// -syscalls" cancellation style. [`plan_copy`] checks it before every
/// `read_dir` chunk and before every top-level source, not just once at
/// the start -- the same promptness contract, adapted from a dedicated
/// walker thread to an `.await`-driven walk that shares whatever
/// executor/worker the caller runs it on.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        CancelToken(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Why [`plan_copy`] didn't produce a [`Plan`].
#[derive(Debug)]
pub enum PlannerError {
    /// `cancel`'s [`CancelToken::cancel`] was called before the walk
    /// finished. Not a `Vfs` error: the walk didn't fail, the caller asked
    /// it to stop.
    Cancelled,
    /// A `stat`/`read_dir` call against `fs` failed.
    Vfs(Box<VfsError>),
    /// One of `sources` has no file name component (e.g. a mount root) --
    /// there's no basename to join onto `dest_dir`, so this source can't
    /// be placed in the destination tree at all.
    NoFileName(VPath),
    /// T-5.3.1: `duet_platform::trash::resolve_trash_destination` couldn't
    /// resolve a trash destination for `target` -- carries a pre-formatted
    /// `message` (that resolver's own `TrashError::to_string()`) rather
    /// than the error type itself, so this crate doesn't need
    /// `duet-platform` as more than the one call site
    /// (`crate::deleter::plan_delete`) that constructs this variant.
    Trash { target: VPath, message: String },
    /// `source` and its would-be destination `dest` are the same file or
    /// directory: the same `(dev, ino)`, reached through the same path, a
    /// second hardlink or a bind mount. Copying or moving an entry onto
    /// itself is refused at plan time, as Total Commander does ("cannot
    /// copy a file onto itself"): with an overwrite answer, a cross-mount
    /// move would copy the entry onto itself and then remove the only
    /// copy. Boxed to keep `PlannerError` small.
    SameFile {
        source: Box<VPath>,
        dest: Box<VPath>,
    },
    /// The folder `folder` is to go to `dest`, which is that folder or in it
    /// (`crate::destination`).
    IntoItself {
        folder: Box<VPath>,
        dest: Box<VPath>,
    },
    /// Something is mounted in `folder`, at `mount` seen from there, or at the
    /// folder itself if that is empty: what is on it would go with the folder.
    /// `moved`: into another place, across drives, and not deleted.
    MountedInside {
        folder: Box<VPath>,
        mount: String,
        moved: bool,
    },
    /// The destination, or the folder it was to be made in, was there when the
    /// user chose it and is not now ([`crate::Target::starting_from`]).
    /// `replaced`: there is another one at its path, as when its drive was taken
    /// out and that is the empty folder it was mounted on. `was` and `now`: which
    /// one, if that is known. `other_drive`: what is there is not on the same one.
    DestinationGone {
        folder: Box<VPath>,
        replaced: bool,
        was: Option<Box<ShownFolder>>,
        now: Option<Box<ShownFolder>>,
        other_drive: Option<OtherDrive>,
    },
    /// Something is to be copied out of `archive` to `dest`, which is that
    /// archive, or one around it, under this or another name.
    OverItsArchive {
        archive: Box<VPath>,
        dest: Box<VPath>,
    },
}

pub(crate) use foreign::{PASSWORD_PROTECTED, Passwords, left_out, refuse_move_out, unchecked};

/// Refuses to remove `folders` with all in them if anything is mounted there,
/// see [`PlannerError::MountedInside`]: nobody means to empty a drive by
/// deleting a folder around it. Refused too if that cannot be told: a move across
/// drives has no other check.
pub(crate) async fn refuse_mounted(
    fs: &dyn FileSystem,
    folders: &[VPath],
    moved: bool,
    cancel: &CancelToken,
) -> Result<(), PlannerError> {
    for folders in folders.chunks(256) {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let found = fs.mount_inside(folders).await.map_err(PlannerError::Vfs)?;
        if let Some((index, mount)) = found {
            let at = &folders[index];
            if mount.is_empty() && matches!(fs.stat(at, false).await, Ok(meta) if !meta.is_dir()) {
                let why = "another file is mounted on this one. Unmount it first; nothing was \
                           changed";
                let e = VfsError::new(ErrorKind::Conflict, why).with_path(at.clone());
                return Err(PlannerError::Vfs(Box::new(e)));
            }
            return Err(PlannerError::MountedInside {
                folder: Box::new(folders[index].clone()),
                mount,
                moved,
            });
        }
    }
    Ok(())
}

/// Refuses to plan `source` onto `dest` when both name the same inode --
/// see [`PlannerError::SameFile`]. Only a top-level source is checked:
/// below it, an entry and its destination are the same inode only if
/// their parents already were, or if a second hardlink of a source file
/// already sits at exactly its destination path (not guarded; see
/// `known_issues.md`). A `dest` that does not exist, or cannot be
/// stat'ed, is left to the executor's own conflict handling. `lstat` on
/// both sides: a destination that is a symlink *to* the source is
/// replaced, not followed, by an overwrite.
///
/// On a drive that does not number its files the folders decide: in one folder
/// only two names that are both listed are two entries. If the folders cannot be
/// told apart either, the plan is refused too.
pub(crate) async fn refuse_same_file(
    fs: &dyn FileSystem,
    source: &VPath,
    source_meta: &Metadata,
    dest: &VPath,
) -> Result<(), PlannerError> {
    let same_file = || PlannerError::SameFile {
        source: Box::new(source.clone()),
        dest: Box::new(dest.clone()),
    };
    let (dev, mut ino) = (source_meta.dev, source_meta.ino);
    for _ in 0..SAME_FILE_TRIES {
        let Ok(dest_meta) = fs.stat(dest, false).await else {
            return Ok(());
        };
        match same_inode((dev, ino), (dest_meta.dev, dest_meta.ino)) {
            Some(false) if dev != dest_meta.dev => return Ok(()),
            Some(false) => {}
            Some(true) => return Err(same_file()),
            None => return without_numbers(fs, source, dest, same_file).await,
        }
        // FAT and exFAT give an entry another number when it is loaded
        // again, which can happen between the two answers. Two numbers are
        // two entries only if the first is still what it was.
        let now = match fs.entry_identity(source).await {
            Ok(id) => id.ino,
            // Gone since it was listed: the job reports it, like any other
            // item that is, and the rest goes on.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(PlannerError::Vfs(e)),
        };
        if now == ino {
            return Ok(());
        }
        ino = now;
    }
    Err(PlannerError::Vfs(Box::new(
        VfsError::new(
            ErrorKind::Retryable,
            "the drive did not say whether this is the same file as the one it would replace",
        )
        .with_path(source.clone()),
    )))
}

/// Whether `path` is in its folder written exactly so. `None`: the folder cannot
/// be listed.
async fn is_listed(fs: &dyn FileSystem, path: &VPath) -> Option<bool> {
    let (dir, name) = (path.parent()?, path.inner().file_name()?);
    let found = crate::recovery::siblings(fs, &dir, |n| n == name).await;
    Some(!found.ok()?.is_empty())
}

/// Whether `dest` is the entry `source` itself, in the same folder and written
/// in other case: where case does not count, a rename to it replaces nothing.
/// `false` if in doubt. (The number alone does not tell: a second hard link has
/// it too, and some drives give one to all files.)
async fn is_only_respelled(
    fs: &dyn FileSystem,
    source: &VPath,
    source_meta: &Metadata,
    dest: &VPath,
) -> bool {
    let (Some(old), Some(new)) = (source.inner().file_name(), dest.inner().file_name()) else {
        return false;
    };
    if old == new || old.to_lowercase() != new.to_lowercase() {
        return false;
    }
    let folders = source.parent().zip(dest.parent());
    !is_another(fs, (source, source_meta), dest, false).await
        && folders.and_then(|(a, b)| duet_vfs::local::same_folder(&a, &b)) == Some(true)
        && is_listed(fs, source).await == Some(true)
        && is_listed(fs, dest).await == Some(false)
}

/// How often [`refuse_same_file`] asks again because the source's number
/// changed while it compared.
const SAME_FILE_TRIES: usize = 16;

/// [`refuse_same_file`] where a number is missing: the folders decide.
async fn without_numbers(
    fs: &dyn FileSystem,
    source: &VPath,
    dest: &VPath,
    same_file: impl Fn() -> PlannerError,
) -> Result<(), PlannerError> {
    if source.mount() != dest.mount() {
        return Ok(());
    }
    let folders = source.parent().zip(dest.parent());
    match folders.and_then(|(a, b)| duet_vfs::local::same_folder(&a, &b)) {
        Some(false) => Ok(()),
        Some(true) if source.inner().file_name() == dest.inner().file_name() => Err(same_file()),
        Some(true)
            if is_listed(fs, source).await == Some(true)
                && is_listed(fs, dest).await == Some(true) =>
        {
            Ok(())
        }
        _ => {
            let message = format!(
                "this drive does not number its files, so it cannot be told whether {source} is \
                 the same file; nothing was done. Remove or rename one of the two first"
            );
            let e = VfsError::new(ErrorKind::Fatal, message).with_path(dest.clone());
            Err(PlannerError::Vfs(Box::new(e)))
        }
    }
}

/// Whether what is at `b` is certainly not `a`, which looked like `a_meta` a
/// moment ago, or is not there. `follow`: what a link leads to. As in
/// [`refuse_same_file`] two numbers count only if `a` still has its own.
pub(crate) async fn is_another(
    fs: &dyn FileSystem,
    (a, a_meta): (&VPath, &Metadata),
    b: &VPath,
    follow: bool,
) -> bool {
    let (dev, mut ino) = numbers(a_meta);
    for _ in 0..SAME_FILE_TRIES {
        let Ok(there) = fs.stat(b, follow).await else {
            return true;
        };
        if same_inode((dev, ino), numbers(&there)) != Some(false) {
            return false;
        }
        if dev != there.dev {
            return true;
        }
        let Ok(now) = fs.stat(a, follow).await else {
            return false;
        };
        if now.ino == ino {
            return true;
        }
        ino = now.ino;
    }
    false
}

pub(crate) fn numbers(meta: &Metadata) -> (Option<u64>, Option<u64>) {
    (meta.dev, meta.ino)
}

/// Whether two entries, given as device and number, are the same inode.
/// `None`: a number is missing (some FUSE drivers, a backend that reports
/// none), and nothing says that they are not.
pub(crate) fn same_inode(
    a: (Option<u64>, Option<u64>),
    b: (Option<u64>, Option<u64>),
) -> Option<bool> {
    let same = |a: Option<u64>, b: Option<u64>| Some(a? == b?);
    match (same(a.0, b.0), same(a.1, b.1)) {
        (Some(false), _) => Some(false),
        (Some(true), same_number) => same_number,
        (None, _) => None,
    }
}

/// A top-level source of a copy or move, with the destination the job gives
/// it and its own (`lstat`) metadata -- see [`top_level_destinations`].
pub(crate) struct TopLevel {
    pub(crate) source: VPath,
    pub(crate) dest: VPath,
    pub(crate) meta: Metadata,
    /// `Some(AutoRename)` for an item [`top_level_destinations`] renamed:
    /// the name is one the planner chose, so if something else takes it
    /// before the job gets there, the item moves on to the next free name
    /// rather than replace that -- whatever the job's policy. `None` (the
    /// job's policy) for an item that keeps its own name.
    pub(crate) conflict: Option<ConflictPolicy>,
}

/// Gives every top-level source of a copy or move its destination in
/// the destination: its own name (the only one can have been given another,
/// [`Destination::name`]), unless an earlier source of the job already
/// takes that name, in which case the next free `name (N).ext` (see the
/// module doc comment, "Items with the same name"). `verb` ("copied",
/// "moved") words the report's note for each renamed item.
///
/// - **Exact duplicates** of a source (the same path listed twice) are
///   planned once: it is one item, and a second copy of it under another
///   name is not what anyone asked for.
/// - **Free** means: no other source of the job has that name as its own
///   (so an item literally called `mod (2).rs` keeps its name and the
///   renamed one becomes `mod (3).rs`), no earlier item was given it, and
///   nothing by that name is in `dest_dir` now (`lstat`; on a filesystem
///   that ignores case, `MOD (2).rs` counts). Something that appears there
///   between planning and execution is an ordinary conflict.
/// - **The same-file refusal** ([`refuse_same_file`]) is applied to every
///   source's *own* name first, exactly as before renaming existed: a
///   source that already sits in `dest_dir` refuses the plan rather than
///   being renamed, so no destination of the job is ever one of its
///   sources. So does a folder that would go into itself
///   ([`Destination::refuse_into_itself`]).
pub(crate) async fn top_level_destinations(
    fs: &dyn FileSystem,
    sources: &[VPath],
    destination: &Destination,
    kind: JobKind,
    cancel: &CancelToken,
) -> Result<(Vec<TopLevel>, Vec<SameNameRename>), PlannerError> {
    let dest_dir = &destination.dir;
    let verb = match kind {
        JobKind::Move => "moved",
        _ => "copied",
    };
    let reserved: HashSet<&str> = sources
        .iter()
        .filter_map(|source| source.inner().file_name())
        .collect();
    let mut seen: HashSet<&VPath> = HashSet::new();
    let mut taken: HashSet<String> = HashSet::new();
    // Where the numbering of each name goes on from: a list of thousands
    // of `__init__.py` does not rescan `(2)`, `(3)`, ... for every one.
    let mut next_number: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut top_level = Vec::with_capacity(sources.len());
    let mut renamed = Vec::new();
    for source in sources {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        if !seen.insert(source) {
            continue;
        }
        let name = source
            .inner()
            .file_name()
            .ok_or_else(|| PlannerError::NoFileName(source.clone()))?;
        let name = destination.name.as_deref().unwrap_or(name);
        let requested = dest_dir
            .join(name)
            .map_err(|_| PlannerError::NoFileName(source.clone()))?;
        let meta = fs.stat(source, false).await.map_err(PlannerError::Vfs)?;
        let is_respelled =
            kind == JobKind::Move && is_only_respelled(fs, source, &meta, &requested).await;
        if !is_respelled {
            refuse_same_file(fs, source, &meta, &requested).await?;
        }
        destination.refuse_into_itself(fs, source, &meta).await?;
        let keeps_own_name = !taken.contains(name);
        let dest = if taken.insert(name.to_string()) {
            requested
        } else {
            let (new_name, dest) =
                free_numbered_name(fs, dest_dir, name, &reserved, &taken, &mut next_number).await?;
            taken.insert(new_name.clone());
            renamed.push(SameNameRename {
                source: source.clone(),
                requested,
                dest: dest.clone(),
                note: format!(
                    "{source} was {verb} as \"{new_name}\": another item in this job is also \
                     named \"{name}\""
                ),
            });
            dest
        };
        let conflict = match (is_respelled, keeps_own_name) {
            // It only meets itself: nothing to ask, nothing to lose.
            (true, _) => Some(ConflictPolicy::Overwrite),
            (_, false) => Some(ConflictPolicy::AutoRename),
            _ => None,
        };
        top_level.push(TopLevel {
            source: source.clone(),
            dest,
            meta,
            conflict,
        });
    }
    Ok((top_level, renamed))
}

/// The first `name (N).ext` in `dest_dir` (N from 2, or from where the
/// last search for `name` stopped, `next_number`) that is free in
/// [`top_level_destinations`]' sense, and its path. There is no cap on
/// how many items may share a name; only a thousand numbered names found
/// already on disk make it give up.
async fn free_numbered_name(
    fs: &dyn FileSystem,
    dest_dir: &VPath,
    name: &str,
    reserved: &HashSet<&str>,
    taken: &HashSet<String>,
    next_number: &mut std::collections::HashMap<String, u32>,
) -> Result<(String, VPath), PlannerError> {
    let mut n = next_number.get(name).copied().unwrap_or(2);
    let mut on_disk = 0;
    loop {
        let candidate = crate::conflict::numbered_name(name, n);
        n += 1;
        if reserved.contains(candidate.as_str()) || taken.contains(&candidate) {
            continue;
        }
        let path = dest_dir
            .join(&candidate)
            .map_err(|_| PlannerError::NoFileName(dest_dir.clone()))?;
        match fs.stat(&path, false).await {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                next_number.insert(name.to_string(), n);
                return Ok((candidate, path));
            }
            Ok(_) => {
                on_disk += 1;
                if on_disk >= crate::executor::AUTO_RENAME_MAX_ATTEMPTS {
                    return Err(PlannerError::Vfs(Box::new(
                        VfsError::new(
                            ErrorKind::Fatal,
                            format!(
                                "no free name for another item named {name:?}: {on_disk} \
                                 numbered names are already taken in the destination"
                            ),
                        )
                        .with_path(dest_dir.clone()),
                    )));
                }
            }
            Err(e) => return Err(PlannerError::Vfs(e)),
        }
    }
}

/// One directory still to descend into: `source` is where to read entries
/// from, `dest` is where the `CreateDir` step for `source` already pointed
/// -- new entries found under `source` are joined onto `dest`, mirroring
/// the source tree's shape at the destination.
struct PendingDir {
    source: VPath,
    dest: VPath,
    /// See [`DeferredMeta::foreign`].
    foreign: bool,
}

/// A `CreateDir`/`CopyFile` step's index, destination, and source metadata,
/// recorded so its own `Step::SetMeta` follow-up can be deferred to the
/// very end of the plan (T-5.1.6) instead of interleaved right after it.
/// Two independent reasons this needs to be *every* entry, not just
/// directories:
/// - A directory's own timestamps would otherwise risk getting bumped
///   right back up the moment a child entry gets created inside it (every
///   `CopyFile`/`CreateDir` publish is itself a new directory entry, which
///   touches the parent directory's own mtime) -- deferring to the end,
///   after the whole subtree is populated, avoids that entirely.
/// - Interleaving a file's `SetMeta` immediately after its own `CopyFile`
///   would insert a barrier step between every pair of otherwise-
///   consecutive `CopyFile`s, destroying `execute`'s own copy-class
///   batching (T-5.1.3's "Concurrency model") -- a plan with `N` files
///   would run at effective concurrency 1 instead of `execute`'s actual
///   `concurrency` bound, since `SetMeta` is a barrier step, not
///   copy-class. Keeping every `CopyFile`/`CreateDir` step run
///   uninterrupted, with all `SetMeta` steps appended after the walk
///   finishes, preserves the exact batching shape this crate already had
///   before T-5.1.6 (order among the deferred `SetMeta` steps themselves
///   doesn't matter -- see [`metadata_to_patch`]'s own doc comment).
struct DeferredMeta {
    step_index: u32,
    dest: VPath,
    meta: Metadata,
    /// Its metadata is somebody else's (`ContentTraits::foreign_metadata`).
    foreign: bool,
}

/// The well-known xattr names POSIX ACLs and the SELinux label live under
/// on Linux -- duplicated from `duet_vfs::local::meta`'s own (private)
/// constants of the same name, per this codebase's existing convention of
/// duplicating small, load-bearing naming primitives per-crate rather than
/// exporting a backend implementation detail across the VFS abstraction
/// boundary (see e.g. `executor::partial_file_name`'s own precedent).
pub(crate) const ACL_ACCESS_XATTR: &str = "system.posix_acl_access";
const SELINUX_XATTR: &str = "security.selinux";

/// Builds the `MetaPatch` a follow-up [`Step::SetMeta`] step uses to bring
/// a freshly-created destination's metadata in line with `source_meta`
/// (T-5.1.6, design.md §9.3's metadata list: mode, xattrs, POSIX ACLs,
/// SELinux label, timestamps, ownership -- content itself is already
/// handled by whichever `CopyFile`/`Reflink`/`CreateDir` step this
/// follows). Ownership is always included when known (`uid`/`gid`), even
/// though it will commonly no-op under `EPERM` for an unprivileged
/// process -- `duet_vfs::local::meta::set_meta` already degrades that
/// gracefully (T-5.1.6's own fix there), which is exactly design.md's
/// "then ownership if privileged" framing: attempt, don't pre-check.
///
/// If the source has no access list, the copy is not to have one either: it may
/// have got one from its folder, which lets in somebody the source does not. (Any
/// other attribute that the source does not have is left: finding it would need a
/// `listxattr` for each entry. So is a folder's own list for what is made in it.)
pub(crate) fn metadata_to_patch(source_meta: &Metadata) -> MetaPatch {
    let mut set_xattrs = source_meta.xattrs.clone().unwrap_or_default();
    if let Some(acl) = &source_meta.acl {
        set_xattrs.insert(ACL_ACCESS_XATTR.to_string(), acl.clone());
    }
    if let Some(label) = &source_meta.selinux_label {
        set_xattrs.insert(SELINUX_XATTR.to_string(), label.clone().into_bytes());
    }
    MetaPatch {
        mode: source_meta.mode,
        uid: source_meta.uid,
        gid: source_meta.gid,
        modified: source_meta.modified,
        accessed: source_meta.accessed,
        set_xattrs,
        remove_xattrs: match source_meta.acl {
            Some(_) => Vec::new(),
            None => vec![ACL_ACCESS_XATTR.to_string()],
        },
    }
}

/// Which operation is carrying an entry across -- it only chooses the
/// wording of a [`Step::Skip`]'s reason, so the report says what actually
/// became of the entry ("not copied" / "left where it is").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Carry {
    Copy,
    /// A move to another filesystem. (A move within one is a rename, which
    /// carries every kind of entry and never needs this.)
    MoveAcrossDevices,
}

/// The one step a copy or cross-device move plans for `source` when it is
/// neither a directory nor a regular file: a [`Step::Symlink`] that
/// recreates a symlink at `dest` with the same stored text, or a
/// [`Step::Skip`] for everything that cannot be carried over (see the
/// module doc comment). Never nothing.
pub(crate) fn non_regular_step(source: &VPath, dest: VPath, meta: &Metadata, carry: Carry) -> Step {
    let what = match meta.kind {
        EntryKind::Symlink => match &meta.symlink_target {
            Some(target) => {
                return Step::Symlink {
                    target: target.clone(),
                    link_path: dest,
                    depends_on: None,
                };
            }
            None => "symbolic link whose target could not be read as text",
        },
        EntryKind::Fifo => "named pipe (fifo)",
        EntryKind::Socket => "socket",
        EntryKind::BlockDevice => "block device",
        EntryKind::CharDevice => "character device",
        EntryKind::Unknown => "entry of a type the filesystem does not report",
        EntryKind::Directory | EntryKind::File => {
            unreachable!("directories and regular files are planned by the walk itself")
        }
    };
    let rule = match (meta.kind, carry) {
        (EntryKind::Symlink, _) => "it cannot be recreated",
        (_, Carry::Copy) => "special files are not copied",
        (_, Carry::MoveAcrossDevices) => "special files are not moved to another filesystem",
    };
    let fate = match carry {
        Carry::Copy => "left out of the copy",
        Carry::MoveAcrossDevices => "left where it is",
    };
    Step::Skip {
        path: source.clone(),
        reason: format!("{what}: {rule}; {fate}"),
    }
}

/// A `CopyFile` step recorded so a *later* occurrence of the same source
/// inode can be linked to it instead of copied again (T-5.1.7); recorded
/// but not yet emitted as a `Step::Link`, since the second occurrence
/// (like every other `SetMeta`) is deferred to the end of the plan --
/// see [`DeferredLink`]'s own doc comment.
struct DeferredLink {
    /// This occurrence itself, in the source tree.
    entry_source: VPath,
    /// The already-planned `CopyFile` destination this hardlinks to.
    source: VPath,
    /// This occurrence's own destination.
    dest: VPath,
    /// The `source` `CopyFile` step's own index, so the eventual
    /// `Step::Link` can gate on it (T-5.1.5's dependency-gating
    /// mechanism) — never attempt a hardlink against a copy that failed.
    depends_on: u32,
}

/// design.md §9.3's `HashMap<(dev, ino), VPath>` for hardlink-graph
/// preservation within a job (T-5.1.7): "the second occurrence of an
/// inode becomes a `Link` step rather than a second copy" -- preserving
/// e.g. an rsnapshot backup tree's link structure instead of silently
/// exploding it into independent copies.
///
/// **Bounded by construction** (this task's own AC: "memory for the inode
/// map is bounded"): [`HardlinkGraph::insert`] only ever records an entry
/// with `nlink > 1` -- a file with exactly one link, by definition, can
/// never have a second occurrence anywhere else in the source set, so
/// tracking it would only ever grow the map without ever being looked up
/// again. In a real-world source tree the overwhelming majority of files
/// have `nlink == 1`; only genuine hardlink farms (an rsnapshot tree,
/// this task's own named example) grow this map to any meaningful size,
/// and even then it's bounded by the count of *distinct multiply-linked
/// inodes*, not the total file count.
///
/// **Reported** (the AC's other half): every `Step::Link` this graph
/// causes to be emitted is counted, same as any other step, by
/// [`crate::plan::Plan::compute_totals`] into
/// [`crate::plan::PlanTotals::hardlinks_preserved`] -- the number this
/// task's own dedup work actually surfaces to a caller/report.
/// `pub(crate)`, reused as-is by [`crate::mover`]'s own cross-device walk
/// -- the graph's semantics don't depend on which planner is driving it.
#[derive(Default)]
pub(crate) struct HardlinkGraph {
    seen: std::collections::HashMap<LinkKey, (VPath, u32)>,
}

/// Device, inode, size, time of the last write.
type LinkKey = (u64, u64, u64, Option<duet_types::Timestamp>);

impl HardlinkGraph {
    /// `Some((dev, ino))` only for entries that could possibly collide with
    /// another later in the walk -- `nlink <= 1` (or an unknown dev/ino,
    /// e.g. a backend that can't report inode identity) never can, and is
    /// deliberately excluded so [`insert`](Self::insert) never grows the
    /// map for them. Size and time as well, because a FUSE driver can give
    /// every file one number: a link in place of another file's copy would
    /// lose that file once a move deletes its source. (Links for which they
    /// differ are copied apart.)
    fn key(meta: &Metadata) -> Option<LinkKey> {
        if meta.nlink.unwrap_or(1) <= 1 {
            return None;
        }
        Some((meta.dev?, meta.ino?, meta.size, meta.modified))
    }

    /// If `meta`'s inode has already been recorded (a hardlink to a file
    /// this walk already planned to copy), returns that first copy's
    /// destination and `CopyFile` step index -- the caller should emit a
    /// deferred [`Step::Link`] to it instead of copying `meta`'s entry
    /// again. `None` for a first occurrence (including every `nlink <= 1`
    /// file, which can never collide) — the caller proceeds with its
    /// normal `Step::CopyFile` and should call [`insert`](Self::insert)
    /// with the step it just planned.
    pub(crate) fn lookup(&self, meta: &Metadata) -> Option<(VPath, u32)> {
        let key = Self::key(meta)?;
        self.seen.get(&key).cloned()
    }

    /// Records `dest`/`step_index` as the first-seen copy of `meta`'s
    /// inode, if it could ever be linked to again (`nlink > 1`) — a no-op
    /// otherwise, which is exactly what keeps this map's size bounded (see
    /// the struct's own doc comment).
    pub(crate) fn insert(&mut self, meta: &Metadata, dest: VPath, step_index: u32) {
        if let Some(key) = Self::key(meta) {
            self.seen.insert(key, (dest, step_index));
        }
    }
}

/// The mode a `CreateDir` for the folder `meta` is to have, until the `SetMeta`
/// after the last file. (A foreign one is in the right group from the start.)
fn made_with(foreign: bool, umask: u32, meta: &Metadata) -> Option<u32> {
    match foreign {
        true => Some(foreign::folder_mode(umask, meta)),
        false => folder_made_with(meta),
    }
}

/// Like [`crate::plan::made_with`]: nobody is to look into the copy of a folder who
/// may not in the end, also if the job is killed. Its owner fills it.
pub(crate) fn folder_made_with(meta: &Metadata) -> Option<u32> {
    meta.mode.map(|mode| match meta.acl {
        Some(_) => 0o700,
        None => Mode::new(mode).folder_until_it_is_set().bits(),
    })
}

/// Walks `sources` (each copied as a child of `dest`, or the only one to the
/// new name it is ([`Target`]); else keeping its own
/// basename -- exactly what F5 does with a panel's current selection) and
/// returns the materialised, totalled [`Plan`] a `JobKind::Copy` job would
/// run. Async and cancellable per design.md §9.3 -- see [`CancelToken`].
///
/// Iterative (an explicit [`VecDeque`] work queue), not recursive: mirrors
/// `duet-vfs`'s own traversal helpers and `duet-index`'s size walker, both
/// deliberately non-recursive so a pathologically deep tree can't blow the
/// stack -- doubly relevant here since a naively-recursive `async fn`
/// calling itself doesn't even compile without manual boxing at every
/// level (an unbounded-size future), which an explicit queue sidesteps
/// entirely.
pub async fn plan_copy(
    fs: &dyn FileSystem,
    sources: &[VPath],
    dest: impl Into<Target<'_>>,
    options: PlanOptions,
    cancel: &CancelToken,
) -> Result<Plan, PlannerError> {
    // Nothing writes into another mount yet, and a job that cannot run
    // should not be journalled. This line goes when something does (B10).
    let dest = dest.into();
    duet_vfs::local::local_path(dest.path).map_err(PlannerError::Vfs)?;
    let destination = Destination::new(fs, sources, dest, cancel).await?;

    let mut steps = destination.steps();
    let mut queue: VecDeque<PendingDir> = VecDeque::new();
    // T-5.1.6: every entry's own `SetMeta` is deferred to the very end of
    // the plan -- see `DeferredMeta`'s own doc comment for why.
    let mut deferred_meta: Vec<DeferredMeta> = Vec::new();
    // T-5.1.7: ditto for a second-and-later hardlinked occurrence's own
    // `Step::Link` -- see `DeferredLink`'s own doc comment.
    let mut deferred_links: Vec<DeferredLink> = Vec::new();
    let mut hardlinks = HardlinkGraph::default();
    // T-5.1.12: ditto for a freshly-copied file's own `Step::Verify`, when
    // `options.verify` is set -- `Verify` is a barrier step (not
    // copy-class) exactly like `SetMeta`/`Link`, so it gets the same
    // deferred-to-the-end treatment for the same batching-preservation
    // reason. `(source, dest, depends_on)`; never populated for a
    // hardlink-graph-deduped entry, since a `Link` step's destination is
    // definitionally byte-identical to its already-verified-or-not first
    // occurrence -- re-verifying it would be pure overhead for a
    // guaranteed match.
    let mut deferred_verify: Vec<(VPath, VPath, u32)> = Vec::new();
    // FR-OPS-01: the `Symlink`/`Skip` step of every entry that is neither
    // a directory nor a regular file, in discovery order -- deferred for
    // the same batching reason (see the module doc comment).
    let mut deferred_non_regular: Vec<Step> = Vec::new();
    // Those of an archive among them, and where they are in it.
    let mut foreign_links: Vec<(usize, VPath)> = Vec::new();
    let umask = duet_vfs::local::umask();
    // The folders this job works in and their devices, so the executor
    // can stop it if one is unmounted underneath it (`crate::anchor`).
    let mut anchors = AnchorBuilder::default();
    anchors.destination(fs, &destination.there).await;

    // Every top-level item's destination, with items of the same name
    // renamed apart (module doc comment, "Items with the same name").
    let (top_level, renamed) =
        top_level_destinations(fs, sources, &destination, JobKind::Copy, cancel).await?;
    let top_level_dests: Vec<VPath> = top_level.iter().map(|item| item.dest.clone()).collect();
    for TopLevel {
        source,
        dest,
        meta,
        conflict,
    } in top_level
    {
        let source = &source;
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        anchors.source(fs, source, &meta).await;
        let foreign = fs.content_traits(source).foreign_metadata;
        match meta.kind {
            EntryKind::Directory => {
                steps.push(Step::CreateDir {
                    dest: dest.clone(),
                    mode: made_with(foreign, umask, &meta),
                });
                deferred_meta.push(DeferredMeta {
                    step_index: (steps.len() - 1) as u32,
                    dest: dest.clone(),
                    meta,
                    foreign,
                });
                queue.push_back(PendingDir {
                    source: source.clone(),
                    dest,
                    foreign,
                });
            }
            EntryKind::File => {
                if let Some((link_source, link_depends_on)) = hardlinks.lookup(&meta) {
                    deferred_links.push(DeferredLink {
                        entry_source: source.clone(),
                        source: link_source,
                        dest,
                        depends_on: link_depends_on,
                    });
                } else {
                    steps.push(Step::CopyFile {
                        source: source.clone(),
                        dest: dest.clone(),
                        size: meta.size,
                        conflict,
                    });
                    let copy_step = (steps.len() - 1) as u32;
                    hardlinks.insert(&meta, dest.clone(), copy_step);
                    if options.verify {
                        deferred_verify.push((source.clone(), dest.clone(), copy_step));
                    }
                    deferred_meta.push(DeferredMeta {
                        step_index: copy_step,
                        dest,
                        meta,
                        foreign,
                    });
                }
            }
            _ => {
                if foreign {
                    foreign_links.push((deferred_non_regular.len(), source.clone()));
                }
                deferred_non_regular.push(non_regular_step(source, dest, &meta, Carry::Copy));
            }
        }
    }

    // T-5.1.6: full metadata (xattrs/ACL/SELinux label included), not just
    // mode -- this walk is the only place cheap enough to fetch it once
    // per entry; the executor's own conflict re-check doesn't re-stat the
    // source at all.
    let list_opts = ListOpts {
        fields: ListFields::all(),
        follow_symlinks: false,
    };

    while let Some(dir) = queue.pop_front() {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let foreign = dir.foreign;
        let mut chunks = fs.read_dir(&dir.source, list_opts);
        while let Some(chunk) = chunks.next().await {
            if cancel.is_cancelled() {
                return Err(PlannerError::Cancelled);
            }
            let entries = chunk.map_err(PlannerError::Vfs)?;
            for entry in entries {
                let source = dir
                    .source
                    .join(&entry.name)
                    .map_err(|_| PlannerError::NoFileName(dir.source.clone()))?;
                let dest = dir
                    .dest
                    .join(&entry.name)
                    .map_err(|_| PlannerError::NoFileName(dir.dest.clone()))?;
                match entry.metadata.kind {
                    EntryKind::Directory => {
                        steps.push(Step::CreateDir {
                            dest: dest.clone(),
                            mode: made_with(foreign, umask, &entry.metadata),
                        });
                        deferred_meta.push(DeferredMeta {
                            step_index: (steps.len() - 1) as u32,
                            dest: dest.clone(),
                            meta: entry.metadata,
                            foreign,
                        });
                        queue.push_back(PendingDir {
                            source,
                            dest,
                            foreign,
                        });
                    }
                    EntryKind::File => {
                        if let Some((link_source, link_depends_on)) =
                            hardlinks.lookup(&entry.metadata)
                        {
                            deferred_links.push(DeferredLink {
                                entry_source: source,
                                source: link_source,
                                dest,
                                depends_on: link_depends_on,
                            });
                        } else {
                            steps.push(Step::CopyFile {
                                source: source.clone(),
                                dest: dest.clone(),
                                size: entry.metadata.size,
                                conflict: None,
                            });
                            let copy_step = (steps.len() - 1) as u32;
                            hardlinks.insert(&entry.metadata, dest.clone(), copy_step);
                            if options.verify {
                                deferred_verify.push((source, dest.clone(), copy_step));
                            }
                            deferred_meta.push(DeferredMeta {
                                step_index: copy_step,
                                dest,
                                meta: entry.metadata,
                                foreign,
                            });
                        }
                    }
                    _ => {
                        let step = non_regular_step(&source, dest, &entry.metadata, Carry::Copy);
                        if foreign {
                            foreign_links.push((deferred_non_regular.len(), source));
                        }
                        deferred_non_regular.push(step);
                    }
                }
            }
        }
    }

    let mut arranged = foreign::arrange(fs, steps, cancel).await?;
    let mut steps = std::mem::take(&mut arranged.steps);
    let mut skipped = std::mem::take(&mut arranged.skipped);
    let now_at = |step: u32| arranged.now_at(step);

    if !foreign_links.is_empty() {
        let links = foreign::Links::new(&destination.dir, top_level_dests.iter());
        let mut lead_outside = Vec::new();
        for (checked, (at, source)) in foreign_links.into_iter().enumerate() {
            if checked % 64 == 0 {
                if cancel.is_cancelled() {
                    return Err(PlannerError::Cancelled);
                }
                tokio::task::yield_now().await;
            }
            if let Step::Symlink {
                target, link_path, ..
            } = &deferred_non_regular[at]
                && !links.stays_inside(link_path, target)
            {
                lead_outside.push((at, source));
            }
        }
        for (at, path) in lead_outside {
            deferred_non_regular[at] = Step::Skip {
                path,
                reason: "symbolic link that leads out of what is copied, or could: not made, \
                         since it would lead to something else here; left out of the copy"
                    .to_string(),
            };
        }
    }
    steps.append(&mut skipped);

    // FR-OPS-01: every symlink to recreate and every special file to
    // report, after all the directories they sit in have been planned.
    steps.append(&mut deferred_non_regular);

    // T-5.1.7: every deferred hardlink follow-up lands after the whole
    // walk too -- same reasoning as `SetMeta`'s own deferral (keeps every
    // `CopyFile` run unbroken for `execute`'s batching; a `Link` step is
    // just as much a barrier as `SetMeta` is).
    for link in deferred_links {
        let Some(depends_on) = now_at(link.depends_on) else {
            steps.push(Step::Skip {
                path: link.entry_source,
                reason: format!("hard link to {}, which is left out as well", link.source),
            });
            continue;
        };
        steps.push(Step::Link {
            source: link.source,
            dest: link.dest,
            original: Some(link.entry_source),
            depends_on: Some(depends_on),
        });
    }

    // T-5.1.12: ditto for every deferred `Verify` (FR-OPS-08, when
    // `options.verify` is set) -- same barrier/batching reasoning as
    // `SetMeta`/`Link` above. In the order of the copies: that of the data.
    if !arranged.is_as_it_was() {
        deferred_verify.sort_by_key(|&(_, _, copy_step)| now_at(copy_step));
    }
    for (source, dest, copy_step) in deferred_verify {
        let Some(depends_on) = now_at(copy_step) else {
            continue;
        };
        steps.push(Step::Verify {
            source,
            dest,
            algorithm: VerifyAlgorithm::Blake3,
            depends_on: Some(depends_on),
        });
    }

    // T-5.1.6: every `SetMeta` follow-up lands after the whole walk, once
    // -- see `DeferredMeta`'s own doc comment for why (directory mtimes,
    // and keeping every `CopyFile` run unbroken for `execute`'s batching).
    for entry in deferred_meta {
        let Some(depends_on) = now_at(entry.step_index) else {
            continue;
        };
        steps.push(Step::SetMeta {
            target: entry.dest,
            patch: match entry.foreign {
                true => foreign::patch(umask, &entry.meta),
                false => metadata_to_patch(&entry.meta),
            },
            depends_on: Some(depends_on),
        });
    }

    foreign::refuse_over_containers(fs, sources, &destination.dir, &steps, cancel).await?;

    let plan = Plan::new(steps, options)
        .with_anchors(anchors.finish())
        .with_roots(crate::plan::roots_of(sources, Some(&destination.there)))
        .with_first_made(destination.makes_first())
        .with_renamed(renamed)
        .with_recorded_roots(fs)
        .await;
    destination.confirm(plan).await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use duet_types::UnixPathBuf;
    use duet_vfs::LocalFs;
    use tempfile::TempDir;

    use super::*;
    use crate::step::StepKind;

    fn vpath_for(dir: &TempDir) -> VPath {
        VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap())
    }

    /// A named pipe at `path`. `mkfifo(1)` rather than a syscall crate:
    /// this crate has no other use for one, and coreutils is on every
    /// machine these tests run on.
    pub(crate) fn make_fifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo must be runnable");
        assert!(status.success(), "mkfifo {} failed", path.display());
    }

    /// A source removed while the job was being planned: that item fails
    /// when its turn comes, and the others are planned.
    #[tokio::test]
    async fn a_source_gone_meanwhile_does_not_stop_the_plan() {
        let dir = TempDir::new().unwrap();
        let at = |name: &str| vpath_for(&dir).join(name).unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let a = LocalFs.stat(&at("a"), false).await.unwrap();
        std::fs::remove_file(dir.path().join("a")).unwrap();
        let refused = refuse_same_file(&LocalFs, &at("a"), &a, &at("b")).await;
        assert!(refused.is_ok(), "{refused:?}");
    }

    #[tokio::test]
    async fn plans_a_three_file_directory_with_a_single_top_level_source() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(src.path().join("b.txt"), b"world!").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/c.txt"), b"x").unwrap();
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src)];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();

        let plan = plan_copy(&fs, &sources, &dest_dir, PlanOptions::default(), &cancel)
            .await
            .expect("planning must succeed");

        // 1 CreateDir for `src` itself + 1 for `sub`; 3 CopyFile (a.txt,
        // b.txt, sub/c.txt).
        assert_eq!(plan.totals.dirs, 2);
        assert_eq!(plan.totals.files, 3);
        assert_eq!(plan.totals.bytes, 5 + 6 + 1);

        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        let expected_root_dest = format!("{}/{src_name}", dst.path().to_str().unwrap());
        assert!(plan.steps.iter().any(|s| matches!(
            s,
            Step::CreateDir { dest, .. } if dest.inner().as_str() == expected_root_dest
        )));
        let expected_nested_dest = format!("{expected_root_dest}/sub/c.txt");
        assert!(plan.steps.iter().any(|s| matches!(
            s,
            Step::CopyFile { dest, size: 1, .. } if dest.inner().as_str() == expected_nested_dest
        )));
    }

    /// A driver can number all files alike: another file is not a link to
    /// the first one, or a move would lose it.
    #[test]
    fn files_that_only_share_a_number_are_not_hard_links() {
        let file = |size, secs| Metadata {
            size,
            modified: Some(duet_types::Timestamp::new(secs, 0)),
            dev: Some(1),
            ino: Some(7),
            nlink: Some(2),
            ..Metadata::minimal(EntryKind::File)
        };
        let mut links = HardlinkGraph::default();
        links.insert(
            &file(5, 100),
            VPath::local(duet_types::UnixPathBuf::new("/dst/a").unwrap()),
            0,
        );
        assert!(links.lookup(&file(5, 100)).is_some());
        assert!(links.lookup(&file(6, 100)).is_none());
        assert!(links.lookup(&file(5, 101)).is_none());
    }

    /// T-5.1.7's own AC, verbatim: "copying an rsnapshot-style tree
    /// preserves link counts." `a.txt` and `hardlink_to_a.txt` are the
    /// same inode (two names for one file, exactly what an rsnapshot
    /// backup tree's dedup produces); `b.txt` is an unrelated, genuinely
    /// distinct file. The plan must contain exactly one `CopyFile` (for
    /// whichever of the two hardlinked names is encountered first) and one
    /// `Step::Link` (for the other) -- not two `CopyFile`s -- and, after
    /// actually running the plan, the two destination names must resolve
    /// to the same inode with `nlink == 2`, exactly mirroring the source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plans_and_executes_an_rsnapshot_style_hardlinked_pair() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"shared content").unwrap();
        std::fs::hard_link(
            src.path().join("a.txt"),
            src.path().join("hardlink_to_a.txt"),
        )
        .unwrap();
        std::fs::write(src.path().join("b.txt"), b"unrelated").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_copy(
            &*fs,
            &[vpath_for(&src)],
            &vpath_for(&dst),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .expect("planning must succeed");

        let copy_count = plan
            .steps
            .iter()
            .filter(|s| matches!(s.kind(), StepKind::CopyFile))
            .count();
        let link_count = plan
            .steps
            .iter()
            .filter(|s| matches!(s.kind(), StepKind::Link))
            .count();
        assert_eq!(
            copy_count, 2,
            "one CopyFile for a.txt/hardlink_to_a.txt (whichever comes first) plus one \
             for the unrelated b.txt"
        );
        assert_eq!(
            link_count, 1,
            "the second occurrence of the shared inode must become a Link, not a second copy"
        );
        assert_eq!(plan.totals.hardlinks_preserved, 1);
        assert_eq!(
            plan.totals.files, 3,
            "still 3 files total (2 copies + 1 link)"
        );

        let journal = crate::journal::Journal::open(crate::job::JobId(1), state.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let control = crate::executor::ExecutionControl::new();
        let report = crate::executor::execute(
            fs,
            crate::job::JobId(1),
            crate::job::JobKind::Copy,
            plan,
            journal,
            2,
            tx,
            control,
            None,
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        let dst_a = dst.path().join(src_name).join("a.txt");
        let dst_link = dst.path().join(src_name).join("hardlink_to_a.txt");
        use std::os::unix::fs::MetadataExt;
        let a_meta = std::fs::metadata(&dst_a).unwrap();
        let link_meta = std::fs::metadata(&dst_link).unwrap();
        assert_eq!(
            a_meta.ino(),
            link_meta.ino(),
            "both destination names must resolve to the same inode"
        );
        assert_eq!(a_meta.nlink(), 2, "link count must survive the copy");
        assert_eq!(
            std::fs::read_to_string(&dst_link).unwrap(),
            "shared content"
        );
    }

    #[tokio::test]
    async fn a_single_top_level_file_source_produces_one_copyfile_step() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("only.txt"), b"12345").unwrap();
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src).join("only.txt").unwrap()];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();

        let plan = plan_copy(&fs, &sources, &dest_dir, PlanOptions::default(), &cancel)
            .await
            .expect("planning must succeed");

        assert_eq!(
            plan.steps.len(),
            2,
            "CopyFile plus its own follow-up SetMeta (T-5.1.6)"
        );
        assert!(matches!(plan.steps[0].kind(), StepKind::CopyFile));
        assert!(matches!(plan.steps[1].kind(), StepKind::SetMeta));
        assert_eq!(
            plan.totals,
            crate::plan::PlanTotals {
                dirs: 0,
                files: 1,
                bytes: 5,
                hardlinks_preserved: 0,
            }
        );
    }

    #[tokio::test]
    async fn every_emitted_step_leaves_conflict_unresolved() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"x").unwrap();
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src)];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();

        let plan = plan_copy(&fs, &sources, &dest_dir, PlanOptions::default(), &cancel)
            .await
            .unwrap();

        for step in &plan.steps {
            if let Step::CopyFile { conflict, .. } = step {
                assert_eq!(
                    *conflict, None,
                    "T-5.1.1's planner never pre-checks destinations for conflicts \
                     -- see the module doc comment's \"Scope cuts\" section"
                );
            }
        }
    }

    /// A symlink is one `Step::Symlink` carrying the link's own text. It
    /// is never a `CopyFile` (that would copy what it points at), and no
    /// `SetMeta` is ever aimed at it (a mode change through a link lands on
    /// the file it points at -- outside the copy).
    #[tokio::test]
    async fn a_symlink_is_planned_as_a_symlink_step_and_nothing_else_touches_it() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("real.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("real.txt", src.path().join("link_to_real.txt")).unwrap();
        let dst = TempDir::new().unwrap();

        let plan = plan_copy(
            &LocalFs,
            &[vpath_for(&src)],
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();

        let links: Vec<&Step> = plan
            .steps
            .iter()
            .filter(|s| matches!(s.kind(), StepKind::Symlink))
            .collect();
        let [
            Step::Symlink {
                target,
                link_path,
                depends_on: None,
            },
        ] = links.as_slice()
        else {
            panic!("exactly one ungated Symlink step expected: {links:?}");
        };
        assert_eq!(target, "real.txt");
        assert!(link_path.inner().as_str().ends_with("/link_to_real.txt"));

        for step in &plan.steps {
            let touched = match step {
                Step::CopyFile { source, .. } => source,
                Step::SetMeta { target, .. } => target,
                _ => continue,
            };
            assert!(
                !touched.inner().as_str().ends_with("link_to_real.txt"),
                "a link must not be copied through or have metadata applied: {step:?}"
            );
        }
        // 1 CreateDir (src itself), 1 CopyFile (real.txt), and the link,
        // which counts as an entry to carry over.
        assert_eq!(plan.totals.dirs, 1);
        assert_eq!(plan.totals.files, 2);
        assert_eq!(plan.totals.bytes, 7, "a link contributes no bytes");
        // After every CreateDir/CopyFile, so the copy batches stay whole.
        let last_copy_class = plan
            .steps
            .iter()
            .rposition(|s| matches!(s.kind(), StepKind::CreateDir | StepKind::CopyFile))
            .unwrap();
        let link_at = plan
            .steps
            .iter()
            .position(|s| matches!(s.kind(), StepKind::Symlink))
            .unwrap();
        assert!(link_at > last_copy_class);
    }

    /// Plans a copy of `sources` into `dst` and runs it for real.
    async fn copy_for_real(
        sources: &[VPath],
        dst: &TempDir,
        options: PlanOptions,
    ) -> (Plan, crate::job::JobReport) {
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = plan_copy(&*fs, sources, &vpath_for(dst), options, &CancelToken::new())
            .await
            .expect("planning must succeed");
        let journal = crate::journal::Journal::open(crate::job::JobId(1), state.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let report = crate::executor::execute(
            fs,
            crate::job::JobId(1),
            crate::job::JobKind::Copy,
            plan.clone(),
            journal,
            2,
            tx,
            crate::executor::ExecutionControl::new(),
            None,
        )
        .await;
        (plan, report)
    }

    /// The Gate G3 finding (FR-OPS-01), as the audit stated it: "copying a
    /// directory that holds a symlink produces the directory without the
    /// link, with `errors=0, skipped=0`".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_a_directory_recreates_the_symlink_inside_it() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("real.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("real.txt", src.path().join("link")).unwrap();
        let dst = TempDir::new().unwrap();

        let (_plan, report) = copy_for_real(&[vpath_for(&src)], &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        let copied = dst.path().join(src.path().file_name().unwrap());
        assert_eq!(std::fs::read(copied.join("real.txt")).unwrap(), b"content");
        let link = copied.join("link");
        assert!(
            std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()),
            "the copy reported success with nothing skipped, so the link must be there"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("real.txt")
        );
    }

    /// The same finding's second half: "fifos, sockets and device nodes are
    /// omitted the same way". They are not copied, and the report says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copying_a_directory_reports_the_special_files_it_leaves_out() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("real.txt"), b"content").unwrap();
        make_fifo(&src.path().join("pipe"));
        let _listener = std::os::unix::net::UnixListener::bind(src.path().join("sock")).unwrap();
        let dst = TempDir::new().unwrap();

        let (_plan, report) = copy_for_real(&[vpath_for(&src)], &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let copied = dst.path().join(src.path().file_name().unwrap());
        assert_eq!(std::fs::read(copied.join("real.txt")).unwrap(), b"content");
        for name in ["pipe", "sock"] {
            assert!(
                std::fs::symlink_metadata(copied.join(name)).is_err(),
                "{name} must not be approximated at the destination"
            );
            let source = src.path().join(name);
            assert!(
                report
                    .skipped
                    .iter()
                    .any(|skip| skip.path.inner().as_str() == source.to_str().unwrap()),
                "{name} was left out, so the report must list it: {:?}",
                report.skipped
            );
        }
    }

    fn is_symlink(path: &std::path::Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    }

    /// "The same target text": whatever the link says is what the copy
    /// says -- relative, climbing out of the tree, absolute, dangling, or
    /// written in a way a path type would have tidied up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copied_symlinks_keep_their_exact_text_whatever_it_is() {
        let src = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("precious.txt"), b"precious").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/real.txt"), b"content").unwrap();
        let absolute = outside.path().join("precious.txt");
        let targets: Vec<(&str, String)> = vec![
            ("relative", "sub/real.txt".to_string()),
            ("sub/climbing", "../sub/real.txt".to_string()),
            ("absolute", absolute.to_str().unwrap().to_string()),
            ("dangling", "no/such/file".to_string()),
            ("dangling_absolute", "/no/such/file".to_string()),
            ("untidy", "sub//../sub/./real.txt".to_string()),
            ("trailing_slash", "sub/".to_string()),
        ];
        for (name, target) in &targets {
            std::os::unix::fs::symlink(target, src.path().join(name)).unwrap();
        }
        let dst = TempDir::new().unwrap();

        let (_plan, report) = copy_for_real(&[vpath_for(&src)], &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        let copied = dst.path().join(src.path().file_name().unwrap());
        for (name, target) in &targets {
            let link = copied.join(name);
            assert!(
                is_symlink(&link),
                "{name} must be a link at the destination"
            );
            assert_eq!(
                std::fs::read_link(&link).unwrap().to_str().unwrap(),
                target,
                "{name}"
            );
        }
        // The absolute link was recreated, not followed: what it points at
        // was neither copied nor touched.
        assert_eq!(
            std::fs::read(outside.path().join("precious.txt")).unwrap(),
            b"precious"
        );
        assert!(!copied.join("precious.txt").exists());
    }

    /// A link to a directory is a link: one entry at the destination, and
    /// the walk does not go through it -- not into a directory elsewhere,
    /// and not round a link that points back up its own tree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlink_to_a_directory_is_recreated_and_never_descended_into() {
        let src = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("big.bin"), vec![7u8; 4096]).unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/real.txt"), b"content").unwrap();
        std::os::unix::fs::symlink(outside.path(), src.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("sub", src.path().join("to_sub")).unwrap();
        std::os::unix::fs::symlink("..", src.path().join("sub/up")).unwrap();
        let dst = TempDir::new().unwrap();

        let (plan, report) = copy_for_real(&[vpath_for(&src)], &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(plan.totals.dirs, 2, "src and sub; no linked directory");
        assert_eq!(
            plan.totals.bytes, 7,
            "only sub/real.txt has content to copy"
        );
        assert_eq!(
            (report.files_completed, plan.totals.files),
            (4, 4),
            "one real file and three links, each done once and none followed"
        );

        let copied = dst.path().join(src.path().file_name().unwrap());
        for (name, target) in [
            ("elsewhere", outside.path().to_str().unwrap()),
            ("to_sub", "sub"),
            ("sub/up", ".."),
        ] {
            let link = copied.join(name);
            assert!(is_symlink(&link), "{name} must be a link, not a directory");
            assert_eq!(std::fs::read_link(&link).unwrap().to_str().unwrap(), target);
        }
        // Counted without following anything: the real file, once.
        let mut real_files = 0;
        let mut pending = vec![copied.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() {
                    real_files += 1;
                }
            }
        }
        assert_eq!(real_files, 1);
    }

    /// F5 with the cursor on a link: the link is what gets copied, whether
    /// or not it leads anywhere.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlink_selected_on_its_own_is_copied_as_a_link() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("real.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("real.txt", src.path().join("link")).unwrap();
        std::os::unix::fs::symlink("gone", src.path().join("dangling")).unwrap();
        let dst = TempDir::new().unwrap();

        let sources = [
            vpath_for(&src).join("link").unwrap(),
            vpath_for(&src).join("dangling").unwrap(),
        ];
        let (plan, report) = copy_for_real(&sources, &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(plan.steps.len(), 2, "two Symlink steps: {:?}", plan.steps);
        assert!(
            plan.steps
                .iter()
                .all(|s| matches!(s.kind(), StepKind::Symlink))
        );
        assert_eq!(
            std::fs::read_link(dst.path().join("link")).unwrap(),
            std::path::Path::new("real.txt")
        );
        assert_eq!(
            std::fs::read_link(dst.path().join("dangling")).unwrap(),
            std::path::Path::new("gone")
        );
        assert!(
            !dst.path().join("real.txt").exists(),
            "the link was copied, not what it points at"
        );
    }

    /// A name already taken at the destination is an ordinary conflict,
    /// settled by the job's policy like any other: skipped (and reported)
    /// by default, replaced under `Overwrite`, given a free name under
    /// `AutoRename`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlink_whose_name_is_taken_goes_through_the_jobs_conflict_policy() {
        use crate::conflict::ConflictPolicy;

        for policy in [
            ConflictPolicy::Skip,
            ConflictPolicy::Overwrite,
            ConflictPolicy::AutoRename,
        ] {
            let src = TempDir::new().unwrap();
            std::os::unix::fs::symlink("somewhere", src.path().join("link")).unwrap();
            let dst = TempDir::new().unwrap();
            let taken = dst.path().join("link");
            std::fs::write(&taken, b"already here").unwrap();

            let (_plan, report) = copy_for_real(
                &[vpath_for(&src).join("link").unwrap()],
                &dst,
                PlanOptions {
                    default_conflict: policy,
                    ..PlanOptions::default()
                },
            )
            .await;

            assert!(report.errors.is_empty(), "{policy:?}: {:?}", report.errors);
            match policy {
                ConflictPolicy::Skip => {
                    assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
                    assert_eq!(
                        report.skipped[0].path.inner().as_str(),
                        taken.to_str().unwrap()
                    );
                    assert_eq!(std::fs::read(&taken).unwrap(), b"already here");
                }
                ConflictPolicy::Overwrite => {
                    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
                    assert_eq!(
                        std::fs::read_link(&taken).unwrap(),
                        std::path::Path::new("somewhere")
                    );
                }
                _ => {
                    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
                    assert_eq!(std::fs::read(&taken).unwrap(), b"already here");
                    let renamed: Vec<_> = std::fs::read_dir(dst.path())
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .filter(|p| *p != taken)
                        .collect();
                    assert_eq!(renamed.len(), 1, "{renamed:?}");
                    assert_eq!(
                        std::fs::read_link(&renamed[0]).unwrap(),
                        std::path::Path::new("somewhere")
                    );
                }
            }
        }
    }

    /// The reason in the report names what the entry is and what became of
    /// it, and a skipped special file is not counted as work done or as
    /// work promised.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_special_file_is_a_skip_step_with_a_reason_that_says_what_it_is() {
        let src = TempDir::new().unwrap();
        make_fifo(&src.path().join("pipe"));
        let _listener = std::os::unix::net::UnixListener::bind(src.path().join("sock")).unwrap();
        let dst = TempDir::new().unwrap();

        // One inside a directory, one selected on its own.
        let sources = [vpath_for(&src), vpath_for(&src).join("pipe").unwrap()];
        let (plan, report) = copy_for_real(&sources, &dst, PlanOptions::default()).await;

        assert_eq!(
            plan.totals,
            crate::plan::PlanTotals {
                dirs: 1,
                files: 0,
                bytes: 0,
                hardlinks_preserved: 0,
            }
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.files_completed, 0);
        let reason_for = |path: &std::path::Path| -> Vec<&str> {
            report
                .skipped
                .iter()
                .filter(|skip| skip.path.inner().as_str() == path.to_str().unwrap())
                .map(|skip| skip.reason.as_str())
                .collect()
        };
        assert_eq!(
            reason_for(&src.path().join("pipe")),
            vec!["named pipe (fifo): special files are not copied; left out of the copy"; 2],
            "once from the directory walk, once as the selected item"
        );
        assert_eq!(
            reason_for(&src.path().join("sock")),
            vec!["socket: special files are not copied; left out of the copy"]
        );
        assert_eq!(report.skipped.len(), 3);
        assert!(!dst.path().join("pipe").exists());
        // The sources are, of course, still there.
        assert!(src.path().join("pipe").exists());
        assert!(src.path().join("sock").exists());
    }

    /// Device nodes need root to create, so the two kinds are checked at
    /// the one place that decides: no kind of entry maps to "nothing".
    #[test]
    fn every_kind_that_is_not_a_file_or_directory_gets_a_step() {
        let source = VPath::local(UnixPathBuf::new("/src/x").unwrap());
        let dest = VPath::local(UnixPathBuf::new("/dst/x").unwrap());
        for (kind, what) in [
            (EntryKind::Fifo, "named pipe (fifo)"),
            (EntryKind::Socket, "socket"),
            (EntryKind::BlockDevice, "block device"),
            (EntryKind::CharDevice, "character device"),
            (EntryKind::Unknown, "entry of a type"),
            (EntryKind::Symlink, "symbolic link whose target"),
        ] {
            // A symlink with no readable target text is the one link that
            // cannot be recreated.
            let meta = Metadata::minimal(kind);
            for (carry, fate) in [
                (Carry::Copy, "left out of the copy"),
                (Carry::MoveAcrossDevices, "left where it is"),
            ] {
                let step = non_regular_step(&source, dest.clone(), &meta, carry);
                let Step::Skip { path, reason } = &step else {
                    panic!("{kind:?} must be reported, got {step:?}");
                };
                assert_eq!(path, &source, "the report names the entry left behind");
                assert!(reason.starts_with(what), "{reason}");
                assert!(reason.ends_with(fate), "{reason}");
            }
        }
        let mut link = Metadata::minimal(EntryKind::Symlink);
        link.symlink_target = Some("../x".to_string());
        assert_eq!(
            non_regular_step(&source, dest.clone(), &link, Carry::MoveAcrossDevices),
            Step::Symlink {
                target: "../x".to_string(),
                link_path: dest,
                depends_on: None,
            }
        );
    }

    /// The one link that cannot be recreated: `FileSystem::symlink` takes
    /// its target as text, and this one's is not text. Reported, not
    /// dropped and not mangled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlink_whose_target_is_not_utf8_is_reported_rather_than_mangled() {
        use std::os::unix::ffi::OsStrExt;
        let src = TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            std::ffi::OsStr::from_bytes(b"caf\xe9"),
            src.path().join("latin1"),
        )
        .unwrap();
        let dst = TempDir::new().unwrap();

        let (_plan, report) = copy_for_real(&[vpath_for(&src)], &dst, PlanOptions::default()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert_eq!(
            report.skipped[0].reason,
            "symbolic link whose target could not be read as text: it cannot be recreated; \
             left out of the copy"
        );
        let copied = dst.path().join(src.path().file_name().unwrap());
        assert!(std::fs::symlink_metadata(copied.join("latin1")).is_err());
    }

    #[tokio::test]
    async fn cancelling_before_the_walk_starts_returns_cancelled_without_touching_the_filesystem() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"x").unwrap();
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src)];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();
        cancel.cancel();

        let result = plan_copy(&fs, &sources, &dest_dir, PlanOptions::default(), &cancel).await;
        assert!(matches!(result, Err(PlannerError::Cancelled)));
    }

    /// T-5.1.1's own AC, verbatim: "planning 100k files completes in ≤ 2 s
    /// and reports accurate totals." 100 subdirectories x 1,000 files each
    /// (mirroring `duet_index::size_service`'s own 100k-entry test tree
    /// shape) so the fixture itself is a known-affordable size in this
    /// codebase's existing test suite.
    #[tokio::test]
    async fn plans_100k_files_within_two_seconds_with_accurate_totals() {
        const SUBDIRS: usize = 100;
        const FILES_PER_SUBDIR: usize = 1_000;
        let src = TempDir::new().unwrap();
        for d in 0..SUBDIRS {
            let sub = src.path().join(format!("d{d}"));
            std::fs::create_dir(&sub).unwrap();
            for f in 0..FILES_PER_SUBDIR {
                std::fs::write(sub.join(format!("f{f}")), b"x").unwrap();
            }
        }
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src)];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();

        let start = Instant::now();
        let plan = plan_copy(&fs, &sources, &dest_dir, PlanOptions::default(), &cancel)
            .await
            .expect("planning must succeed");
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "planning 100k files took {elapsed:?}, expected \u{2264} 2s"
        );
        // +1 for `src` itself, on top of the 100 subdirectories.
        assert_eq!(plan.totals.dirs, (SUBDIRS + 1) as u64);
        assert_eq!(plan.totals.files, (SUBDIRS * FILES_PER_SUBDIR) as u64);
        assert_eq!(plan.totals.bytes, (SUBDIRS * FILES_PER_SUBDIR) as u64);
    }

    /// Races a `plan_copy` walk against a concurrent `cancel()` call on a
    /// genuinely multi-threaded runtime -- see this crate's `Cargo.toml`
    /// comment on why `rt-multi-thread` matters here. Mirrors
    /// `duet_index::size_service`'s own
    /// `cancellation_stops_a_100k_file_walk_promptly` test shape and
    /// promptness bound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_stops_a_large_walk_promptly() {
        const SUBDIRS: usize = 200;
        const FILES_PER_SUBDIR: usize = 1_000;
        let src = TempDir::new().unwrap();
        for d in 0..SUBDIRS {
            let sub = src.path().join(format!("d{d}"));
            std::fs::create_dir(&sub).unwrap();
            for f in 0..FILES_PER_SUBDIR {
                std::fs::write(sub.join(format!("f{f}")), b"x").unwrap();
            }
        }
        let dst = TempDir::new().unwrap();

        let fs = LocalFs;
        let sources = vec![vpath_for(&src)];
        let dest_dir = vpath_for(&dst);
        let cancel = CancelToken::new();
        let cancel_for_task = cancel.clone();

        let handle = tokio::spawn(async move {
            plan_copy(
                &fs,
                &sources,
                &dest_dir,
                PlanOptions::default(),
                &cancel_for_task,
            )
            .await
        });

        // A short sleep before cancelling: without it, `cancel()` can win
        // the race against the spawned task's very first poll (nothing
        // guarantees a freshly spawned task has started running yet), which
        // would only prove the walk checks the flag *before starting* --
        // not that it checks it *while a walk is genuinely in progress*.
        // ~900ms is roughly how long the uncancelled 200k-file walk itself
        // takes (measured: a 100k-file walk takes ~450ms), so 50ms lands
        // comfortably mid-walk with no risk of the walk having already
        // finished on its own.
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let cancel_issued = Instant::now();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("walk never responded to cancellation")
            .expect("planner task panicked");
        let cancel_to_response = cancel_issued.elapsed();

        assert!(
            matches!(result, Err(PlannerError::Cancelled)),
            "expected Cancelled, got {result:?}"
        );
        assert!(
            cancel_to_response < Duration::from_millis(500),
            "took {cancel_to_response:?} to respond to cancel() -- expected a prompt \
             stop, not a stall through the rest of the {SUBDIRS} x {FILES_PER_SUBDIR}-entry tree"
        );
    }

    // -- items with the same name (flat lists: search results, branch view)

    /// `root/<dir>/<name>` with `content`, for each `(dir, name, content)`.
    fn flat_list(root: &std::path::Path, items: &[(&str, &str, &[u8])]) -> Vec<VPath> {
        items
            .iter()
            .map(|(dir, name, content)| {
                let path = root.join(dir).join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, content).unwrap();
                VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
            })
            .collect()
    }

    fn copy_dests(plan: &Plan) -> Vec<String> {
        plan.steps
            .iter()
            .filter_map(|step| match step {
                Step::CopyFile { dest, .. } => Some(dest.inner().file_name().unwrap().to_string()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn items_of_the_same_name_from_different_folders_get_numbered_names() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let sources = flat_list(
            src.path(),
            &[
                ("a", "mod.rs", b"a"),
                ("b", "mod.rs", b"bb"),
                ("c", "mod.rs", b"ccc"),
            ],
        );
        let plan = plan_copy(
            &LocalFs,
            &sources,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(copy_dests(&plan), ["mod.rs", "mod (2).rs", "mod (3).rs"]);
        assert_eq!(plan.renamed.len(), 2, "{:?}", plan.renamed);
        assert_eq!(plan.renamed[0].source, sources[1]);
        assert_eq!(
            plan.renamed[0].requested.inner().file_name(),
            Some("mod.rs")
        );
        assert_eq!(plan.renamed[0].dest.inner().file_name(), Some("mod (2).rs"));
        assert_eq!(
            plan.renamed[0].note,
            format!(
                "{} was copied as \"mod (2).rs\": another item in this job is also named \
                 \"mod.rs\"",
                sources[1]
            )
        );
        // Each item's metadata follows it to its own name.
        for name in ["mod.rs", "mod (2).rs", "mod (3).rs"] {
            assert!(plan.steps.iter().any(|step| matches!(
                step,
                Step::SetMeta { target, .. } if target.inner().file_name() == Some(name)
            )));
        }
    }

    #[tokio::test]
    async fn a_name_another_item_has_or_the_destination_holds_is_never_chosen() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        // `mod (3).rs` is already in the destination; an item is literally
        // called `mod (2).rs`.
        std::fs::write(dst.path().join("mod (3).rs"), b"there before").unwrap();
        let sources = flat_list(
            src.path(),
            &[
                ("a", "mod.rs", b"a"),
                ("b", "mod.rs", b"b"),
                ("c", "mod (2).rs", b"c"),
            ],
        );
        let plan = plan_copy(
            &LocalFs,
            &sources,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(copy_dests(&plan), ["mod.rs", "mod (4).rs", "mod (2).rs"]);
        assert_eq!(plan.renamed.len(), 1);
    }

    #[tokio::test]
    async fn a_folder_with_the_name_of_an_earlier_item_is_renamed_whole_never_merged() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        for (dir, file) in [("a", "x.rs"), ("b", "x.rs"), ("b", "y.rs")] {
            let path = src.path().join(dir).join("src").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, dir).unwrap();
        }
        // And a plain file called `src` after both.
        let file = flat_list(src.path(), &[("c", "src", b"file")]);
        let sources = vec![
            vpath_for_path(&src.path().join("a/src")),
            vpath_for_path(&src.path().join("b/src")),
            file[0].clone(),
        ];
        let plan = plan_copy(
            &LocalFs,
            &sources,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();
        let root = dst.path().to_str().unwrap();
        let dests: Vec<&str> = plan
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::CreateDir { dest, .. } | Step::CopyFile { dest, .. } => {
                    Some(dest.inner().as_str())
                }
                _ => None,
            })
            .collect();
        for want in [
            format!("{root}/src"),
            format!("{root}/src/x.rs"),
            format!("{root}/src (2)"),
            format!("{root}/src (2)/x.rs"),
            format!("{root}/src (2)/y.rs"),
            format!("{root}/src (3)"),
        ] {
            assert!(dests.contains(&want.as_str()), "{want} not in {dests:?}");
        }
        assert_eq!(plan.renamed.len(), 2);
    }

    #[tokio::test]
    async fn the_same_source_listed_twice_is_planned_once() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let sources = flat_list(src.path(), &[("a", "mod.rs", b"a")]);
        let twice = vec![sources[0].clone(), sources[0].clone()];
        let plan = plan_copy(
            &LocalFs,
            &twice,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(copy_dests(&plan), ["mod.rs"]);
        assert!(plan.renamed.is_empty());
    }

    /// Renaming never turns a refused plan into an accepted one: a source
    /// already in the destination folder is still "a file onto itself",
    /// even when an earlier item would take its name.
    #[tokio::test]
    async fn a_source_in_the_destination_folder_is_still_refused_not_renamed() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let mut sources = flat_list(src.path(), &[("a", "mod.rs", b"a")]);
        std::fs::write(dst.path().join("mod.rs"), b"in the destination").unwrap();
        sources.push(vpath_for_path(&dst.path().join("mod.rs")));
        let result = plan_copy(
            &LocalFs,
            &sources,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await;
        assert!(
            matches!(result, Err(PlannerError::SameFile { .. })),
            "{result:?}"
        );
    }

    /// Find Files for `__init__.py` easily returns more than a thousand
    /// items: every one gets a name, the plan is not refused.
    #[tokio::test]
    async fn more_than_a_thousand_items_of_one_name_are_all_planned() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let dirs: Vec<String> = (0..1100).map(|i| format!("d{i}")).collect();
        let items: Vec<(&str, &str, &[u8])> = dirs
            .iter()
            .map(|dir| (dir.as_str(), "__init__.py", b"" as &[u8]))
            .collect();
        let sources = flat_list(src.path(), &items);
        let plan = plan_copy(
            &LocalFs,
            &sources,
            &vpath_for(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .expect("a long list of one name is planned");
        let names = copy_dests(&plan);
        assert_eq!(names.len(), 1100);
        assert_eq!(names[1099], "__init__ (1100).py");
        assert_eq!(
            names.iter().collect::<std::collections::HashSet<_>>().len(),
            1100
        );
    }

    fn vpath_for_path(path: &std::path::Path) -> VPath {
        VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
    }
}
