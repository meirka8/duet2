// SPDX-License-Identifier: MIT
//! [`plan_delete`] — T-5.1.8's delete planner: `JobKind::Delete`'s two
//! modes ([`DeleteMode::Permanent`]/[`DeleteMode::Trash`]) as a
//! materialised [`Plan`].
//!
//! # Permanent delete needs no walk of its own
//!
//! Unlike [`crate::planner::plan_copy`]/[`crate::mover::plan_move`], this
//! module never descends into a target directory itself: one
//! [`Step::Remove`] with [`RemoveMode::Recursive`] per top-level directory
//! target is the *whole* plan for it, because `RemoveKind::Recursive`
//! already walks and removes the subtree safely at the `duet-vfs` layer
//! (T-3.1.3 — see `duet_vfs::local::traverse`'s own module doc comment:
//! every subdirectory is opened `O_NOFOLLOW` off an already-open parent fd,
//! never by re-resolving a path string, so a concurrent rename or a
//! symlink substituted mid-walk can neither escape the subtree nor get
//! followed). This is exactly what T-5.1.8's own AC asks for — "recursive
//! delete never follows a symlink out of the tree" — already true by
//! construction one layer down; this module's job is to *plan* the right
//! `Step`, not to re-implement tree-walking safety that already exists.
//!
//! A target that no longer exists by the time it's planned (a concurrent
//! delete elsewhere, e.g.) is silently skipped rather than erroring —
//! "already gone" is success, not failure, matching `remove_recursive`'s
//! own `NOENT`-is-not-an-error convention one layer down.
//!
//! # A drive mounted in the folder is not emptied
//!
//! Neither mode takes a folder with something mounted in it, or one that is
//! itself where something is mounted ([`PlannerError::MountedInside`]):
//! nothing of the whole selection is deleted then. A rename into the trash
//! would do the drive no harm, but it takes it along, and whatever program
//! empties the trash next may empty the drive. What is mounted after the
//! planning is left alone by the walk itself.
//!
//! # Write-protected files ask first (T-5.1.8)
//!
//! A file the user cannot write is removed like any other (deleting needs
//! write permission on the containing directory, not on the file), so
//! `rm` asks before it removes one, and so does Duet. After planning a
//! permanent delete, the caller passes the plan to
//! [`write_protected_targets`], on the core runtime: it asks
//! `duet_platform::access::is_write_protected` about every file the plan
//! removes. When it finds any, the delete dialog asks the user, and either
//! enqueues the plan unchanged ("delete them too"), or passes it through
//! [`skip_write_protected`] first, which turns each of those removals into
//! a [`Step::Skip`] -- the file stays, and the job's report lists it.
//!
//! Only the selected items are checked, not the files inside a selected
//! directory: a directory is one [`RemoveMode::Recursive`] step, removed
//! through `duet_vfs`'s fd-relative walk, and leaving one file behind in it
//! would mean replacing that walk with one path-based removal per entry,
//! which gives up its guarantee against a symlink swapped in mid-walk.
//! Trash mode is a rename and asks nothing. A removal that fails because
//! the *directory* is write-protected (`EACCES` from `unlinkat`) still goes
//! to the job's report; elevating it is FR-OPS-13 (T-9.1.13).
//!
//! # Trash (T-5.3.1): the full freedesktop spec, not `plan_move` in disguise
//!
//! Earlier (T-5.1.8/T-5.2.6), "trash" here meant nothing more than
//! `crate::mover::plan_move` into a caller-supplied directory — a
//! deliberate placeholder, disclosed as such in this module's own prior
//! doc comment. T-5.3.1 replaces that with design.md §9.10/FR-CFG-07's
//! real implementation: `duet_platform::trash::resolve_trash_destination`
//! (the pure decision layer — topdir discovery, the two-method per-mount
//! `$topdir/.Trash{,-$uid}` resolution, `.trashinfo` formatting) is called
//! once per target, and this module turns its answer into two steps:
//! [`Step::WriteTrashInfo`] (the `.trashinfo` sidecar, written first, as a
//! barrier) then a dependency-gated [`Step::Rename`] (the actual content
//! move). See `duet_platform::trash`'s own module doc comment for why the
//! sidecar goes first (crash safety: an orphaned `.trashinfo` pointing at
//! still-there content is recoverable; trashed content with no metadata at
//! all is not) and for the plan-time-not-execution-time name resolution
//! that makes the two steps' names guaranteed to match.
//!
//! Every resolved trash destination is on the *same filesystem* as its
//! target, by construction (home trash only applies when the target
//! already shares `$XDG_DATA_HOME`'s device; a target on another
//! filesystem gets a trash rooted on *that* filesystem instead) — so the
//! content move is always a same-device [`Step::Rename`], never a
//! cross-device copy+verify+remove sequence the way an ordinary
//! `plan_move` across mounts needs. This is exactly what T-5.3.1's own AC
//! ("trashing on a second mount works") is asking for, achieved by
//! construction rather than by falling back to `plan_move`'s cross-device
//! machinery.
//!
//! [`DeleteMode::Trash`] carries only `data_home` (`duet_config::paths::
//! xdg_data_home()`'s result) — not a pre-resolved trash directory, and
//! not per-target routing, both of which are now this module's own job via
//! `duet_platform`. Environment/`$HOME` resolution itself stays the
//! caller's concern (`duet_ui::delete_dialog`), matching this crate's
//! existing "backend-agnostic, environment-agnostic" boundary with
//! `duet-config` everywhere else.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_types::{ErrorKind, UnixPathBuf, VPath};
use duet_vfs::FileSystem;
use duet_vfs::local::local_path;

use serde::{Deserialize, Serialize};

use crate::chosen::Chosen;
use crate::conflict::ConflictPolicy;
use crate::plan::{Plan, PlanOptions};
use crate::planner::{CancelToken, PlannerError, refuse_mounted};
use crate::step::{RemoveMode, Step};

/// Which of `JobKind::Delete`'s two behaviours (`permanent: bool`) a
/// [`plan_delete`] call should produce a [`Plan`] for.
pub enum DeleteMode {
    /// Content is actually removed. Bypasses trash (Shift+Del in TC/FR-OPS
    /// terms).
    Permanent,
    /// Content is trashed per the freedesktop spec — see the module doc
    /// comment. `data_home` is `duet_config::paths::xdg_data_home()`'s
    /// result; each target's actual trash destination (home trash, or the
    /// correct per-mount trash for a target elsewhere) is resolved
    /// individually inside [`plan_delete`], since different targets in one
    /// job may live on different filesystems.
    Trash { data_home: VPath },
}

/// Builds the [`Plan`] a `JobKind::Delete { permanent }` job runs. Async
/// and cancellable per design.md §9.3, via the same [`CancelToken`]
/// `plan_copy`/`plan_move` use — see the module doc comment for why
/// `Permanent`'s own cancellation surface is much smaller than either of
/// those (no walk of its own to interrupt mid-way).
pub async fn plan_delete(
    fs: &dyn FileSystem,
    targets: &[VPath],
    mode: DeleteMode,
    options: PlanOptions,
    cancel: &CancelToken,
) -> Result<Plan, PlannerError> {
    refuse_mounted(fs, targets, false, cancel).await?;
    match mode {
        DeleteMode::Permanent => plan_permanent_delete(fs, targets, options, cancel).await,
        DeleteMode::Trash { data_home } => {
            plan_trash_delete(fs, targets, &data_home, options, cancel).await
        }
    }
}

/// T-5.3.1's real trash planner — see the module doc comment for the full
/// design. `data_home` is stat'd only once per resolution inside
/// `duet_platform::trash::resolve_trash_destination`, not walked or
/// cached here; this function's own job is purely the `VPath` <->
/// `std::path::Path` boundary and turning one target's [`ResolvedTrash`]
/// answer into its `Step` pair.
///
/// One [`TrashReservations`] is shared across every target in this call --
/// planning and execution are separate phases (see [`crate::plan_delete`]'s
/// callers, which always plan a whole job's worth of steps before running
/// any of them), so two same-named targets in this same job would
/// otherwise both resolve to the identical destination: `duet_platform::
/// trash`'s own on-disk collision probe has nothing to see yet for a
/// sibling target that hasn't actually been renamed. See
/// [`TrashReservations`]'s own doc comment.
///
/// [`ResolvedTrash`]: duet_platform::trash::ResolvedTrash
/// [`TrashReservations`]: duet_platform::trash::TrashReservations
async fn plan_trash_delete(
    fs: &dyn FileSystem,
    targets: &[VPath],
    data_home: &VPath,
    options: PlanOptions,
    cancel: &CancelToken,
) -> Result<Plan, PlannerError> {
    let data_home_path = local_path(data_home).map_err(PlannerError::Vfs)?;
    let mut steps = Vec::new();
    let mut reservations = duet_platform::trash::TrashReservations::new();
    let mut chosen = Chosen::now();

    // What is in another target goes there with it, and comes back with it. Not
    // what is only seen through a link in it, or through a target that is one:
    // the trash gets the link alone, and the file, which was chosen as well,
    // needs a step of its own, before the link that leads to it goes.
    let all: HashSet<&VPath> = targets.iter().collect();
    let (ordered, inside) = inner_first(targets, cancel).await?;
    for target in &ordered {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let seems_in_one = is_in_one_of(target, &all);
        if seems_in_one && is_really_in_one_of(fs, target, &all).await {
            continue;
        }
        // Before anything looks at it: the trash is on the local disk, and
        // moving a file from inside an archive "to the trash" by its inner
        // path would take the real file of that name.
        let target_path = local_path(target).map_err(PlannerError::Vfs)?;
        // A target that's already gone (a concurrent delete elsewhere) is
        // silently skipped, matching `plan_permanent_delete`'s own
        // "already gone is success" convention one function up.
        let meta = match fs.stat(target, false).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(PlannerError::Vfs(e)),
        };

        // The trash remembers where it was. The way through a link that goes to
        // the trash as well would lead nowhere then.
        let was_at = if seems_in_one {
            real_place(target_path).await
        } else {
            target_path
        };
        let resolved = duet_platform::trash::resolve_trash_destination(
            &was_at,
            &data_home_path,
            &mut reservations,
        )
        .map_err(|e| PlannerError::Trash {
            target: target.clone(),
            message: e.to_string(),
        })?;

        let info_path = path_to_vpath(&resolved.info_path, target)?;
        let content_path = path_to_vpath(&resolved.content_path, target)?;

        let write_trash_info_index = steps.len() as u32;
        steps.push(Step::WriteTrashInfo {
            info_path,
            content: resolved.trashinfo,
        });
        chosen.add(steps.len(), &meta);
        steps.push(Step::Rename {
            source: target.clone(),
            dest: content_path,
            // `duet_platform::trash` already guarantees this destination
            // name is collision-free as of its own probe -- a real
            // conflict here would mean something else claimed the exact
            // same name in the narrow plan-time-to-execution-time window
            // (the same TOCTOU window every other `AutoRename` use already
            // has, see that module's own doc comment). `Abort` -- not
            // `AutoRename` -- deliberately: silently picking a *different*
            // name at this point would leave the `.trashinfo` sidecar
            // already written for the name above pointing at content that
            // never lands there, which is exactly the mismatch this whole
            // plan-time-resolution design exists to prevent. `Abort`
            // cancels the rest of this delete job too (not just this one
            // step) -- heavier than a single-step failure, but the
            // alternative (a per-step `Failed` via a nonsensical
            // `RenameTarget`-needs-an-alternate message) reads far more
            // confusingly for what is already an exceedingly rare race,
            // and this codebase's own precedent elsewhere (`ENOSPC`
            // pausing the whole job, not just the offending step) already
            // favours a clear, job-wide stop over a partial, silently-
            // divergent success in cases this narrow.
            conflict: Some(ConflictPolicy::Abort),
            depends_on: Some(write_trash_info_index),
        });
    }
    // The trash's own folders are written into: destination roots.
    let mut roots = crate::plan::roots_of(targets, None);
    for step in &steps {
        let written = match step {
            Step::WriteTrashInfo { info_path, .. } => info_path.parent(),
            Step::Rename { dest, .. } => dest.parent(),
            _ => None,
        };
        let drive = match step {
            Step::WriteTrashInfo { info_path: p, .. } | Step::Rename { dest: p, .. } => {
                crate::trash_restore::drive_root(p)
            }
            _ => None,
        };
        let Some(folder) = drive.or(written) else {
            continue;
        };
        // Also the folder the files are deleted from, if it is the drive's
        // top folder: a resume waits for a destination, not for a source.
        if let Some(root) = roots.iter_mut().find(|r| r.path == folder) {
            root.role = crate::AnchorRole::Destination;
        } else {
            roots.push(crate::JobRoot {
                path: folder,
                role: crate::AnchorRole::Destination,
                identity: None,
                born: None,
                mount: None,
            });
        }
    }
    let mut plan = Plan::new(steps, options)
        .with_roots(roots)
        .with_chosen(chosen)
        .with_recorded_roots(fs)
        .await;
    plan.inside = inside;
    Ok(plan)
}

/// `std::path::Path` -> `VPath` for a path `duet_platform::trash` produced
/// itself, for `target`, whose [`PlannerError`] it is where that is not
/// UTF-8: a drive's trash is where the target really is, and a link can lead
/// below a folder with such a name.
fn path_to_vpath(path: &Path, target: &VPath) -> Result<VPath, PlannerError> {
    let s = path.to_str().ok_or_else(|| PlannerError::Trash {
        target: target.clone(),
        message: format!("{} is not valid UTF-8", path.display()),
    })?;
    let inner = UnixPathBuf::new(s).map_err(|e| PlannerError::Trash {
        target: target.clone(),
        message: e.to_string(),
    })?;
    Ok(VPath::local(inner))
}

/// Whether one of `folders` is above `path`.
fn is_in_one_of(path: &VPath, folders: &HashSet<&VPath>) -> bool {
    std::iter::successors(path.parent(), VPath::parent).any(|above| folders.contains(&above))
}

/// `path` without links among the folders it is in; it may be one itself.
async fn real_place(path: PathBuf) -> PathBuf {
    let shown = path.clone();
    let real = tokio::task::spawn_blocking(move || {
        let folder = std::fs::canonicalize(path.parent()?).ok()?;
        Some(folder.join(path.file_name()?))
    });
    real.await.ok().flatten().unwrap_or(shown)
}

/// Whether one of `folders` goes with `path` in it: none of the folders from
/// there down to `path` is a link.
async fn is_really_in_one_of(fs: &dyn FileSystem, path: &VPath, folders: &HashSet<&VPath>) -> bool {
    for above in std::iter::successors(path.parent(), VPath::parent) {
        // (One that is gone has nothing in it to go by itself.)
        if fs.stat(&above, false).await.is_ok_and(|m| !m.kind.is_dir()) {
            return false;
        }
        if folders.contains(&above) {
            return true;
        }
    }
    false
}

/// `targets`, what is in another one of them (in search results, say) before
/// that: once the folder is gone it would be missing. It keeps its own step, as
/// it still goes if the folder is to stay ([`skip_write_protected`]).
///
/// In it as its path is written, or where it really is: a file reached through a link
/// goes before the link and before the folder it is in. Else in the order given.
///
/// With it, for each that is in others, the nearest of those.
///
/// # Errors
/// [`PlannerError::Cancelled`]. (Thousands of folders, one in the other, take a while.)
async fn inner_first(
    targets: &[VPath],
    cancel: &CancelToken,
) -> Result<(Vec<VPath>, Inside), PlannerError> {
    if targets.len() < 2 {
        let inside = Inside::of(HashMap::new(), Vec::new());
        return Ok((targets.to_vec(), inside));
    }
    let (targets, cancel) = (targets.to_vec(), cancel.clone());
    let sorted = tokio::task::spawn_blocking(move || sort_inner_first(targets, &cancel));
    match sorted.await {
        Ok(sorted) => sorted.ok_or(PlannerError::Cancelled),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // (The runtime is going away.)
        Err(_) => Err(PlannerError::Cancelled),
    }
}

/// `None`: cancelled. Blocking.
fn sort_inner_first(targets: Vec<VPath>, cancel: &CancelToken) -> Option<(Vec<VPath>, Inside)> {
    let real = real_places(&targets, cancel)?;
    sort_by_places(&targets, &real, cancel)
}

/// The same, with the places known. No I/O.
fn sort_by_places(
    targets: &[VPath],
    real: &[Option<PathBuf>],
    cancel: &CancelToken,
) -> Option<(Vec<VPath>, Inside)> {
    let written = targets.iter().map(|target| match local_path(target) {
        Ok(path) => sort_key(path.as_os_str().as_bytes()),
        Err(_) => sort_key(target.to_string().as_bytes()),
    });
    let written = nearest_above(written.map(Some).collect(), cancel)?;
    let really = real.iter().map(|real| {
        let real = real.as_ref()?;
        Some(sort_key(real.as_os_str().as_bytes()))
    });
    let really = nearest_above(really.collect(), cancel)?;
    let is_in: Vec<Vec<usize>> = written
        .into_iter()
        .zip(really)
        .map(|(mut written, really)| {
            written.extend(really);
            written.sort_unstable();
            written.dedup();
            written
        })
        .collect();
    let mut circles = circles(&is_in);
    for circle in &mut circles {
        // No order is right for all of a circle by their paths. But what is really in
        // another one has the longer real path: that is compared before the other goes.
        // The other way round, the first can take the rest with it, whatever that is.
        let length = |&index: &usize| real[index].as_ref().map_or(0, |at| at.as_os_str().len());
        circle.items.sort_unstable();
        circle.items.sort_by_key(|index| Reverse(length(index)));
    }
    circles.sort_by_key(|circle| (Reverse(circle.depth), circle.items.iter().min().copied()));
    let ordered = circles.iter().flat_map(|circle| &circle.items);
    let mut inside = HashMap::new();
    for (index, above) in is_in.iter().enumerate() {
        if cancel.is_cancelled() {
            return None;
        }
        if above.is_empty() {
            continue;
        }
        let real = real[index].as_ref().and_then(|real| real.to_str());
        let real = real.and_then(|real| UnixPathBuf::new(real).ok());
        let is_in = IsIn {
            real: real.map(VPath::local),
            folders: above.iter().map(|&above| targets[above].clone()).collect(),
        };
        inside.insert(targets[index].clone(), is_in);
    }
    // What can't be found out again once a link has gone.
    let mut matters = vec![false; targets.len()];
    for (index, above) in is_in.iter().enumerate() {
        matters[index] |= !above.is_empty();
        above.iter().for_each(|&above| matters[above] = true);
    }
    let matter = (0..targets.len()).filter(|&index| matters[index]);
    let by_links = matter.filter_map(|index| {
        let real = VPath::local(UnixPathBuf::new(real[index].as_ref()?.to_str()?).ok()?);
        (real != targets[index]).then(|| (targets[index].clone(), real))
    });
    let inside = Inside::of(inside, by_links.collect());
    let ordered = ordered.map(|&index| targets[index].clone());
    Some((ordered.collect(), inside))
}

/// `path` so that what is in a folder comes right after it, before what only begins with
/// its name.
fn sort_key(path: &[u8]) -> Vec<u8> {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    let key = path.iter().map(|&byte| if byte == b'/' { 0 } else { byte });
    key.collect()
}

/// For each of `keys` ([`sort_key`]), the nearest others above it: more than one if the
/// same place was chosen by several ways. `None`: cancelled.
fn nearest_above(keys: Vec<Option<Vec<u8>>>, cancel: &CancelToken) -> Option<Vec<Vec<usize>>> {
    let mut by_key: BTreeMap<&[u8], Vec<usize>> = BTreeMap::new();
    for (index, key) in keys.iter().enumerate() {
        if let Some(key) = key {
            by_key.entry(key).or_default().push(index);
        }
    }
    let mut above = vec![Vec::new(); keys.len()];
    // The folders the last one is in, and itself.
    let mut open: Vec<(&[u8], &Vec<usize>)> = Vec::new();
    for (key, indices) in &by_key {
        if cancel.is_cancelled() {
            return None;
        }
        let holds = |folder: &[u8]| key.get(folder.len()) == Some(&0) && key.starts_with(folder);
        while open.last().is_some_and(|(folder, _)| !holds(folder)) {
            open.pop();
        }
        if let Some((_, folders)) = open.last() {
            for &index in indices {
                above[index].clone_from(folders);
            }
        }
        open.push((key, indices));
    }
    Some(above)
}

/// Items that are in each other all round, by way of a link that leads back up.
struct Circle {
    /// In how many others, one in the other, they are.
    depth: usize,
    items: Vec<usize>,
}

/// All items, each in a circle of its own unless links make one, in no order.
fn circles(is_in: &[Vec<usize>]) -> Vec<Circle> {
    const NOT_YET: usize = usize::MAX;
    let count = is_in.len();
    // (Tarjan's strongly connected components, without recursion.)
    let mut seen_as = vec![NOT_YET; count];
    let mut reaches = vec![0; count];
    let mut circle_of = vec![NOT_YET; count];
    let mut circles: Vec<Circle> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut seen = 0;
    for start in 0..count {
        if seen_as[start] != NOT_YET {
            continue;
        }
        let mut path = vec![(start, 0)];
        while let Some((item, next)) = path.last_mut() {
            let item = *item;
            if *next == 0 {
                (seen_as[item], reaches[item]) = (seen, seen);
                seen += 1;
                open.push(item);
            }
            if let Some(&above) = is_in[item].get(*next) {
                *next += 1;
                if seen_as[above] == NOT_YET {
                    path.push((above, 0));
                } else if circle_of[above] == NOT_YET {
                    reaches[item] = reaches[item].min(seen_as[above]);
                }
                continue;
            }
            path.pop();
            if let Some((below, _)) = path.last() {
                reaches[*below] = reaches[*below].min(reaches[item]);
            }
            if reaches[item] != seen_as[item] {
                continue;
            }
            // Those from here on are in each other; what they are in is known.
            let from = open.iter().rposition(|&at| at == item).unwrap_or(0);
            let items = open.split_off(from);
            for &item in &items {
                circle_of[item] = circles.len();
            }
            let above = items.iter().flat_map(|&item| &is_in[item]);
            let above = above.map(|&above| circle_of[above]);
            let others = above.filter(|&above| above != circles.len());
            let depth = others.map(|above| circles[above].depth + 1).max();
            circles.push(Circle {
                depth: depth.unwrap_or(0),
                items,
            });
        }
    }
    circles
}

/// Adds `folders` to `known`, with all that they are in by their paths, and by `inside`.
/// All folders that were named so, some more than once: not those only passed on the way
/// up.
pub(crate) fn add_with_theirs(
    folders: Vec<VPath>,
    inside: &Inside,
    known: &mut HashSet<VPath>,
) -> Vec<VPath> {
    let mut named = Vec::new();
    let mut rest = folders;
    while let Some(folder) = rest.pop() {
        let mut at = Some(folder.clone());
        while let Some(path) = at.filter(|path| !known.contains(path)) {
            if let Some(is_in) = inside.get(&path) {
                rest.extend(is_in.folders.iter().cloned());
            }
            at = path.parent();
            known.insert(path);
        }
        named.push(folder);
    }
    named
}

/// Of each chosen item that is in others, which those are (`Plan::inside`).
///
/// Saved is only where the items really are that are chosen through links: by the time
/// the job goes on, it may have taken the links away itself. [`Inside::worked_out`] finds
/// the rest again.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Inside {
    /// `(as chosen, really)`, of those that are in others, or have others in them.
    by_links: Arc<Vec<(VPath, VPath)>>,
    /// `None` in a plan that was read back.
    #[serde(skip)]
    known: Option<Arc<HashMap<VPath, IsIn>>>,
}

impl Inside {
    fn of(known: HashMap<VPath, IsIn>, by_links: Vec<(VPath, VPath)>) -> Inside {
        Inside {
            by_links: Arc::new(by_links),
            known: Some(Arc::new(known)),
        }
    }

    pub(crate) fn get(&self, item: &VPath) -> Option<&IsIn> {
        self.known.as_ref()?.get(item)
    }

    /// Nothing to save.
    pub(crate) fn is_without_links(&self) -> bool {
        self.by_links.is_empty()
    }

    /// For the items `steps` take away, if it was read back. No I/O.
    pub(crate) fn worked_out(&self, steps: &[Step]) -> Inside {
        if self.known.is_some() {
            return self.clone();
        }
        let targets = steps.iter().filter_map(|step| match step {
            Step::Remove { target, .. } | Step::Rename { source: target, .. } => Some(target),
            _ => None,
        });
        let targets: Vec<VPath> = targets.cloned().collect();
        let by_links: HashMap<&VPath, &VPath> = self.by_links.iter().map(|(a, b)| (a, b)).collect();
        let place = |target| local_path(by_links.get(target).copied().unwrap_or(target)).ok();
        let real: Vec<_> = targets.iter().map(place).collect();
        let sorted = sort_by_places(&targets, &real, &CancelToken::new());
        let known = sorted.and_then(|(_, inside)| inside.known);
        Inside {
            by_links: Arc::clone(&self.by_links),
            known,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IsIn {
    /// Where the item is, without links on the way.
    pub(crate) real: Option<VPath>,
    /// By its path, or really: only the nearest, which are in others in turn.
    pub(crate) folders: Vec<VPath>,
}

/// [`real_place`] of each, `None` for one that is not local. Each folder is looked at
/// once. `None` for all: cancelled. Blocking.
fn real_places(targets: &[VPath], cancel: &CancelToken) -> Option<Vec<Option<PathBuf>>> {
    let mut folders: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut places = Vec::with_capacity(targets.len());
    for target in targets {
        let Ok(path) = local_path(target) else {
            places.push(None);
            continue;
        };
        let real = match (path.parent(), path.file_name()) {
            (Some(folder), Some(name)) => {
                let folder = real_folder(folder, &mut folders, cancel)?;
                folder.map(|folder| folder.join(name))
            }
            _ => None,
        };
        places.push(Some(real.unwrap_or(path)));
    }
    Some(places)
}

/// Where `folder` is without links; `Some(None)` if that can't be found out. From the
/// nearest folder above it that is known already.
fn real_folder(
    folder: &Path,
    known: &mut HashMap<PathBuf, Option<PathBuf>>,
    cancel: &CancelToken,
) -> Option<Option<PathBuf>> {
    let mut below = Vec::new();
    let mut real = None;
    for at in folder.ancestors() {
        if let Some(is) = known.get(at) {
            real.clone_from(is);
            break;
        }
        below.push(at);
    }
    for at in below.into_iter().rev() {
        if cancel.is_cancelled() {
            return None;
        }
        let shown = match (&real, at.file_name()) {
            (Some(above), Some(name)) => Some(above.join(name)),
            _ => None,
        };
        let is_folder = |at: &PathBuf| at.symlink_metadata().is_ok_and(|meta| meta.is_dir());
        real = match shown {
            Some(shown) if is_folder(&shown) => Some(shown),
            _ => std::fs::canonicalize(at).ok(),
        };
        known.insert(at.to_path_buf(), real.clone());
    }
    Some(real)
}

async fn plan_permanent_delete(
    fs: &dyn FileSystem,
    targets: &[VPath],
    options: PlanOptions,
    cancel: &CancelToken,
) -> Result<Plan, PlannerError> {
    let mut steps = Vec::new();
    let mut chosen = Chosen::now();
    let (ordered, inside) = inner_first(targets, cancel).await?;
    for target in &ordered {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let meta = match fs.stat(target, false).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == duet_types::ErrorKind::NotFound => continue,
            Err(e) => return Err(PlannerError::Vfs(e)),
        };
        let mode = if meta.kind.is_dir() {
            RemoveMode::Recursive
        } else {
            RemoveMode::File
        };
        chosen.add(steps.len(), &meta);
        steps.push(Step::Remove {
            target: target.clone(),
            mode,
            depends_on: None,
        });
    }
    let mut plan = Plan::new(steps, options)
        .with_roots(crate::plan::roots_of(targets, None))
        .with_chosen(chosen)
        .with_recorded_roots(fs)
        .await;
    plan.inside = inside;
    Ok(plan)
}

/// Why a write-protected file the user chose to keep is not deleted: the
/// reason [`skip_write_protected`]'s [`Step::Skip`] carries into the job's
/// report. It also says how to delete the file after all, because "re-run
/// the skipped items" deliberately leaves these steps out
/// ([`crate::plan_from_report`]): the answer was the user's, and only a
/// new delete, which asks again, may overturn it.
pub const WRITE_PROTECTED_SKIP_REASON: &str =
    "write-protected: skipped, as chosen; not deleted (delete it again to be asked once more)";

/// How many files [`write_protected_targets`] checks between two looks at
/// its [`CancelToken`].
const CANCEL_CHECK_EVERY: usize = 256;

/// The files a permanent-delete `plan` would remove that this process may
/// not write -- the ones `rm` would ask about. See the module doc comment.
///
/// Looks at each [`Step::Remove`] with [`RemoveMode::File`] on the local
/// filesystem only: for a path inside an archive or on a remote host, the
/// local process's identity says nothing about who may write it. A check
/// that fails for any other reason counts as "not write-protected"; the
/// removal itself then reports what is wrong.
///
/// Blocking (one `lstat` and one `faccessat` per file): call it from
/// `spawn_blocking` on the core runtime, never on the UI thread. Looks at
/// `cancel` every [`CANCEL_CHECK_EVERY`] files and returns
/// [`PlannerError::Cancelled`] once it is set.
pub fn write_protected_targets(
    plan: &Plan,
    cancel: &CancelToken,
) -> Result<Vec<VPath>, PlannerError> {
    let mut found = Vec::new();
    let files = plan.steps.iter().filter_map(|step| match step {
        Step::Remove {
            target,
            mode: RemoveMode::File,
            ..
        } => Some(target),
        _ => None,
    });
    for (i, target) in files.enumerate() {
        if i % CANCEL_CHECK_EVERY == 0 && cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        if local_path(target)
            .is_ok_and(|p| duet_platform::access::is_write_protected(&p).unwrap_or(false))
        {
            found.push(target.clone());
        }
    }
    if cancel.is_cancelled() {
        return Err(PlannerError::Cancelled);
    }
    Ok(found)
}

/// Why a folder of the selection is not deleted: it is removed as a whole, and
/// a file in it stays ([`WRITE_PROTECTED_SKIP_REASON`]).
pub const FOLDER_OF_SKIPPED_REASON: &str =
    "not deleted: a write-protected file in it was skipped, as chosen";

impl Plan {
    /// Of a delete: the folders that must not go if `kept`, some of its items, are to
    /// stay. Those above them, as their paths are written, and the chosen ones they
    /// really are in. (No I/O: the plan knows them.)
    pub fn folders_that_stay_with(&self, kept: &[VPath]) -> HashSet<VPath> {
        let mut stay = HashSet::new();
        for path in kept {
            let mut folders: Vec<VPath> = path.parent().into_iter().collect();
            if let Some(is_in) = self.inside.get(path) {
                folders.extend(is_in.folders.iter().cloned());
            }
            add_with_theirs(folders, &self.inside, &mut stay);
        }
        stay
    }
}

/// `plan` with each removal whose target is in `keep` replaced by a
/// [`Step::Skip`] carrying [`WRITE_PROTECTED_SKIP_REASON`]: the "skip them"
/// answer to the write-protected prompt. So is the removal of a folder that
/// one of them is in ([`FOLDER_OF_SKIPPED_REASON`]). Every other step, and
/// every step's position, is unchanged, so nothing that refers to a step by its
/// index moves. Linear in the plan's length (hash sets over `keep` and the
/// folders above).
pub fn skip_write_protected(plan: Plan, keep: &[VPath]) -> Plan {
    let above = plan.folders_that_stay_with(keep);
    let keep: HashSet<&VPath> = keep.iter().collect();
    let Plan {
        steps,
        options,
        roots,
        chosen,
        inside,
        ..
    } = plan;
    let steps = steps
        .into_iter()
        .map(|step| match step {
            Step::Remove { target, .. } if keep.contains(&target) => Step::Skip {
                path: target,
                reason: WRITE_PROTECTED_SKIP_REASON.to_string(),
            },
            Step::Remove { target, .. } if above.contains(&target) => Step::Skip {
                path: target,
                reason: FOLDER_OF_SKIPPED_REASON.to_string(),
            },
            other => other,
        })
        .collect();
    let mut plan = Plan::new(steps, options)
        .with_roots(roots)
        .with_chosen(*chosen);
    plan.inside = inside;
    plan
}

/// `true` for a step [`skip_write_protected`] made: a user's "skip it",
/// which [`crate::plan_from_report`] does not re-run.
pub(crate) fn is_write_protected_skip(step: &Step) -> bool {
    matches!(
        step,
        Step::Skip { reason, .. }
            if [WRITE_PROTECTED_SKIP_REASON, FOLDER_OF_SKIPPED_REASON].contains(&reason.as_str())
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;

    use duet_types::UnixPathBuf;
    use duet_vfs::LocalFs;
    use tempfile::TempDir;

    use super::*;
    use duet_platform::trash::TrashEntry;

    fn vpath_for(p: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap())
    }

    async fn run(fs: Arc<dyn FileSystem>, plan: Plan, state_dir: &Path) -> crate::job::JobReport {
        let journal = crate::journal::Journal::open(crate::job::JobId(1), state_dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let control = crate::executor::ExecutionControl::new();
        crate::executor::execute(
            fs,
            crate::job::JobId(1),
            crate::job::JobKind::Delete { permanent: true },
            plan,
            journal,
            1,
            tx,
            control,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn permanent_delete_removes_a_file_and_a_directory_tree() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), b"y").unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[
                vpath_for(&dir.path().join("a.txt")),
                vpath_for(&dir.path().join("sub")),
            ],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(plan.steps.len(), 2);
        assert!(matches!(
            plan.steps[0],
            Step::Remove {
                mode: RemoveMode::File,
                ..
            }
        ));
        assert!(matches!(
            plan.steps[1],
            Step::Remove {
                mode: RemoveMode::Recursive,
                ..
            }
        ));

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!dir.path().join("a.txt").exists());
        assert!(!dir.path().join("sub").exists());
    }

    /// T-5.1.8's own AC, verbatim: "recursive delete never follows a
    /// symlink out of the tree (explicit test with a symlink to `/`)."
    #[tokio::test]
    async fn recursive_delete_unlinks_a_symlink_to_root_without_following_it() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("victim")).unwrap();
        std::fs::write(dir.path().join("victim/keep.txt"), b"keep me").unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("victim/escape")).unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&dir.path().join("victim"))],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            !dir.path().join("victim").exists(),
            "the whole victim tree, including the dangling symlink, must be gone"
        );
        assert!(
            Path::new("/etc").exists(),
            "sanity check: the real filesystem root must be completely untouched"
        );
    }

    /// A parent directory without write permission makes `unlinkat` fail
    /// with `EACCES` regardless of the target file's own mode -- this must
    /// surface as a genuine, correctly-classified `StepFailure` (elevation
    /// is T-9.1.13's), never a silently-dropped success. A write-protected
    /// *file* is the other case, asked about before the job runs: see the
    /// `write_protected_*` tests below.
    #[tokio::test]
    async fn a_permission_denied_removal_surfaces_as_a_real_failure() {
        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.txt"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&locked.join("a.txt"))],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let report = run(fs, plan, state.path()).await;

        // Restore write permission so TempDir's own Drop can clean up.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(report.errors[0].kind, duet_types::ErrorKind::Permission);
        assert!(
            locked.join("a.txt").exists(),
            "the file must survive a denied removal"
        );
    }

    /// Root may write anything, so nothing is write-protected for it and
    /// the cases below would pass vacuously; they say so instead.
    #[track_caller]
    fn require_unprivileged(probe_dir: &Path) {
        let probe = probe_dir.join("permission-probe");
        std::fs::write(&probe, b"x").unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read(&probe).is_ok();
        std::fs::remove_file(&probe).unwrap();
        assert!(
            !readable,
            "permission bits do not bind this process (root?): run the tests as an ordinary user"
        );
    }

    async fn permanent_plan(fs: &dyn FileSystem, targets: &[VPath]) -> Plan {
        plan_delete(
            fs,
            targets,
            DeleteMode::Permanent,
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap()
    }

    /// T-5.1.8's "read-only files prompt": the planner's report names the
    /// write-protected file, and only it -- not a writable file, not a
    /// symlink to a write-protected file, not a directory.
    #[tokio::test]
    async fn write_protected_targets_names_only_the_write_protected_files() {
        let dir = TempDir::new().unwrap();
        require_unprivileged(dir.path());
        let ro = dir.path().join("ro.txt");
        let rw = dir.path().join("rw.txt");
        let link = dir.path().join("link");
        let sub = dir.path().join("sub");
        std::fs::write(&ro, b"x").unwrap();
        std::fs::write(&rw, b"y").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink(&ro, &link).unwrap();
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inner-ro.txt"), b"z").unwrap();
        std::fs::set_permissions(
            sub.join("inner-ro.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();

        let mut plan = permanent_plan(
            &LocalFs,
            &[
                vpath_for(&ro),
                vpath_for(&rw),
                vpath_for(&link),
                vpath_for(&sub),
            ],
        )
        .await;
        // Within an archive, where the path of that file is another file's.
        let within: VPath = format!("zip:file:///a.zip!{}", ro.display())
            .parse()
            .unwrap();
        plan.steps.push(Step::Remove {
            target: within,
            mode: RemoveMode::File,
            depends_on: None,
        });

        assert_eq!(
            write_protected_targets(&plan, &CancelToken::new()).unwrap(),
            vec![vpath_for(&ro)]
        );
    }

    #[tokio::test]
    async fn write_protected_targets_is_empty_when_everything_is_writable() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"x").unwrap();
        let plan = permanent_plan(&LocalFs, &[vpath_for(&a)]).await;
        assert!(
            write_protected_targets(&plan, &CancelToken::new())
                .unwrap()
                .is_empty()
        );
    }

    /// "Skip them": the write-protected file's removal becomes a `Skip`
    /// in place, the rest of the plan is untouched, and running it removes
    /// the writable file and leaves the protected one, reported as skipped.
    #[tokio::test]
    async fn skipping_write_protected_files_keeps_them_and_deletes_the_rest() {
        let dir = TempDir::new().unwrap();
        require_unprivileged(dir.path());
        let ro = dir.path().join("ro.txt");
        let rw = dir.path().join("rw.txt");
        std::fs::write(&ro, b"keep").unwrap();
        std::fs::write(&rw, b"go").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = permanent_plan(&*fs, &[vpath_for(&rw), vpath_for(&ro)]).await;
        let protected = write_protected_targets(&plan, &CancelToken::new()).unwrap();
        let plan = skip_write_protected(plan, &protected);

        assert_eq!(plan.steps.len(), 2);
        assert!(matches!(plan.steps[0], Step::Remove { .. }));
        assert_eq!(
            plan.steps[1],
            Step::Skip {
                path: vpath_for(&ro),
                reason: WRITE_PROTECTED_SKIP_REASON.to_string(),
            }
        );

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert!(!rw.exists());
        assert_eq!(std::fs::read(&ro).unwrap(), b"keep");
    }

    /// A folder is removed as a whole: with a skipped file in it, it stays, and
    /// what else is selected in it goes.
    #[tokio::test]
    async fn a_skipped_file_keeps_the_selected_folders_it_is_in() {
        let dir = TempDir::new().unwrap();
        let outer = dir.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let (ro, rw) = (inner.join("ro.txt"), inner.join("rw.txt"));
        // A name that only begins with the folder's.
        let other = dir.path().join("outer2");
        for file in [&ro, &rw, &other] {
            std::fs::write(file, b"x").unwrap();
        }
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let targets = [&outer, &inner, &rw, &ro, &other].map(|path| vpath_for(path));
        let plan = permanent_plan(&*fs, &targets).await;
        let plan = skip_write_protected(plan, &[vpath_for(&ro)]);
        assert_eq!(plan.steps.len(), 5);
        // Inner ones first: rw, ro, inner, outer, outer2.
        let kept: Vec<bool> = plan.steps.iter().map(is_write_protected_skip).collect();
        assert_eq!(kept, [false, true, true, true, false]);

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 3, "{:?}", report.skipped);
        assert!(ro.exists() && !rw.exists() && !other.exists());
    }

    /// Each before every other it is in, however many there are and by whatever way.
    #[test]
    fn what_is_in_another_comes_before_it() {
        let dir = TempDir::new().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let at = |name: &str| top.join(name);
        for folder in ["a/b/c", "a/bc", "a-b", "d/e/f", "g/h"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        // To a folder beside, to one above (a circle), and to one below.
        for (link, to) in [("a/to-e", "d/e"), ("d/e/to-top", ""), ("to-c", "a/b/c")] {
            std::os::unix::fs::symlink(at(to), at(link)).unwrap();
        }
        let names = [
            "a",
            "a-b",
            "a/b",
            "a/b/c",
            "a/bc",
            "a/to-e",
            "a/to-e/f",
            "d",
            "d/e",
            "d/e/f",
            "d/e/to-top",
            "d/e/to-top/g",
            "g",
            "g/h",
            "to-c",
            "to-c/x",
            "a/b/c/y",
            "d/e/to-top/d",
            "d/e/to-top/a/b",
            "a/to-e/to-top/a",
        ];
        let mut seed = 7_u64;
        for _ in 0..1_000 {
            let mut chosen: Vec<VPath> = names.iter().map(|name| vpath_for(&at(name))).collect();
            for i in (1..chosen.len()).rev() {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                chosen.swap(i, (seed >> 33) as usize % (i + 1));
            }
            chosen.truncate(3 + (seed >> 40) as usize % 17);
            let (ordered, inside) = sort_inner_first(chosen.clone(), &CancelToken::new()).unwrap();
            assert_eq!(ordered.len(), chosen.len());
            let place = |path: &VPath| ordered.iter().position(|at| at == path).unwrap();
            let real = |path: &VPath| {
                let path = local_path(path).unwrap();
                let folder = path.parent().unwrap().canonicalize().unwrap();
                folder.join(path.file_name().unwrap())
            };
            let stay_with = |item: &VPath| {
                let mut above = HashSet::new();
                add_with_theirs(vec![item.clone()], &inside, &mut above);
                above
            };
            for item in &chosen {
                let above = stay_with(item);
                for folder in chosen.iter().filter(|folder| *folder != item) {
                    let written = std::iter::successors(item.parent(), VPath::parent);
                    let is_written = written.into_iter().any(|at| at == *folder);
                    let is_real =
                        real(item) != real(folder) && real(item).starts_with(real(folder));
                    if is_written || is_real {
                        assert!(above.contains(folder), "{item} in {folder}: {inside:?}");
                    }
                    let is_before = place(item) < place(folder);
                    if is_real {
                        // Always: else the folder takes the item before that is compared.
                        assert!(is_before, "{item} in {folder}: {ordered:?}");
                    } else if is_written && !stay_with(folder).contains(item) {
                        // (Not in each other.)
                        assert!(is_before, "{item} by {folder}: {ordered:?}");
                    }
                }
            }
        }
    }

    /// Found by the review: with 1,878 folders, one in the other, this took over 20 s,
    /// and could not be cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn folders_one_in_the_other_are_sorted_in_no_time() {
        let dir = TempDir::new().unwrap();
        let mut path = dir.path().canonicalize().unwrap();
        let mut targets = Vec::new();
        while path.as_os_str().len() < 4000 {
            path.push("a");
            std::fs::create_dir(&path).unwrap();
            targets.push(vpath_for(&path));
        }
        assert!(targets.len() > 1_500);
        let cancel = CancelToken::new();
        let started = std::time::Instant::now();
        let (ordered, inside) = inner_first(&targets, &cancel).await.unwrap();
        let took = started.elapsed();
        println!("{} folders: {took:?}", targets.len());
        assert!(ordered.iter().eq(targets.iter().rev()));
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        let mut above = HashSet::new();
        add_with_theirs(vec![ordered[0].clone()], &inside, &mut above);
        assert!(targets.iter().all(|target| above.contains(target)));

        cancel.cancel();
        let cancelled = inner_first(&targets, &cancel).await;
        assert!(matches!(cancelled, Err(PlannerError::Cancelled)));
        // Each part of it, or it would go on for a while.
        assert!(real_places(&targets, &cancel).is_none());
        assert!(nearest_above(vec![Some(b"\0a".to_vec())], &cancel).is_none());
    }

    /// Also one it is only in through a link, with a shorter path or a longer one.
    #[tokio::test]
    async fn a_file_skipped_through_a_link_keeps_its_real_folder() {
        for link in ["link", "a/b/c/d/link"] {
            let dir = TempDir::new().unwrap();
            let outer = dir.path().join("outer");
            let folder = outer.join("folder");
            let beside = outer.join("beside");
            for file in ["folder/sub/ro.txt", "folder/rw.txt", "beside/x"] {
                let file = outer.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, b"x").unwrap();
            }
            let link = dir.path().join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&folder, &link).unwrap();
            let file = link.join("sub/ro.txt");
            let state = TempDir::new().unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let targets = [&outer, &folder, &beside, &file].map(|path| vpath_for(path));
            let plan = permanent_plan(&*fs, &targets).await;
            let kept = [vpath_for(&file)];
            let stay = plan.folders_that_stay_with(&kept);
            assert!(stay.contains(&targets[0]) && stay.contains(&targets[1]));
            assert!(!stay.contains(&targets[2]));
            let plan = skip_write_protected(plan, &kept);

            let report = run(fs, plan, state.path()).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.skipped.len(), 3, "{:?}", report.skipped);
            assert!(file.exists() && folder.join("rw.txt").exists());
            assert!(!beside.exists());
        }
    }

    /// A folder that is to stay itself does.
    #[test]
    fn a_folder_that_is_to_stay_is_not_removed() {
        let folder = vpath_for(Path::new("/tmp/some-dir"));
        let plan = Plan::new(
            vec![Step::Remove {
                target: folder.clone(),
                mode: RemoveMode::Recursive,
                depends_on: None,
            }],
            PlanOptions::default(),
        );
        let plan = skip_write_protected(plan, std::slice::from_ref(&folder));
        assert!(
            matches!(&plan.steps[0], Step::Skip { path, reason }
                if *path == folder && reason == WRITE_PROTECTED_SKIP_REASON),
            "{:?}",
            plan.steps
        );
    }

    /// A folder and a file in it, both selected in search results.
    #[tokio::test]
    async fn a_file_in_a_folder_that_goes_too_is_not_missed() {
        for to_trash in [false, true] {
            let dir = TempDir::new().unwrap();
            let folder = dir.path().join("folder");
            std::fs::create_dir_all(folder.join("deep")).unwrap();
            let file = folder.join("deep/file");
            std::fs::write(&file, "x").unwrap();
            let state = TempDir::new().unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let targets = [&folder, &file].map(|path| vpath_for(path));
            let data = dir.path().join("data");
            let mode = match to_trash {
                true => DeleteMode::Trash {
                    data_home: vpath_for(&data),
                },
                false => DeleteMode::Permanent,
            };
            let cancel = CancelToken::new();
            let plan = plan_delete(&*fs, &targets, mode, PlanOptions::default(), &cancel)
                .await
                .unwrap();
            let report = run(fs, plan, state.path()).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert!(!folder.exists());
            if to_trash {
                // One entry, whole.
                let trashed = data.join("Trash/files");
                assert_eq!(std::fs::read_dir(&trashed).unwrap().count(), 1);
                assert!(trashed.join("folder/deep/file").exists());
            }
        }
    }

    /// "Delete them too": the plan runs unchanged and the write-protected
    /// file goes like any other (its own mode does not stop `unlinkat`).
    #[tokio::test]
    async fn deleting_write_protected_files_too_removes_them() {
        let dir = TempDir::new().unwrap();
        let ro = dir.path().join("ro.txt");
        std::fs::write(&ro, b"x").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = permanent_plan(&*fs, &[vpath_for(&ro)]).await;
        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!ro.exists());
    }

    /// A cancelled request checks nothing and says so.
    #[test]
    fn write_protected_targets_stops_when_cancelled() {
        let plan = Plan::new(
            vec![Step::Remove {
                target: vpath_for(Path::new("/tmp/whatever")),
                mode: RemoveMode::File,
                depends_on: None,
            }],
            PlanOptions::default(),
        );
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            write_protected_targets(&plan, &cancel),
            Err(PlannerError::Cancelled)
        ));
    }

    /// 100 000 removals, every one of them to be skipped: linear, not
    /// quadratic (a `Vec::contains` per step took minutes here).
    #[test]
    fn skip_write_protected_scales_to_a_hundred_thousand_files() {
        let paths: Vec<VPath> = (0..100_000)
            .map(|i| vpath_for(Path::new(&format!("/tmp/many/f{i}"))))
            .collect();
        let plan = Plan::new(
            paths
                .iter()
                .map(|target| Step::Remove {
                    target: target.clone(),
                    mode: RemoveMode::File,
                    depends_on: None,
                })
                .collect(),
            PlanOptions::default(),
        );
        let started = std::time::Instant::now();
        let plan = skip_write_protected(plan, &paths);
        let took = started.elapsed();
        assert!(plan.steps.iter().all(|s| matches!(s, Step::Skip { .. })));
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    #[tokio::test]
    async fn a_missing_target_is_silently_skipped_at_plan_time() {
        let dir = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&dir.path().join("never-existed.txt"))],
            DeleteMode::Permanent,
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        assert!(plan.steps.is_empty());
    }

    /// A file inside an archive whose path there is also a real file's: the
    /// real one must not go to the trash. The backend here finds the
    /// target (as one that can read archives would), so only the planner's
    /// own refusal stands between them.
    #[tokio::test]
    async fn trashing_something_inside_an_archive_is_refused() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("a.txt");
        std::fs::write(&real, b"mine").unwrap();
        let data_home = TempDir::new().unwrap();
        let archive = duet_vfs::memfs::MemFs::new();
        archive.put(real.to_str().unwrap(), b"the member");
        let target: VPath = format!("zip:file:///a.zip!{}", real.display())
            .parse()
            .unwrap();

        let err = plan_delete(
            &archive,
            std::slice::from_ref(&target),
            DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            },
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, PlannerError::Vfs(e)
                if e.kind() == ErrorKind::Fatal && e.path() == Some(&target)),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(data_home.path()).unwrap().count(), 0);
    }

    fn data_home_vpath(dir: &TempDir) -> VPath {
        vpath_for(dir.path())
    }

    /// A real, end-to-end trash job: home trash (the target and
    /// `data_home` share a filesystem), producing a genuine `.trashinfo`
    /// file at the right path with the right content, and content landing
    /// at the matching `$trash/files/<name>` -- T-5.3.1's own AC in
    /// miniature.
    #[tokio::test]
    async fn trash_mode_moves_a_file_into_home_trash_and_writes_a_matching_trashinfo() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.txt");
        std::fs::write(&src, b"trash me").unwrap();
        let data_home = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&src)],
            DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            },
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        // Exactly a WriteTrashInfo/Rename pair, in that order, with the
        // Rename gated on the WriteTrashInfo step -- the "barrier" shape
        // the module doc comment describes.
        assert_eq!(plan.steps.len(), 2);
        assert!(matches!(plan.steps[0], Step::WriteTrashInfo { .. }));
        assert!(matches!(plan.steps[1], Step::Rename { .. }));
        assert_eq!(plan.steps[1].depends_on(), Some(0));

        let Step::WriteTrashInfo { info_path, .. } = &plan.steps[0] else {
            unreachable!()
        };
        let Step::Rename { dest, .. } = &plan.steps[1] else {
            unreachable!()
        };
        let info_path = Path::new(info_path.inner().as_str()).to_path_buf();
        let content_path = Path::new(dest.inner().as_str()).to_path_buf();
        assert_eq!(
            info_path,
            data_home.path().join("Trash/info/a.txt.trashinfo")
        );
        assert_eq!(content_path, data_home.path().join("Trash/files/a.txt"));

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!src.exists());
        assert_eq!(std::fs::read_to_string(&content_path).unwrap(), "trash me");

        let trashinfo = std::fs::read_to_string(&info_path).unwrap();
        assert!(trashinfo.starts_with("[Trash Info]\n"), "{trashinfo}");
        assert!(
            trashinfo.contains(&format!("Path={}", src.display())),
            "{trashinfo}"
        );
        assert!(trashinfo.contains("DeletionDate="), "{trashinfo}");
        let mode = std::fs::metadata(info_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// A file chosen by its path through a chosen link goes itself, as in a
    /// permanent delete: the link takes only itself along. One really in a
    /// chosen folder goes with that.
    #[tokio::test]
    async fn a_file_seen_through_a_chosen_link_goes_to_the_trash_too() {
        for link_in_folder in [false, true] {
            let dir = TempDir::new().unwrap();
            let (away, folder) = (dir.path().join("away"), dir.path().join("folder"));
            std::fs::create_dir(&away).unwrap();
            std::fs::create_dir(&folder).unwrap();
            for file in ["chosen", "stays"] {
                std::fs::write(away.join(file), file).unwrap();
            }
            std::fs::write(folder.join("in it"), "").unwrap();
            let link = match link_in_folder {
                true => folder.join("link"),
                false => dir.path().join("link"),
            };
            std::os::unix::fs::symlink(&away, &link).unwrap();
            let mut targets = vec![folder.clone(), folder.join("in it"), link.join("chosen")];
            if !link_in_folder {
                targets.push(link.clone());
            }
            let targets: Vec<VPath> = targets.iter().map(|t| vpath_for(t)).collect();

            let data_home = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let mode = DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            };
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let plan = plan_delete(&*fs, &targets, mode, options, &cancel).await;
            let report = run(fs, plan.unwrap(), state.path()).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert!(!folder.exists() && link.symlink_metadata().is_err());
            assert!(!away.join("chosen").exists() && away.join("stays").exists());
            let trash = data_home.path().join("Trash/files");
            assert_eq!(std::fs::read(trash.join("chosen")).unwrap(), b"chosen");
            assert!(trash.join("folder/in it").exists() && !trash.join("in it").exists());

            // It comes back to where it was, without the link.
            let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
            let entries = duet_platform::trash::list_trash_entries(data_home.path()).unwrap();
            let mut entries = entries.into_iter();
            let entry = entries.find(|e| e.content_path == trash.join("chosen"));
            restore(fs, entry.unwrap(), state.path()).await;
            assert_eq!(std::fs::read(away.join("chosen")).unwrap(), b"chosen");
            assert!(link.symlink_metadata().is_err());
        }
    }

    async fn restore(fs: Arc<dyn FileSystem>, entry: TrashEntry, state: &Path) {
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let plan = crate::plan_trash_restore(&*fs, &[entry], options, &cancel).await;
        let report = run(fs, plan.unwrap(), state).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    /// Through a link that stays, it goes back the same way.
    #[tokio::test]
    async fn a_file_trashed_through_a_link_that_stays_comes_back() {
        let dir = TempDir::new().unwrap();
        let (away, link) = (dir.path().join("away"), dir.path().join("link"));
        std::fs::create_dir(&away).unwrap();
        std::fs::write(away.join("chosen"), "chosen").unwrap();
        std::os::unix::fs::symlink(&away, &link).unwrap();
        let data_home = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let mode = DeleteMode::Trash {
            data_home: data_home_vpath(&data_home),
        };
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let targets = [vpath_for(&link.join("chosen"))];
        let plan = plan_delete(&*fs, &targets, mode, options, &cancel).await;
        let report = run(fs.clone(), plan.unwrap(), state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!away.join("chosen").exists());

        let mut entries = duet_platform::trash::list_trash_entries(data_home.path()).unwrap();
        assert_eq!(entries[0].original_path, link.join("chosen"));
        restore(fs, entries.remove(0), state.path()).await;
        assert_eq!(std::fs::read(away.join("chosen")).unwrap(), b"chosen");
    }

    /// The freedesktop-spec-mandated collision behaviour: trashing two
    /// different files that happen to share a basename must not silently
    /// overwrite (or skip) the second one, and each one's `.trashinfo`
    /// must be paired with the *same* disambiguated name its content
    /// actually landed at -- the exact correctness property plan-time
    /// (not execution-time) name resolution exists to guarantee (see the
    /// module doc comment's "Why plan-time name resolution" cross-
    /// reference to `duet_platform::trash`).
    #[tokio::test]
    async fn two_same_named_targets_get_paired_disambiguated_trashinfo_and_content() {
        let dir_a = TempDir::new().unwrap();
        let dir_b = TempDir::new().unwrap();
        let src_a = dir_a.path().join("dup.txt");
        let src_b = dir_b.path().join("dup.txt");
        std::fs::write(&src_a, b"first").unwrap();
        std::fs::write(&src_b, b"second").unwrap();
        let data_home = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&src_a), vpath_for(&src_b)],
            DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            },
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(plan.steps.len(), 4);

        let report = run(fs, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty());

        let files_dir = data_home.path().join("Trash/files");
        let info_dir = data_home.path().join("Trash/info");
        assert_eq!(
            std::fs::read_to_string(files_dir.join("dup.txt")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(files_dir.join("dup (2).txt")).unwrap(),
            "second"
        );
        let info_first = std::fs::read_to_string(info_dir.join("dup.txt.trashinfo")).unwrap();
        let info_second = std::fs::read_to_string(info_dir.join("dup (2).txt.trashinfo")).unwrap();
        assert!(
            info_first.contains(&format!("Path={}", src_a.display())),
            "{info_first}"
        );
        assert!(
            info_second.contains(&format!("Path={}", src_b.display())),
            "{info_second}"
        );
    }

    /// The `WriteTrashInfo` -> `Rename` `depends_on` gate actually blocks
    /// the content move when the sidecar write fails -- mirroring
    /// T-5.1.7's own hardlink-graph dependency-gating test pattern (a
    /// dependent step must never run past a prerequisite that didn't
    /// succeed).
    #[tokio::test]
    async fn a_failed_write_trash_info_step_blocks_its_dependent_rename() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.txt");
        std::fs::write(&src, b"keep me").unwrap();
        let data_home = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&src)],
            DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            },
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let Step::WriteTrashInfo { info_path, .. } = &plan.steps[0] else {
            unreachable!()
        };
        let info_dir = Path::new(info_path.inner().as_str())
            .parent()
            .unwrap()
            .to_path_buf();
        // `plan_delete` already created `info_dir` (via `duet_platform::
        // trash`'s own directory-creation side effect) -- strip write
        // permission from it after the fact so the step's own `open_write`
        // genuinely fails at execution time.
        std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let report = run(fs, plan, state.path()).await;

        // Restore write permission so TempDir's own Drop can clean up.
        std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(report.errors[0].kind, duet_types::ErrorKind::Permission);
        assert!(
            src.exists(),
            "the dependency-gated Rename must never have run -- the source must survive"
        );
        assert!(
            !data_home.path().join("Trash/files/a.txt").exists(),
            "no content should have moved when its own .trashinfo write failed"
        );
    }

    /// A crash landing between `WriteTrashInfo`'s own `Completion` and the
    /// paired `Rename`'s own `Completion` (`Intent` recorded -- the
    /// executor always durably declares intent before attempting a step's
    /// side effect -- but the rename itself, or its `Completion` record,
    /// never landed; the exact window the module doc comment -- and
    /// `duet_platform::trash`'s own -- both call out as safe: recoverable,
    /// not silently lost, mirroring `journal.rs`'s own established "step 0
    /// fully completed, step 1 has an `Intent` with no `Completion`" crash-
    /// window shape) is resumable via the *real*
    /// `journal::JournalReader::scan` + `recovery::plan_from_recovery` +
    /// `executor::execute` path already merged by T-5.2.5, not a
    /// hand-simulated stand-in -- this is the proof the new
    /// `Step::WriteTrashInfo` variant is genuinely wired into every
    /// exhaustive match it needed to join (`Step::depends_on`,
    /// `rerun::depends_on_mut`, `executor::dispatch`), not merely
    /// compiling in isolation.
    #[tokio::test]
    async fn a_crash_between_write_trash_info_and_rename_recovers_via_the_real_resume_path() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.txt");
        std::fs::write(&src, b"trash me").unwrap();
        let data_home = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let job_id = crate::job::JobId(42);

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_delete(
            &*fs,
            &[vpath_for(&src)],
            DeleteMode::Trash {
                data_home: data_home_vpath(&data_home),
            },
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(plan.steps.len(), 2);

        // Simulate the crash by hand-driving the journal to exactly the
        // "WriteTrashInfo completed, Rename never even started" state --
        // and *actually performing* WriteTrashInfo's own effect first, so
        // on-disk state matches what the journal claims (otherwise this
        // would be testing "resume re-attempts a step whose Completion was
        // journaled but whose effect never happened," a different and
        // less realistic scenario than the crash window this test targets).
        {
            let mut journal = crate::journal::Journal::open(job_id, state.path()).unwrap();
            journal
                .append(&crate::journal::JournalRecord::JobStarted {
                    job_id,
                    started_at: duet_types::Timestamp::EPOCH,
                    plan: plan.clone(),
                    kind: crate::job::JobKind::Delete { permanent: false },
                })
                .unwrap();
            journal
                .append(&crate::journal::JournalRecord::Intent {
                    step_index: 0,
                    step: plan.steps[0].clone(),
                    partial_name: None,
                })
                .unwrap();
            let Step::WriteTrashInfo { info_path, content } = &plan.steps[0] else {
                unreachable!()
            };
            std::fs::write(Path::new(info_path.inner().as_str()), content).unwrap();
            journal
                .append(&crate::journal::JournalRecord::Completion {
                    step_index: 0,
                    not_tried: false,
                    outcome: crate::journal::StepOutcome::Succeeded,
                    made: None,
                })
                .unwrap();
            // Step 1 (the Rename): its own Intent is recorded -- the
            // executor always journals Intent before attempting a step's
            // side effect -- but the crash lands before the rename itself
            // (or its Completion) ever happens, so the source is still at
            // its original path.
            journal
                .append(&crate::journal::JournalRecord::Intent {
                    step_index: 1,
                    step: plan.steps[1].clone(),
                    partial_name: None,
                })
                .unwrap();
        }

        let reports = crate::journal::JournalReader::scan(state.path()).unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.incomplete_steps, vec![1]);
        assert!(src.exists(), "content must still be at its original path");
        assert!(
            data_home.path().join("Trash/info/a.txt.trashinfo").exists(),
            "the .trashinfo sidecar must already be durable"
        );

        // Resume via the real recovery machinery -- not a hand-rolled
        // stand-in.
        let resume_plan = crate::recovery::plan_from_recovery(report);
        assert_eq!(resume_plan.steps.len(), 1);
        assert!(matches!(resume_plan.steps[0], Step::Rename { .. }));
        assert_eq!(
            resume_plan.steps[0].depends_on(),
            None,
            "WriteTrashInfo wasn't in the redo set (it already succeeded), so rebuild_subset \
             must clear the now-dangling dependency rather than leave a stale index"
        );

        let journal = crate::journal::Journal::open(job_id, state.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let control = crate::executor::ExecutionControl::new();
        let resume_report = crate::executor::execute(
            fs,
            job_id,
            crate::job::JobKind::Delete { permanent: false },
            resume_plan,
            journal,
            1,
            tx,
            control,
            None,
        )
        .await;

        assert!(
            resume_report.errors.is_empty(),
            "{:?}",
            resume_report.errors
        );
        assert!(
            !src.exists(),
            "resume must have completed the interrupted move"
        );
        assert_eq!(
            std::fs::read_to_string(data_home.path().join("Trash/files/a.txt")).unwrap(),
            "trash me"
        );
    }
}
