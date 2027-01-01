// SPDX-License-Identifier: MIT
//! [`plan_move`] — T-5.1.5's async, cancellable move planner: same-device
//! entries become a single zero-cost [`Step::Rename`]; cross-device entries
//! become the `CopyFile`(+`Verify`)+`Remove` sequence [`Step::Rename`]'s own
//! doc comment already describes design.md §9.3 as requiring ("Never
//! unlink before the destination is durable").
//!
//! # Where the same-device-vs-cross-device decision is made, and why
//!
//! At plan time, not execution time — comparing [`duet_types::Metadata::
//! dev`] between each top-level source and `dest_dir` (already populated by
//! every `FileSystem::stat` call; no new trait method, nothing backend
//! -specific). Two reasons this beats "always emit `Rename`, let the
//! executor catch `EXDEV` and fall back dynamically":
//!
//! - `Plan::compute_totals` gives `Step::Rename` zero weight in
//!   `PlanTotals.bytes`/`files` (it's genuinely free — no content moves).
//!   If cross-device-ness weren't known until execution, a `Plan` full of
//!   `Rename` steps that actually turn into real copies at run time would
//!   report **zero planned bytes** for exactly the slow, large-file moves
//!   FR-OPS-03's honest-progress reporting matters most for.
//! - A `renameat2` call that's going to fail `EXDEV` has no partial-work
//!   cost worth saving by trying anyway (unlike, say, `copy_file_range`,
//!   which `duet_vfs::local::probe::accelerated_copy` tries reactively
//!   because there's no cheaper way to know in advance) — an up-front
//!   `stat`-based check (already needed for sizing/existence) is free.
//!
//! # The dependency-gating problem this module's output depends on
//!
//! A cross-device move's `Remove` of the source must never run if its
//! `CopyFile` (or, when `PlanOptions::verify` is set, the `Verify` after
//! it) failed or never ran — the executor's own step loop previously had
//! no mechanism to make one step's execution contingent on another's
//! outcome at all (it advanced through `Failed`/`Skipped` outcomes
//! unconditionally). [`Step::Remove`]/[`Step::Verify`]'s `depends_on`
//! field and the executor's own dependency-gating logic (see
//! `executor::dependency_block_reason`) are what this module's emitted
//! steps rely on for that guarantee — every `Remove`/`Verify` this
//! function emits for a cross-device entry sets `depends_on` to the exact
//! step index it needs to have `Succeeded` -- nothing less clears the
//! gate; see that function's own doc comment for why a prerequisite that
//! was merely skipped must block too.
//!
//! # Why this doesn't reuse [`crate::planner::plan_copy`] directly
//!
//! `plan_copy`'s `Step::CreateDir` steps carry only a `dest` path, not the
//! source directory they came from — there is no way to reconstruct "which
//! source directory does this `CreateDir` correspond to" from `plan_copy`'s
//! output alone, which this module needs in order to know which source
//! subdirectories to eventually `Remove` (deepest first, once everything
//! inside them is gone). Rather than changing `plan_copy`'s already-shipped
//! step shape to carry data only a move ever needs, this module walks the
//! cross-device subtree itself, tracking both sides of every directory
//! pair — a small, deliberate amount of duplication with `plan_copy`'s own
//! BFS structure, not an oversight.
//!
//! # Scope cuts made here, disclosed rather than silently assumed
//!
//! Mirroring [`crate::planner`]'s own precedent:
//!
//! - **No destination conflict pre-check** (every step's `conflict` field
//!   is `None`) — same reasoning `plan_copy`'s own module doc comment
//!   already gives.
//! - **A subtree is assumed to stay on one device throughout its own
//!   walk** — the same-device-vs-cross-device decision is made once per
//!   top-level source (from its own `stat`), not re-checked per descendant.
//!   A folder with another drive mounted in it is refused across devices
//!   ([`PlannerError::MountedInside`]), or the drive would be emptied; on the
//!   same device the rename takes the mount along.

//!
//! # Symlinks and special files (FR-OPS-01)
//!
//! - **Same device:** the entry is renamed whatever it is. `rename` moves
//!   a symlink as the link itself and is just as happy with a fifo, a
//!   socket or a device node, so phase 1 makes no distinction by kind.
//! - **Across devices, a symlink** is recreated at the destination with
//!   the same stored text ([`Step::Symlink`], never followed) and the
//!   source link is then removed by a `Remove` gated on that step --
//!   exactly how a file's removal is gated on its copy, and with the same
//!   meaning: no `Succeeded` link at the destination, no removal. No
//!   `Verify` sits between them (there is no content to hash; the link's
//!   text is what `symlinkat` was given).
//! - **Across devices, a fifo, socket or device node** cannot be carried
//!   over. It becomes a [`Step::Skip`] that puts the entry and the reason
//!   in the job's report, and *no* `Remove` is planned for it: it stays in
//!   the source. So does every directory above it, because the `EmptyDir`
//!   removal of a directory that still holds something is itself a skip
//!   (see phase 4).

use std::collections::VecDeque;

use duet_types::{EntryKind, Metadata, VPath};
use duet_vfs::{FileSystem, ListFields, ListOpts};
use futures_util::StreamExt;

use crate::anchor::AnchorBuilder;
use crate::chosen::Chosen;
use crate::destination::{Destination, Target};
use crate::job::JobKind;
use crate::plan::{Plan, PlanOptions};
use crate::planner::{
    CancelToken, Carry, HardlinkGraph, PlannerError, TopLevel, folder_made_with, metadata_to_patch,
    non_regular_step, refuse_mounted, refuse_move_out, top_level_destinations,
};
use crate::step::{RemoveMode, Step, VerifyAlgorithm};

/// A cross-device top-level source: its own `dest` path (already resolved
/// via `dest_dir.join(basename)`) and `stat`-ed metadata, carried forward
/// from the initial same-device-vs-cross-device pass so the subtree walk
/// doesn't have to `stat` it a second time.
struct CrossDeviceEntry {
    source: VPath,
    dest: VPath,
    meta: Metadata,
    /// See `planner::TopLevel::conflict`.
    conflict: Option<crate::conflict::ConflictPolicy>,
}

/// One directory still to descend into during the cross-device subtree
/// walk — both sides of the pair, since (unlike [`crate::planner::
/// plan_copy`]) this module needs the source side back later to build
/// `Remove` steps for it. See the module doc comment's "Why this doesn't
/// reuse `plan_copy`" section.
struct PendingDir {
    source: VPath,
    dest: VPath,
}

/// A `CreateDir`/`CopyFile` step's index, destination, and source metadata,
/// recorded so its own `Step::SetMeta` follow-up can be deferred to the
/// very end of the plan (T-5.1.6) instead of interleaved right after it --
/// see `planner::DeferredMeta`'s own doc comment for the full reasoning
/// (directory mtimes, and keeping `execute`'s copy-class batching intact).
/// Duplicated here rather than shared with `planner`'s own private type
/// since the two walks otherwise share nothing else structurally.
struct DeferredMeta {
    step_index: u32,
    dest: VPath,
    meta: Metadata,
}

/// A `CopyFile` step recorded so a later occurrence of the same source
/// inode can be linked to it instead of copied again (T-5.1.7), deferred
/// to the end of the plan same as `DeferredMeta` -- see
/// `planner::DeferredLink`'s own doc comment.
struct DeferredLink {
    /// This entry's own original source path -- needed so phase 3 can
    /// still remove it after the eventual `Step::Link` succeeds; a
    /// deduped entry is still part of the move.
    entry_source: VPath,
    /// The already-planned `CopyFile` destination this hardlinks to.
    link_source: VPath,
    dest: VPath,
    depends_on: u32,
}

/// Walks `sources` (each moved as a child of `dest`, keeping its own
/// basename, or the only one to the new name `dest` is — mirroring
/// `plan_copy`'s own convention) and returns the
/// materialised, totalled [`Plan`] a `JobKind::Move` job would run. Async
/// and cancellable per design.md §9.3, via the same [`CancelToken`]
/// `plan_copy` uses.
///
/// See the module doc comment for the full design: same-device entries
/// become a single [`Step::Rename`]; cross-device entries become
/// `CreateDir`/`CopyFile` steps (batched together, for `execute`'s own
/// concurrency to parallelise exactly as it would for a plain copy) followed
/// by dependency-gated `Verify` (if `options.verify`) and `Remove` steps.
pub async fn plan_move(
    fs: &dyn FileSystem,
    sources: &[VPath],
    dest: impl Into<Target<'_>>,
    options: PlanOptions,
    cancel: &CancelToken,
) -> Result<Plan, PlannerError> {
    refuse_move_out(sources)?;
    let destination = Destination::new(fs, sources, dest.into(), cancel).await?;
    let mut steps = destination.steps();
    // The folders this job works in and their devices, so the executor
    // can stop it if one is unmounted underneath it (`crate::anchor`).
    let mut anchors = AnchorBuilder::default();
    anchors.destination(fs, &destination.there).await;

    // Phase 1: same-device vs cross-device, per top-level source.
    let mut cross_device: Vec<CrossDeviceEntry> = Vec::new();
    // Items of the same name are renamed apart here, before anything is
    // planned for them -- see `crate::planner`'s "Items with the same
    // name": a move of `a/mod.rs` and `b/mod.rs` must not end with one file.
    let (top_level, renamed) =
        top_level_destinations(fs, sources, &destination, JobKind::Move, cancel).await?;
    let mut chosen = Chosen::now();
    // Of the folder itself: a link to it can be on another drive.
    let dest_dev = destination.dev;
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

        // Whatever kind of entry this is: a rename carries a symlink (as
        // the link itself), a fifo, a socket or a device node as readily
        // as a file. Kind only matters across devices, in phase 2.
        let same_device = matches!((meta.dev, dest_dev), (Some(a), Some(b)) if a == b);
        if same_device {
            chosen.add(steps.len(), &meta);
            steps.push(Step::Rename {
                source: source.clone(),
                dest,
                conflict,
                depends_on: None,
            });
        } else {
            cross_device.push(CrossDeviceEntry {
                source: source.clone(),
                dest,
                meta,
                conflict,
            });
        }
    }

    // Their sources are removed one by one at the end. (A rename takes what is
    // mounted in a folder along.)
    let removed: Vec<VPath> = cross_device
        .iter()
        .map(|entry| entry.source.clone())
        .collect();
    refuse_mounted(fs, &removed, true, cancel).await?;

    // Phase 2: walk every cross-device entry's subtree (BFS, mirroring
    // `plan_copy`), collecting each file entry's own source/dest/producing-
    // step (for phase 3), source-side directory paths in discovery order
    // (for phase 4), and every entry's own metadata for a deferred
    // `SetMeta` (T-5.1.6, phase 5 below). T-5.1.7: a file whose inode has
    // already been copied under this job becomes a deferred `Step::Link`
    // (phase 2.5) instead of a second `CopyFile` -- see `HardlinkGraph`'s
    // own doc comment.
    let mut queue: VecDeque<PendingDir> = VecDeque::new();
    // Each with the step that makes its counterpart.
    let mut source_dirs: Vec<(VPath, u32)> = Vec::new();
    let mut deferred_meta: Vec<DeferredMeta> = Vec::new();
    let mut deferred_links: Vec<DeferredLink> = Vec::new();
    let mut hardlinks = HardlinkGraph::default();
    // (entry's own source, entry's own dest, step index that produced
    // dest) for every file entry, whether a real `CopyFile` (index known
    // immediately) or a hardlink-graph dedup (index only known once phase
    // 2.5 below actually emits its `Step::Link`) -- phase 3 removes each
    // entry's own source once its own destination is durable, regardless
    // of which of the two produced it.
    let mut file_sources: Vec<(VPath, VPath, u32)> = Vec::new();
    // FR-OPS-01: `(source, step)` for every entry that is neither a
    // directory nor a regular file -- its `Symlink` or `Skip` step, emitted
    // in phase 2.5 so it does not split the `CopyFile` batches.
    let mut non_regular: Vec<(VPath, Step)> = Vec::new();

    for entry in &cross_device {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        match entry.meta.kind {
            EntryKind::Directory => {
                steps.push(Step::CreateDir {
                    dest: entry.dest.clone(),
                    mode: folder_made_with(&entry.meta),
                });
                deferred_meta.push(DeferredMeta {
                    step_index: (steps.len() - 1) as u32,
                    dest: entry.dest.clone(),
                    meta: entry.meta.clone(),
                });
                source_dirs.push((entry.source.clone(), (steps.len() - 1) as u32));
                queue.push_back(PendingDir {
                    source: entry.source.clone(),
                    dest: entry.dest.clone(),
                });
            }
            EntryKind::File => {
                if let Some((link_source, link_depends_on)) = hardlinks.lookup(&entry.meta) {
                    deferred_links.push(DeferredLink {
                        entry_source: entry.source.clone(),
                        link_source,
                        dest: entry.dest.clone(),
                        depends_on: link_depends_on,
                    });
                } else {
                    steps.push(Step::CopyFile {
                        source: entry.source.clone(),
                        dest: entry.dest.clone(),
                        size: entry.meta.size,
                        conflict: entry.conflict,
                    });
                    let copy_step = (steps.len() - 1) as u32;
                    hardlinks.insert(&entry.meta, entry.dest.clone(), copy_step);
                    file_sources.push((entry.source.clone(), entry.dest.clone(), copy_step));
                    deferred_meta.push(DeferredMeta {
                        step_index: copy_step,
                        dest: entry.dest.clone(),
                        meta: entry.meta.clone(),
                    });
                }
            }
            _ => non_regular.push((
                entry.source.clone(),
                non_regular_step(
                    &entry.source,
                    entry.dest.clone(),
                    &entry.meta,
                    Carry::MoveAcrossDevices,
                ),
            )),
        }
    }

    // T-5.1.6: full metadata (xattrs/ACL/SELinux label included), not just
    // mode -- mirrors `plan_copy`'s own upgrade from `MODE`-only.
    let list_opts = ListOpts {
        fields: ListFields::all(),
        follow_symlinks: false,
    };
    while let Some(dir) = queue.pop_front() {
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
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
                            mode: folder_made_with(&entry.metadata),
                        });
                        deferred_meta.push(DeferredMeta {
                            step_index: (steps.len() - 1) as u32,
                            dest: dest.clone(),
                            meta: entry.metadata.clone(),
                        });
                        source_dirs.push((source.clone(), (steps.len() - 1) as u32));
                        queue.push_back(PendingDir { source, dest });
                    }
                    EntryKind::File => {
                        if let Some((link_source, link_depends_on)) =
                            hardlinks.lookup(&entry.metadata)
                        {
                            deferred_links.push(DeferredLink {
                                entry_source: source,
                                link_source,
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
                            file_sources.push((source, dest.clone(), copy_step));
                            deferred_meta.push(DeferredMeta {
                                step_index: copy_step,
                                dest,
                                meta: entry.metadata,
                            });
                        }
                    }
                    _ => {
                        let step = non_regular_step(
                            &source,
                            dest,
                            &entry.metadata,
                            Carry::MoveAcrossDevices,
                        );
                        non_regular.push((source, step));
                    }
                }
            }
        }
    }

    // Again: what was mounted during the walk was listed.
    refuse_mounted(fs, &removed, true, cancel).await?;

    // Phase 2.5 (T-5.1.7): emit every deferred hardlink now, before phase
    // 3 -- phase 3 needs each one's own step index to gate its entry's
    // Remove(source) on, which doesn't exist until the Link step is
    // actually in `steps`. Emitting them as one block here (rather than
    // interleaved during the walk above) keeps every `CopyFile` run in
    // phase 2 unbroken for `execute`'s copy-class batching, same reasoning
    // as `SetMeta`'s own deferral.
    for link in deferred_links {
        let dest = link.dest.clone();
        steps.push(Step::Link {
            source: link.link_source,
            dest: link.dest,
            original: Some(link.entry_source.clone()),
            depends_on: Some(link.depends_on),
        });
        file_sources.push((link.entry_source, dest, (steps.len() - 1) as u32));
    }

    // Phase 2.5, continued (FR-OPS-01): every symlink to recreate and
    // every special file to report. A recreated link's source is removed
    // in phase 3, gated on the `Symlink` step itself; a `Skip` gates
    // nothing and gets no removal -- that source stays.
    let mut link_sources: Vec<(VPath, u32)> = Vec::new();
    for (source, step) in non_regular {
        let recreated = matches!(step, Step::Symlink { .. });
        steps.push(step);
        if recreated {
            link_sources.push((source, (steps.len() - 1) as u32));
        }
    }

    // Phase 3: for every file entry (a real `CopyFile` or a hardlink-graph
    // `Link` alike), append its (optional Verify, then) Remove of the
    // source -- each depends_on the step that actually produced its own
    // destination, per the module doc comment's dependency-gating
    // explanation. A deduped entry is still part of the move: its source
    // must be removed too, once its own `Link` step (not the *first*
    // occurrence's `CopyFile`) has durably succeeded.
    for (source, dest, produced_by) in file_sources {
        let remove_depends_on = if options.verify {
            steps.push(Step::Verify {
                source: source.clone(),
                dest,
                algorithm: VerifyAlgorithm::Blake3,
                depends_on: Some(produced_by),
            });
            (steps.len() - 1) as u32
        } else {
            produced_by
        };
        steps.push(Step::Remove {
            target: source,
            mode: RemoveMode::File,
            depends_on: Some(remove_depends_on),
        });
    }

    // Phase 3, for symlinks: the source link goes once the destination
    // link exists -- `depends_on` its `Symlink` step, which the executor
    // honours only for `Succeeded` (`executor::dependency_block_reason`).
    // A link the job skipped (a name conflict at the destination, say) or
    // failed to create therefore keeps its source. `RemoveMode::File`
    // unlinks the link itself, never what it points at.
    for (source, created_by) in link_sources {
        steps.push(Step::Remove {
            target: source,
            mode: RemoveMode::File,
            depends_on: Some(created_by),
        });
    }

    // Phase 4: remove now-hopefully-empty source directories, deepest
    // first -- reversing BFS discovery order puts every depth-N directory
    // before any depth-(N-1) one, which is exactly "children before
    // parents." One that still has something in it (a contained copy failed
    // or was skipped) refuses to go: `executor::remove_step` reports the
    // `ENOTEMPTY` as `Skipped`. An empty one would not refuse, so each is
    // gated on the step that makes its counterpart, which the executor
    // flushes before the removal (`executor::settle_made_entry`).
    for (dir_source, made_by) in source_dirs.into_iter().rev() {
        steps.push(Step::Remove {
            target: dir_source,
            mode: RemoveMode::EmptyDir,
            depends_on: Some(made_by),
        });
    }

    // Phase 5 (T-5.1.6): every cross-device entry's own `SetMeta` follow-up
    // lands last, after everything above -- see `planner::DeferredMeta`'s
    // own doc comment (directory mtimes, and keeping every `CopyFile` run
    // in phase 2 unbroken for `execute`'s copy-class batching). Order
    // relative to phase 3/4's `Verify`/`Remove` steps doesn't matter:
    // `SetMeta` only ever targets `dest`, never the source paths phase 3/4
    // touch.
    for entry in deferred_meta {
        steps.push(Step::SetMeta {
            target: entry.dest,
            patch: metadata_to_patch(&entry.meta),
            depends_on: Some(entry.step_index),
        });
    }

    let plan = Plan::new(steps, options)
        .with_anchors(anchors.finish())
        .with_roots(crate::plan::roots_of(sources, Some(&destination.there)))
        .with_first_made(destination.makes_first())
        .with_renamed(renamed)
        .with_chosen(chosen)
        .with_recorded_roots(fs)
        .await;
    destination.confirm(plan).await
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use duet_types::{Caps, ErrorKind, MetaPatch, Result, UnixPathBuf, VfsError};
    use duet_vfs::{
        AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, LocalFs, Mode,
        RemoveKind, RenameFlags, VolumeStats, WriteOpts,
    };
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::*;
    use crate::executor::{ExecutionControl, execute};
    use crate::job::{JobId, JobKind, JobReport};
    use crate::journal::Journal;
    use crate::step::StepKind;

    fn vpath_for(dir: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(dir.to_str().unwrap()).unwrap())
    }

    async fn run(fs: Arc<dyn FileSystem>, job_id: u64, plan: Plan, state_dir: &Path) -> JobReport {
        let journal = Journal::open(JobId(job_id), state_dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let control = ExecutionControl::new();
        execute(
            fs,
            JobId(job_id),
            JobKind::Move,
            plan,
            journal,
            2,
            tx,
            control,
            None,
        )
        .await
    }

    /// A `FileSystem` test double wrapping a real [`LocalFs`], whose `stat`
    /// reports a fake, deliberately-different `dev` for any path under
    /// `foreign_prefix` -- lets `plan_move`'s tests exercise genuine
    /// cross-device planning/execution without needing a second real
    /// mounted filesystem available in the test environment. Every other
    /// method delegates straight through to the real backend, so the
    /// actual copy/remove/rename operations are entirely real.
    struct FakeDeviceFs {
        inner: LocalFs,
        foreign_prefix: String,
        /// Optional: `open_read` fails with this classification for any
        /// path whose name contains this substring -- used to inject a
        /// genuine copy failure for the "never removes an unverified
        /// source" test, mirroring T-5.1.4's own injection-test precedent.
        fail_read_containing: Option<(String, ErrorKind)>,
        /// Optional: every `symlink` call fails with this classification.
        fail_symlink: Option<ErrorKind>,
        /// Optional: `sync` fails for any path containing this substring.
        fail_sync_containing: Option<String>,
        /// Optional: the first `sync` of exactly this path fails with this
        /// classification; later ones, and `confirm_flushed`, succeed.
        fail_first_sync_of: Option<(String, ErrorKind)>,
        failed_first: std::sync::atomic::AtomicBool,
        /// Optional: the first `sync` of exactly this path cancels the job.
        cancel_at_sync_of: Option<(String, ExecutionControl)>,
        /// Another program replaces each file `"after its rename"` or
        /// `"while it is flushed"`, on a filesystem whose inode numbers are
        /// stable.
        replaced: Option<&'static str>,
        /// Another program takes the first file away right after its rename,
        /// as one that watches the folder does.
        takes_first: bool,
        /// It has a flush for the whole filesystem.
        whole: bool,
        /// `sync_published` flushes the folder only, as on `ext4`.
        entry_is_only_a_name: bool,
        /// Optional: once this many copies were renamed into place, the
        /// device under `foreign_prefix` is gone, and the kernel reports it
        /// as `ext4` does: the first `sync` after it fails, every later one
        /// *succeeds*, and only `confirm_flushed` tells. Noted as `died`.
        dies_after_renames: Option<usize>,
        renames: std::sync::atomic::AtomicUsize,
        /// The one failure the kernel reports was reported.
        reported: std::sync::atomic::AtomicBool,
        /// `rename`, `link`, `symlink`, `sync`, `confirm_flushed` and
        /// `remove` calls that got as far as the backend, in the order they
        /// were made -- what the "durable before its source is removed"
        /// tests read.
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeDeviceFs {
        fn new(foreign_prefix: &Path) -> Self {
            FakeDeviceFs {
                inner: LocalFs,
                foreign_prefix: foreign_prefix.to_str().unwrap().to_string(),
                fail_read_containing: None,
                fail_symlink: None,
                fail_sync_containing: None,
                fail_first_sync_of: None,
                failed_first: Default::default(),
                cancel_at_sync_of: None,
                replaced: None,
                takes_first: false,
                whole: false,
                entry_is_only_a_name: false,
                dies_after_renames: None,
                renames: Default::default(),
                reported: Default::default(),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn note(&self, call: &str, p: &VPath) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{call} {}", p.inner().as_str()));
        }

        /// Whether `p` is on the device that is gone.
        fn is_gone(&self, p: &VPath) -> bool {
            p.inner().as_str().starts_with(&self.foreign_prefix)
                && self
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|call| call == "died ")
        }
    }

    fn replace(at: &VPath) {
        let at = Path::new(at.inner().as_str());
        std::fs::write(at.with_extension("theirs"), b"theirs").unwrap();
        std::fs::rename(at.with_extension("theirs"), at).unwrap();
    }

    #[async_trait::async_trait]
    impl FileSystem for FakeDeviceFs {
        fn scheme(&self) -> &'static str {
            self.inner.scheme()
        }
        fn caps(&self) -> Caps {
            self.inner.caps()
        }
        fn caps_for(&self, p: &VPath) -> Caps {
            self.inner.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: ListOpts,
        ) -> futures_util::stream::BoxStream<'_, Result<Vec<DirEntry>>> {
            self.inner.read_dir(p, opts)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
            let mut meta = self.inner.stat(p, follow).await?;
            if p.inner().as_str().starts_with(&self.foreign_prefix) {
                meta.dev = Some(u64::MAX);
            }
            Ok(meta)
        }
        async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
            if let Some((needle, kind)) = &self.fail_read_containing
                && p.inner().as_str().contains(needle.as_str())
            {
                return Err(Box::new(
                    VfsError::new(*kind, "injected failure for testing").with_path(p.clone()),
                ));
            }
            self.inner.open_read(p).await
        }
        async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
            self.note("remove", p);
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await?;
            self.note("rename", to);
            if self.replaced == Some("after its rename") {
                replace(to);
            }
            if self.takes_first && self.renames.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                self.inner.remove(to, RemoveKind::File).await?;
            }
            let count = 1 + self
                .renames
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.dies_after_renames == Some(count) {
                self.calls.lock().unwrap().push("died ".to_string());
            }
            Ok(())
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.note("link", dest);
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.note("symlink", link_path);
            if let Some(kind) = self.fail_symlink {
                return Err(Box::new(
                    VfsError::new(kind, "injected failure for testing")
                        .with_path(link_path.clone()),
                ));
            }
            self.inner.symlink(target, link_path).await
        }
        async fn sync(&self, p: &VPath) -> Result<()> {
            self.note("sync", p);
            if let Some((path, control)) = &self.cancel_at_sync_of
                && p.inner().as_str() == path
            {
                control.cancel();
            }
            if let Some(needle) = &self.fail_sync_containing
                && p.inner().as_str().contains(needle.as_str())
            {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Fatal, "injected fsync failure").with_path(p.clone()),
                ));
            }
            if let Some((path, kind)) = &self.fail_first_sync_of
                && p.inner().as_str() == path
                && !self
                    .failed_first
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Box::new(
                    VfsError::new(*kind, "injected first failure").with_path(p.clone()),
                ));
            }
            if self.is_gone(p)
                && !self
                    .reported
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Fatal, "Input/output error").with_path(p.clone()),
                ));
            }
            self.inner.sync(p).await
        }
        async fn sync_fs(&self, p: &VPath) -> Result<duet_vfs::SyncFsOutcome> {
            if !self.whole {
                return Ok(duet_vfs::SyncFsOutcome::Unsupported);
            }
            self.note("sync_fs", p);
            Ok(duet_vfs::SyncFsOutcome::Synced { device: None })
        }
        async fn exchange_replace_supported(&self, _: &VPath) -> bool {
            self.replaced.is_some()
        }
        async fn sync_published(&self, p: &VPath) -> Result<()> {
            if !self.entry_is_only_a_name && !self.stat(p, false).await?.kind.is_symlink() {
                self.sync(p).await?;
            }
            self.sync(&p.parent().unwrap()).await?;
            if self.replaced == Some("while it is flushed") {
                replace(p);
            }
            self.confirm_flushed(p).await
        }
        async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
            self.note("confirm", p);
            if self.is_gone(p) {
                return Err(Box::new(
                    VfsError::new(ErrorKind::Fatal, "Read-only file system").with_path(p.clone()),
                ));
            }
            self.inner.confirm_flushed(p).await
        }
        async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
            self.inner.set_meta(p, m).await
        }
        fn watch(&self, p: &VPath) -> Result<futures_util::stream::BoxStream<'_, ChangeEvent>> {
            self.inner.watch(p)
        }
        async fn server_side_copy(
            &self,
            _from: &VPath,
            _to: &VPath,
            _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<CopyOutcome> {
            // Force the naive fallback loop for every file in these tests
            // -- keeps behaviour deterministic regardless of whether the
            // real backend happens to support FICLONE/copy_file_range on
            // this machine, and is what makes `fail_read_containing`
            // actually reachable (server_side_copy never calls open_read).
            Ok(CopyOutcome::Unsupported)
        }
        async fn journal_is_certain(&self, p: &VPath) -> bool {
            LocalFs.journal_is_certain(p).await
        }
    }

    #[tokio::test]
    async fn same_device_directory_move_produces_a_single_rename_step_and_moves_everything() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(
            plan.steps.len(),
            1,
            "a same-device move must be exactly one step"
        );
        assert_eq!(plan.steps[0].kind(), StepKind::Rename);
        assert_eq!(
            plan.totals.bytes, 0,
            "Rename is documented as contributing 0 to totals"
        );

        let report = run(fs, 1, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!src.path().exists());
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("sub/b.txt")).unwrap(),
            "world"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_copies_then_removes_the_entire_source_tree() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        // 1 CreateDir (src itself) + 1 CreateDir (sub) + 2 CopyFile + 2
        // Remove(File) + 2 Remove(EmptyDir).
        let kinds: Vec<StepKind> = plan.steps.iter().map(|s| s.kind()).collect();
        assert_eq!(
            kinds.iter().filter(|k| **k == StepKind::CopyFile).count(),
            2
        );
        assert_eq!(
            kinds.iter().filter(|k| **k == StepKind::Remove).count(),
            4,
            "2 file removes + 2 directory removes"
        );
        assert!(
            !kinds.contains(&StepKind::Verify),
            "PlanOptions::default().verify is false -- no Verify steps expected"
        );

        let report = run(fs, 2, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            !src.path().exists(),
            "the whole source tree must be gone after a fully-successful cross-device move"
        );
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join(src_name).join("sub/b.txt")).unwrap(),
            "world"
        );
    }

    /// T-5.1.7's own hardlink-graph preservation, exercised through a
    /// cross-device *move* specifically -- the harder case, since a
    /// deduped entry's own source still has to be removed (it's a move,
    /// not a copy), and only once its own `Step::Link` (not the first
    /// occurrence's `CopyFile`) has actually succeeded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_preserves_a_hardlinked_pair_and_removes_both_sources() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"shared").unwrap();
        std::fs::hard_link(
            src.path().join("a.txt"),
            src.path().join("hardlink_to_a.txt"),
        )
        .unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let kinds: Vec<StepKind> = plan.steps.iter().map(|s| s.kind()).collect();
        assert_eq!(
            kinds.iter().filter(|k| **k == StepKind::CopyFile).count(),
            1
        );
        assert_eq!(kinds.iter().filter(|k| **k == StepKind::Link).count(), 1);
        assert_eq!(
            kinds.iter().filter(|k| **k == StepKind::Remove).count(),
            3,
            "2 file removes (one per source name) + 1 directory remove"
        );

        let report = run(fs, 3, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            !src.path().exists(),
            "both source names (and the now-empty source directory) must be gone"
        );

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
        assert_eq!(a_meta.nlink(), 2);
        assert_eq!(std::fs::read_to_string(&dst_link).unwrap(), "shared");
    }

    /// The device goes away while a move runs, and the kernel says so only
    /// once: the flush of one worker fails, and the other's, answered from
    /// the transaction that was just given up, succeeds (`ext4`; the file
    /// lost in CI on 2026-12-24). Only what was flushed *before* the device
    /// went may lose its source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_that_succeeds_after_the_device_is_gone_removes_no_source() {
        const FILES: usize = 16;
        const BEFORE: usize = 5;
        let src = TempDir::new().unwrap();
        for i in 0..FILES {
            std::fs::write(src.path().join(format!("f{i:02}")), format!("{i}")).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut fake = FakeDeviceFs::new(dst.path());
        fake.dies_after_renames = Some(BEFORE);
        let fake = Arc::new(fake);
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
        let report = run(fs, 31, plan, state.path()).await;
        assert!(!report.errors.is_empty(), "the lost device is reported");

        let calls = fake.calls.lock().unwrap().clone();
        let died = calls.iter().position(|c| c == "died ").expect("it died");
        let folder = dst.path().join(src.path().file_name().unwrap());
        let flushed = format!("sync {}", folder.display());
        let mut kept = 0;
        for i in 0..FILES {
            let name = format!("f{i:02}");
            if src.path().join(&name).exists() {
                kept += 1;
                continue;
            }
            let renamed = format!("rename {}/{name}", folder.display());
            let renamed = calls.iter().position(|c| *c == renamed).unwrap();
            assert!(
                calls[renamed..died.max(renamed)].contains(&flushed),
                "the source of {name} was removed, but its new name was never flushed to a \
                 device that was there: {calls:#?}"
            );
        }
        assert!(kept >= FILES - BEFORE, "{calls:#?}");
    }

    /// What is known to be on the destination's device before a source is
    /// removed: the file under its *new* name (FAT keeps its size there),
    /// the folder it is in, that folder's own entry in the one above --
    /// and, last, that the filesystem still commits anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_flushes_the_whole_way_down_before_removing_a_source() {
        let src = TempDir::new().unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/a"), b"shared").unwrap();
        std::fs::hard_link(src.path().join("sub/a"), src.path().join("sub/b")).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fake = Arc::new(FakeDeviceFs::new(dst.path()));
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
        let report = run(fs, 32, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let calls = fake.calls.lock().unwrap().clone();
        let top = dst.path().join(src.path().file_name().unwrap());
        let (top, src, dst) = (top.display(), src.path().display(), dst.path().display());
        let removed = |name: &str| {
            let call = format!("remove {src}/sub/{name}");
            calls.iter().position(|c| *c == call).unwrap()
        };
        // Each source, and in what order its evidence has to come.
        // Which of the two names the walk met first is copied.
        let copied = if calls.contains(&format!("rename {top}/sub/a")) {
            ("a", "b")
        } else {
            ("b", "a")
        };
        for (made, name) in [("rename", copied.0), ("link", copied.1)] {
            let mut at = 0;
            for call in [
                format!("{made} {top}/sub/{name}"),
                format!("sync {top}/sub/{name}"),
                format!("sync {top}/sub"),
                format!("confirm {top}/sub/{name}"),
            ] {
                at += calls[at..removed(name)]
                    .iter()
                    .position(|c| *c == call)
                    .unwrap_or_else(|| panic!("no `{call}` in its place among {calls:#?}"));
            }
        }
        for folder in [format!("sync {top}"), format!("sync {dst}")] {
            assert!(
                calls[..removed("a").min(removed("b"))].contains(&folder),
                "no `{folder}` before the first removal: {calls:#?}"
            );
        }
    }

    /// A new folder whose own entry cannot be made durable loses everything
    /// in it with the device: no source under it is removed, including
    /// those whose own flushes succeed after the folder's failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_keeps_every_source_under_a_folder_that_is_not_durable() {
        let src = TempDir::new().unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(src.path().join("sub").join(name), name).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut fake = FakeDeviceFs::new(dst.path());
        // The first flush is the outermost folder's; it alone fails.
        fake.dies_after_renames = Some(1);
        let fake = Arc::new(fake);
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
        run(fs, 33, plan, state.path()).await;
        for name in ["a", "b", "c"] {
            assert!(src.path().join("sub").join(name).exists(), "{name}");
        }
    }

    /// The kernel reports a folder's failed flush once. The flushes after
    /// it succeed, and so does every other question: only remembering the
    /// failure keeps the sources of the files that come later. A folder
    /// that merely may not be read (it was there before the job) stops
    /// nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_that_failed_once_stays_failed_and_an_unreadable_one_does_not_count() {
        for (kind, kept) in [(ErrorKind::Fatal, true), (ErrorKind::Permission, false)] {
            let src = TempDir::new().unwrap();
            std::fs::create_dir(src.path().join("sub")).unwrap();
            for name in ["a", "b", "c"] {
                std::fs::write(src.path().join("sub").join(name), name).unwrap();
            }
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let top = dst.path().join(src.path().file_name().unwrap());
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.fail_first_sync_of = Some((top.to_str().unwrap().to_string(), kind));
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
            let report = run(fs, 35, plan, state.path()).await;
            assert_eq!(!report.errors.is_empty(), kept, "{:?}", report.errors);
            for name in ["a", "b", "c"] {
                let source = src.path().join("sub").join(name);
                assert_eq!(source.exists(), kept, "{kind:?}: {name}");
            }
        }
    }

    /// Flushing somebody else's file says nothing about the copy it took
    /// the place of.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_replaced_before_it_was_flushed_does_not_cost_its_source() {
        for when in ["after its rename", "while it is flushed"] {
            let src = TempDir::new().unwrap();
            std::fs::write(src.path().join("f"), b"content").unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.replaced = Some(when);
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let plan = plan(&fs, &[vpath_for(&src.path().join("f"))], dst.path()).await;
            let report = run(fs, 38, plan, state.path()).await;
            assert_eq!(report.errors.len(), 1, "{when}: {:?}", report.errors);
            assert!(report.errors[0].message.contains("another entry is there"));
            assert!(!report.errors[0].message.contains("damaged"));
            assert_eq!(std::fs::read(src.path().join("f")).unwrap(), b"content");
        }
    }

    /// One copy taken away the moment it has its name costs that file, and
    /// not the ten others: nothing is wrong with the drive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_taken_away_does_not_cost_the_others() {
        use crate::plan::Durability;
        for (durability, only_a_name) in [
            (Durability::Batched, true),
            (Durability::Batched, false),
            (Durability::PerFile, true),
            (Durability::PerFile, false),
        ] {
            let src = TempDir::new().unwrap();
            std::fs::write(src.path().join("first"), b"content").unwrap();
            for i in 0..10 {
                let dir = src.path().join(format!("d{}/e{i}", i % 3));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("f"), b"content").unwrap();
            }
            let (dst, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.takes_first = true;
            fake.entry_is_only_a_name = only_a_name;
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let mut plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
            plan.options.durability = durability;
            let report = run(fs, 41, plan, state.path()).await;
            let case = format!("{durability:?}, only a name: {only_a_name}");
            // The file, and the folders that could not go for want of it.
            let files = report
                .errors
                .iter()
                .filter(|e| e.message.contains("removed or renamed"))
                .count();
            assert_eq!(files, 1, "{case}: {:?}", report.errors);
            let left = |dir: &Path| {
                let mut files = 0;
                let mut open = vec![dir.to_path_buf()];
                while let Some(dir) = open.pop() {
                    for entry in std::fs::read_dir(dir).unwrap() {
                        let entry = entry.unwrap().path();
                        if entry.is_dir() {
                            open.push(entry);
                        } else {
                            files += 1;
                        }
                    }
                }
                files
            };
            assert_eq!(left(src.path()), 1, "{case}: {:?}", report.errors);
            assert_eq!(left(dst.path()), 10, "{case}: {:?}", report.errors);
        }
    }

    /// Nor does somebody else's file cost the link whose place it took.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_replaced_while_it_is_flushed_does_not_cost_its_source() {
        let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let state = TempDir::new().unwrap();
        std::os::unix::fs::symlink("x", src.path().join("link")).unwrap();
        let mut fake = FakeDeviceFs::new(dst.path());
        fake.replaced = Some("while it is flushed");
        let fs: Arc<dyn FileSystem> = Arc::new(fake);
        let plan = plan(&fs, &[vpath_for(&src.path().join("link"))], dst.path()).await;
        let report = run(fs, 44, plan, state.path()).await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.errors[0].message.contains("another entry is there"));
        assert!(src.path().join("link").is_symlink());
    }

    /// The links and empty folders of a move are flushed once for all of
    /// them, before the first of their sources goes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn links_and_empty_folders_are_flushed_together_before_any_goes() {
        let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let state = TempDir::new().unwrap();
        for i in 0..20 {
            std::fs::create_dir(src.path().join(format!("empty{i}"))).unwrap();
            std::os::unix::fs::symlink("x", src.path().join(format!("link{i}"))).unwrap();
        }
        let mut fake = FakeDeviceFs::new(dst.path());
        fake.whole = true;
        let fake = Arc::new(fake);
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
        let report = run(fs, 43, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(!src.path().exists());
        let mut calls = fake.calls.lock().unwrap().clone();
        // Nothing of the user's (`executor::one_folder`).
        calls.retain(|call| !call.contains("-duet-one-folder"));
        let flushes: Vec<usize> = (0..calls.len())
            .filter(|&i| calls[i].starts_with("sync"))
            .collect();
        assert_eq!(flushes.len(), 1, "{calls:#?}");
        let first = calls.iter().position(|c| c.starts_with("remove")).unwrap();
        assert!(flushes[0] < first, "{calls:#?}");
    }

    /// An empty folder merged into one that is there and may not be read:
    /// nothing is wrong with that one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_folder_merges_into_one_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        for count in [1, 10] {
            let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let state = TempDir::new().unwrap();
            let names: Vec<String> = (0..count).map(|i| format!("empty{i}")).collect();
            for name in &names {
                std::fs::create_dir(src.path().join(name)).unwrap();
                std::fs::create_dir(dst.path().join(name)).unwrap();
                let mode = std::fs::Permissions::from_mode(0o300);
                std::fs::set_permissions(dst.path().join(name), mode).unwrap();
            }
            let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
            let sources: Vec<VPath> = names
                .iter()
                .map(|n| vpath_for(&src.path().join(n)))
                .collect();
            let plan = plan(&fs, &sources, dst.path()).await;
            let report = run(fs, 42, plan, state.path()).await;
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(std::fs::read_dir(src.path()).unwrap().count(), 0);
        }
    }

    /// An empty source folder goes once its counterpart is on disk, and
    /// stays when the device went away before that, like a file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_source_folder_goes_only_once_its_counterpart_is_on_disk() {
        for gone in [false, true] {
            let src = TempDir::new().unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let top = src.path().join("top");
            std::fs::create_dir_all(top.join("empty")).unwrap();
            std::fs::write(top.join("f"), b"content").unwrap();
            let fake = Arc::new(FakeDeviceFs::new(dst.path()));
            let fs: Arc<dyn FileSystem> = fake.clone();
            let plan = plan(&fs, &[vpath_for(&top)], dst.path()).await;
            if gone {
                fake.calls.lock().unwrap().push("died ".to_string());
            }
            let report = run(fs, 40, plan, state.path()).await;
            assert_eq!(report.errors.is_empty(), !gone, "{report:?}");
            assert_eq!(top.join("empty").is_dir(), gone, "{report:?}");
            assert_eq!(top.join("f").is_file(), gone, "{report:?}");
            if !gone {
                let calls = fake.calls.lock().unwrap().clone();
                let at = |call: String| calls.iter().position(|c| *c == call).unwrap();
                assert!(
                    at(format!("sync {}", dst.path().join("top").display()))
                        < at(format!("remove {}", top.join("empty").display())),
                    "{calls:#?}"
                );
            }
        }
    }

    /// A copy, a hard link and a symlink that a conflict answer put under
    /// another name are flushed under *that* name before their sources go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn alternate_names_are_what_is_flushed_before_a_source_is_removed() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        std::fs::write(src.path().join("a"), b"shared").unwrap();
        std::fs::hard_link(src.path().join("a"), src.path().join("b")).unwrap();
        std::os::unix::fs::symlink("nowhere", src.path().join("c")).unwrap();
        let names = ["a", "b", "c"];
        for name in names {
            std::fs::write(dst.path().join(name), b"theirs").unwrap();
        }
        let fake = Arc::new(FakeDeviceFs::new(dst.path()));
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan_move(
            &*fs,
            &names.map(|name| vpath_for(&src.path().join(name))),
            &vpath_for(dst.path()),
            PlanOptions {
                default_conflict: crate::ConflictPolicy::AutoRename,
                ..PlanOptions::default()
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
        let report = run(fs, 36, plan.clone(), state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.landed.len(), 3, "{report:?}");
        let calls = fake.calls.lock().unwrap().clone();
        for name in names {
            assert_eq!(std::fs::read(dst.path().join(name)).unwrap(), b"theirs");
            let planned = vpath_for(&dst.path().join(name));
            let landing = report
                .landed
                .iter()
                .find(|l| plan.steps[l.step_index as usize].written_path() == Some(&planned))
                .unwrap();
            let confirmed = format!("confirm {}", landing.dest.inner().as_str());
            let removed = format!("remove {}", src.path().join(name).display());
            let at = |call: &str| calls.iter().position(|c| c == call);
            assert!(
                at(&confirmed).is_some_and(|at_confirmed| Some(at_confirmed) < at(&removed)),
                "{confirmed} before {removed}: {calls:#?}"
            );
        }
    }

    /// The journal says a copy was made and it is not there, or not whole
    /// (a version that journaled success for a rename the device then
    /// lost): a resume copies it again and keeps the gate on the removal,
    /// through a `Verify` too. One that is there is flushed, content and
    /// name, and not copied again -- found under its alternate name as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_does_not_take_a_journaled_copy_at_its_word() {
        for verify in [false, true] {
            for found in [None, Some("cont"), Some("content"), Some("alternate")] {
                let src = TempDir::new().unwrap();
                std::fs::write(src.path().join("f"), b"content").unwrap();
                let dst = TempDir::new().unwrap();
                let mut fake = FakeDeviceFs::new(dst.path());
                fake.entry_is_only_a_name = true;
                let fake = Arc::new(fake);
                let fs: Arc<dyn FileSystem> = fake.clone();
                let mut plan = plan_move(
                    &*fs,
                    &[vpath_for(&src.path().join("f"))],
                    &vpath_for(dst.path()),
                    PlanOptions {
                        verify,
                        ..PlanOptions::default()
                    },
                    &CancelToken::new(),
                )
                .await
                .unwrap();
                let mut there = dst.path().join("f");
                match found {
                    Some("alternate") => {
                        std::fs::write(&there, b"theirs!").unwrap();
                        there = dst.path().join("f (2)");
                        std::fs::write(&there, b"content").unwrap();
                        plan.landed.push(crate::plan::Landing {
                            step_index: 0,
                            dest: vpath_for(&there),
                        });
                    }
                    Some(content) => std::fs::write(&there, content).unwrap(),
                    None => {}
                }
                let done = 1 + u32::from(verify);
                let report = crate::journal::RecoveryReport {
                    job_id: JobId(37),
                    kind: JobKind::Move,
                    not_started_steps: (done..plan.steps.len() as u32).collect(),
                    plan,
                    incomplete_steps: Vec::new(),
                    orphaned_partials: Vec::new(),
                    withdrawn: Vec::new(),
                    unsuccessful_steps: Vec::new(),
                    last_outcome: None,
                };
                let resume =
                    crate::recovery::prepare_resume(&*fs, &report, "/no journals".as_ref())
                        .await
                        .unwrap();
                let whole = matches!(found, Some("content" | "alternate"));
                let context = format!("verify {verify}, found {found:?}: {:?}", resume.plan.steps);
                assert_eq!(resume.redo.contains(&0), !whole, "{context}");
                let gated = resume
                    .plan
                    .steps
                    .iter()
                    .filter(|step| step.kind() == StepKind::Remove)
                    .all(|step| {
                        let gate = step.depends_on().expect("no removal without a gate");
                        let gate = crate::recovery::producer_of(&resume.plan, gate);
                        resume.plan.steps[gate as usize].kind() != StepKind::Verify
                    });
                // By the copy made again, or by a comparison with the one found.
                assert_eq!(gated, !whole, "{context}");
                if whole {
                    let content = format!("sync {}", there.display());
                    assert!(fake.calls.lock().unwrap().contains(&content), "{context}");
                }
            }
        }
    }

    /// What a resume under "overwrite" makes of a move whose steps are in
    /// the states `report` gives them; returns the job's report.
    async fn resume_overwriting(
        fs: Arc<dyn FileSystem>,
        plan: Plan,
        state: &Path,
        fill: impl FnOnce(&mut crate::journal::RecoveryReport),
    ) -> crate::job::JobReport {
        let mut report = crate::journal::RecoveryReport {
            job_id: JobId(38),
            kind: JobKind::Move,
            plan,
            incomplete_steps: Vec::new(),
            orphaned_partials: Vec::new(),
            withdrawn: Vec::new(),
            unsuccessful_steps: Vec::new(),
            not_started_steps: Vec::new(),
            last_outcome: None,
        };
        fill(&mut report);
        let resume = crate::recovery::prepare_resume(&*fs, &report, state)
            .await
            .unwrap();
        run(fs, 39, resume.plan, state).await
    }

    fn overwriting(verify: bool) -> PlanOptions {
        PlanOptions {
            verify,
            default_conflict: crate::conflict::ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        }
    }

    /// A copy was edited, or damaged, after the crash: whatever the journal
    /// says of the step that made it, and although the job overwrites, the
    /// resume leaves it and its source alone and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_never_overwrites_a_copy_changed_since() {
        for verify in [false, true] {
            for journaled in ["done", "in flight", "failed"] {
                for found in [&b"edited by hand"[..], b""] {
                    let src = TempDir::new().unwrap();
                    let dst = TempDir::new().unwrap();
                    let state = TempDir::new().unwrap();
                    let (from, to) = (src.path().join("f"), dst.path().join("f"));
                    std::fs::write(&from, b"content").unwrap();
                    let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
                    let plan = plan_move(
                        &*fs,
                        &[vpath_for(&from)],
                        &vpath_for(dst.path()),
                        overwriting(verify),
                        &CancelToken::new(),
                    )
                    .await
                    .unwrap();
                    std::fs::write(&to, found).unwrap();
                    let report = resume_overwriting(fs, plan, state.path(), |report| {
                        report.not_started_steps = (1..report.plan.steps.len() as u32).collect();
                        match journaled {
                            "in flight" => report.incomplete_steps = vec![0],
                            "failed" => report.unsuccessful_steps = vec![0],
                            _ => {}
                        }
                    })
                    .await;
                    let context = format!("{journaled}, verify {verify}: {report:?}");
                    assert_eq!(std::fs::read(&to).unwrap(), found, "{context}");
                    assert_eq!(std::fs::read(&from).unwrap(), b"content", "{context}");
                    assert_eq!(report.skipped.len(), 1, "{context}");
                    assert_eq!(report.skipped[0].path, vpath_for(&to), "{context}");
                }
            }
        }
    }

    /// Two hard links to one file, `f` and `g`: `f` was copied, `g` linked
    /// to the copy, `f` removed -- and then the crash. `g` goes only if it
    /// is what is at the destination.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_compares_a_hard_linked_file_before_it_removes_it() {
        for verify in [false, true] {
            for link in ["done", "done and gone", "in flight", "failed and gone"] {
                for changed in [None, Some("copy"), Some("source")] {
                    let src = TempDir::new().unwrap();
                    let dst = TempDir::new().unwrap();
                    let state = TempDir::new().unwrap();
                    let from = |name: &str| src.path().join(name);
                    let to = |name: &str| dst.path().join(name);
                    std::fs::write(from("f"), b"content").unwrap();
                    std::fs::hard_link(from("f"), from("g")).unwrap();
                    let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
                    let plan = plan_move(
                        &*fs,
                        &[vpath_for(&from("f")), vpath_for(&from("g"))],
                        &vpath_for(dst.path()),
                        overwriting(verify),
                        &CancelToken::new(),
                    )
                    .await
                    .unwrap();
                    let first_removal = plan
                        .steps
                        .iter()
                        .position(|step| step.kind() == StepKind::Remove)
                        .unwrap() as u32;
                    std::fs::write(to("f"), b"content").unwrap();
                    if !link.ends_with("gone") {
                        std::fs::hard_link(to("f"), to("g")).unwrap();
                    }
                    std::fs::remove_file(from("f")).unwrap();
                    match changed {
                        Some("copy") => std::fs::write(to("f"), b"damaged").unwrap(),
                        Some(_) => std::fs::write(from("g"), b"changed").unwrap(),
                        None => {}
                    }
                    let report = resume_overwriting(fs, plan, state.path(), |report| {
                        assert_eq!(report.plan.steps[1].kind(), StepKind::Link);
                        report.not_started_steps =
                            (first_removal + 1..report.plan.steps.len() as u32).collect();
                        match link {
                            "done" | "done and gone" => {}
                            "in flight" => report.incomplete_steps = vec![1],
                            _ => report.unsuccessful_steps = vec![1],
                        }
                    })
                    .await;
                    let context = format!("{changed:?}, link {link}, verify {verify}: {report:?}");
                    assert!(report.errors.is_empty(), "{context}");
                    let left = std::fs::read(from("g")).ok();
                    match changed {
                        None => {
                            assert_eq!(left, None, "{context}");
                            assert_eq!(std::fs::read(to("g")).unwrap(), b"content", "{context}");
                        }
                        Some("copy") => assert_eq!(left.unwrap(), b"content", "{context}"),
                        Some(_) => assert_eq!(left.unwrap(), b"changed", "{context}"),
                    }
                    assert_eq!(report.skipped.len(), changed.iter().count(), "{context}");
                }
            }
        }
    }

    /// A removal that waits for a comparison with what an earlier job made
    /// waits for that to be on disk, too: first the flush, then the look at
    /// the source, then the removal. If it cannot be flushed the source stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_source_is_compared_with_is_on_disk_before_it_goes() {
        for fails in [false, true] {
            let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let state = TempDir::new().unwrap();
            let mut steps = Vec::new();
            for name in ["file", "link"] {
                let (from, to) = (src.path().join(name), dst.path().join(name));
                for at in [&from, &to] {
                    if name == "link" {
                        std::os::unix::fs::symlink("nowhere", at).unwrap();
                    } else {
                        std::fs::write(at, b"content").unwrap();
                    }
                }
                steps.push(Step::Verify {
                    source: vpath_for(&from),
                    dest: vpath_for(&to),
                    algorithm: crate::VerifyAlgorithm::Blake3,
                    depends_on: None,
                });
                steps.push(Step::Remove {
                    target: vpath_for(&from),
                    mode: RemoveMode::File,
                    depends_on: Some(steps.len() as u32 - 1),
                });
            }
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.fail_sync_containing = fails.then(|| dst.path().to_str().unwrap().into());
            let fake = Arc::new(fake);
            let plan = Plan::new(steps, PlanOptions::default());
            let report = run(fake.clone(), 46, plan, state.path()).await;
            let calls = fake.calls.lock().unwrap().clone();
            let at = |call: String| calls.iter().position(|c| *c == call);
            let flushed = at(format!("sync {}", dst.path().display())).unwrap();
            for name in ["file", "link"] {
                let from = src.path().join(name);
                assert_eq!(from.symlink_metadata().is_ok(), fails, "{report:?}");
                if !fails {
                    assert!(flushed < at(format!("remove {}", from.display())).unwrap());
                }
            }
            assert_eq!(report.errors.len(), if fails { 2 } else { 0 }, "{report:?}");
        }
    }

    /// A job that was cancelled left a copy and a link in flight and never
    /// reached their removals: resumed, it is a move all the same. A link is
    /// still compared with what it is made to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_move_that_is_resumed_removes_its_sources() {
        for edited in [false, true] {
            let src = TempDir::new().unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let from = |name: &str| src.path().join(name);
            let to = |name: &str| dst.path().join(name);
            std::fs::write(from("f"), b"content").unwrap();
            std::fs::hard_link(from("f"), from("g")).unwrap();
            std::fs::write(from("h"), b"another").unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
            let plan = plan(
                &fs,
                &["f", "g", "h"].map(|name| vpath_for(&from(name))),
                dst.path(),
            )
            .await;
            let step_for = |kind: StepKind, name: &str| {
                let found = plan.steps.iter().position(|step| {
                    let path = match step {
                        Step::Remove { target, .. } => Some(target),
                        _ => step.written_path(),
                    };
                    step.kind() == kind && path.is_some_and(|p| p.inner().file_name() == Some(name))
                });
                found.unwrap() as u32
            };
            // `f` was moved; the link `g` and the copy `h` were in flight.
            let content: &[u8] = if edited { b"edited since" } else { b"content" };
            std::fs::write(to("f"), content).unwrap();
            std::fs::remove_file(from("f")).unwrap();
            let in_flight = vec![
                step_for(StepKind::Link, "g"),
                step_for(StepKind::CopyFile, "h"),
            ];
            let never_reached = vec![
                step_for(StepKind::Remove, "g"),
                step_for(StepKind::Remove, "h"),
            ];
            let report = resume_overwriting(fs, plan.clone(), state.path(), |report| {
                report.incomplete_steps = in_flight;
                report.not_started_steps = never_reached;
                report.last_outcome = Some(crate::JobOutcome::Cancelled);
            })
            .await;
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(std::fs::read(to("h")).unwrap(), b"another");
            assert!(!from("h").exists(), "{report:?}");
            assert_eq!(std::fs::read(to("f")).unwrap(), content);
            assert_eq!(from("g").exists(), edited, "{report:?}");
            assert_eq!(report.skipped.len(), usize::from(edited), "{report:?}");
        }
    }

    /// Cancelled while the new folder is flushed for the removal of the old
    /// one: the job ended with that removal begun, and nobody has vouched
    /// for the folder. The resume does, or makes it again, before it removes
    /// anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_move_cancelled_while_it_flushes_a_folder_flushes_it_when_resumed() {
        for case in ["there", "lost", "not flushed"] {
            let (src, dst) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let (state, again) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let (old, new) = (src.path().join("empty"), dst.path().join("empty"));
            std::fs::create_dir(&old).unwrap();
            let control = ExecutionControl::new();
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.cancel_at_sync_of = Some((new.to_str().unwrap().into(), control.clone()));
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let plan = plan(&fs, &[vpath_for(&old)], dst.path()).await;
            let journal = Journal::open(JobId(44), state.path()).unwrap();
            let (tx, _rx) = mpsc::unbounded_channel();
            let (id, kind) = (JobId(44), JobKind::Move);
            execute(fs, id, kind, plan, journal, 2, tx, control, None).await;
            let report = crate::JournalReader::scan(state.path()).unwrap().remove(0);
            assert_eq!(report.last_outcome, Some(crate::JobOutcome::Cancelled));
            assert_eq!(report.incomplete_steps.len(), 1, "{report:?}");
            assert!(old.is_dir() && new.is_dir());

            if case == "lost" {
                std::fs::remove_dir(&new).unwrap();
            }
            let mut fake = FakeDeviceFs::new(dst.path());
            if case == "not flushed" {
                fake.fail_sync_containing = Some(new.to_str().unwrap().into());
            }
            let fake = Arc::new(fake);
            let fs: Arc<dyn FileSystem> = fake.clone();
            let resume = crate::prepare_resume(&*fs, &report, state.path())
                .await
                .unwrap();
            let made_again = resume
                .plan
                .steps
                .iter()
                .any(|s| s.kind() == StepKind::CreateDir);
            assert_eq!(made_again, case != "there", "{case}: {resume:?}");
            let report = run(fs, 45, resume.plan, again.path()).await;
            assert_eq!(
                report.errors.is_empty(),
                case != "not flushed",
                "{report:?}"
            );
            assert_eq!(old.exists(), case == "not flushed", "{case}: {report:?}");
            assert!(new.is_dir());
            let calls = fake.calls.lock().unwrap().clone();
            let at = |call: String| calls.iter().position(|c| *c == call);
            let flushed = at(format!("sync {}", new.display()));
            assert!(flushed.is_some(), "{case}: {calls:#?}");
            if let Some(removed) = at(format!("remove {}", old.display())) {
                assert!(flushed.unwrap() < removed, "{case}: {calls:#?}");
            }
        }
    }

    /// A copy that went under another name and was edited is reported by
    /// that name, not as the file whose name was taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_names_an_edited_copy_where_it_landed() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let from = src.path().join("f");
        let landed = dst.path().join("f (2)");
        std::fs::write(&from, b"content").unwrap();
        std::fs::write(dst.path().join("f"), b"theirs").unwrap();
        std::fs::write(&landed, b"edited since").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let mut plan = plan(&fs, &[vpath_for(&from)], dst.path()).await;
        plan.landed.push(crate::Landing {
            step_index: 0,
            dest: vpath_for(&landed),
        });
        let report = resume_overwriting(fs, plan, state.path(), |report| {
            report.not_started_steps = (1..report.plan.steps.len() as u32).collect();
        })
        .await;
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].path, vpath_for(&landed));
        assert_eq!(
            report.skipped[0].reason,
            "changed since it was moved; the source was kept"
        );
        assert_eq!(std::fs::read(&from).unwrap(), b"content");
        assert_eq!(std::fs::read(&landed).unwrap(), b"edited since");
    }

    /// A finished copy that cannot be read is not called changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_says_when_it_could_not_compare() {
        for journaled in ["done", "in flight"] {
            let src = TempDir::new().unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();
            let (from, to) = (src.path().join("f"), dst.path().join("f"));
            std::fs::write(&from, b"content").unwrap();
            let mut fake = FakeDeviceFs::new(dst.path());
            fake.fail_read_containing =
                Some((to.to_str().unwrap().to_string(), ErrorKind::Permission));
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let plan = plan(&fs, &[vpath_for(&from)], dst.path()).await;
            std::fs::write(&to, b"content").unwrap();
            let report = resume_overwriting(fs, plan, state.path(), |report| {
                report.not_started_steps = (1..report.plan.steps.len() as u32).collect();
                if journaled == "in flight" {
                    report.incomplete_steps = vec![0];
                }
            })
            .await;
            assert_eq!(report.skipped.len(), 1, "{report:?}");
            let reason = &report.skipped[0].reason;
            assert!(
                reason.starts_with("could not be compared with the original (")
                    && reason.ends_with("nothing was changed and the source was kept"),
                "{reason}"
            );
            assert_eq!(std::fs::read(&from).unwrap(), b"content");
            assert_eq!(std::fs::read(&to).unwrap(), b"content");
        }
    }

    /// A symlink pointed elsewhere since it was recreated stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_keeps_a_symlink_pointed_elsewhere_since() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let (from, to) = (src.path().join("l"), dst.path().join("l"));
        std::os::unix::fs::symlink("old", &from).unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let plan = plan(&fs, &[vpath_for(&from)], dst.path()).await;
        std::os::unix::fs::symlink("old", &to).unwrap();
        std::fs::remove_file(&from).unwrap();
        std::os::unix::fs::symlink("new", &from).unwrap();
        let report = resume_overwriting(fs, plan, state.path(), |report| {
            report.not_started_steps = vec![1];
        })
        .await;
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(std::fs::read_link(&from).unwrap(), Path::new("new"));
        assert_eq!(std::fs::read_link(&to).unwrap(), Path::new("old"));
    }

    /// The process died between a copy's rename and the flush of its
    /// entry. The resume finds the copy complete, which takes the gate off
    /// the removal of its source -- so it must be flushed first, and one
    /// that cannot be is copied again, behind its gate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_move_flushes_a_copy_it_finds_done_before_ungating_the_removal() {
        for durable in [true, false] {
            let src = TempDir::new().unwrap();
            std::fs::write(src.path().join("f"), b"content").unwrap();
            let dst = TempDir::new().unwrap();
            let mut fake = FakeDeviceFs::new(dst.path());
            if !durable {
                fake.fail_sync_containing = Some(dst.path().to_str().unwrap().to_string());
            }
            let fake = Arc::new(fake);
            let fs: Arc<dyn FileSystem> = fake.clone();
            let plan = plan(&fs, &[vpath_for(&src.path().join("f"))], dst.path()).await;
            assert_eq!(plan.steps[0].kind(), StepKind::CopyFile);
            // Published, and nothing journaled but the intent.
            std::fs::copy(src.path().join("f"), dst.path().join("f")).unwrap();
            let report = crate::journal::RecoveryReport {
                job_id: JobId(34),
                kind: JobKind::Move,
                not_started_steps: (1..plan.steps.len() as u32).collect(),
                plan,
                incomplete_steps: vec![0],
                orphaned_partials: Vec::new(),
                withdrawn: Vec::new(),
                unsuccessful_steps: Vec::new(),
                last_outcome: None,
            };
            let resume = crate::recovery::prepare_resume(&*fs, &report, "/no journals".as_ref())
                .await
                .unwrap();
            let synced = format!("sync {}", dst.path().display());
            let gates: Vec<Option<u32>> = resume
                .plan
                .steps
                .iter()
                .filter(|step| step.kind() == StepKind::Remove)
                .map(Step::depends_on)
                .collect();
            if durable {
                assert!(fake.calls.lock().unwrap().contains(&synced));
                assert_eq!(resume.already_applied, vec![0]);
                assert_eq!(gates, vec![Some(0)]);
                assert_eq!(resume.plan.steps[0].kind(), StepKind::Verify);
            } else {
                assert!(resume.already_applied.is_empty());
                assert_eq!(gates, vec![Some(0)], "the removal keeps its gate");
                assert_eq!(resume.plan.steps[0].kind(), StepKind::CopyFile);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_with_verify_uses_blake3_and_still_completes() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions {
                verify: true,
                ..PlanOptions::default()
            },
            &cancel,
        )
        .await
        .unwrap();

        let verify_steps: Vec<_> = plan
            .steps
            .iter()
            .filter(|s| s.kind() == StepKind::Verify)
            .collect();
        assert_eq!(verify_steps.len(), 1);
        assert!(matches!(
            verify_steps[0],
            Step::Verify {
                algorithm: VerifyAlgorithm::Blake3,
                ..
            }
        ));

        let report = run(fs, 3, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!src.path().join("a.txt").exists());
    }

    /// T-5.1.5's own AC, verbatim: "Cross-device move never unlinks before
    /// the destination is fsync'd; verified by injection test." Injects a
    /// real `CopyFile` failure (a read error on the source) and confirms
    /// the dependency-gated `Remove` never ran -- the source must survive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_never_removes_source_when_copy_fails() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let mut fake = FakeDeviceFs::new(dst.path());
        fake.fail_read_containing = Some(("a.txt".to_string(), ErrorKind::Permission));
        let fs: Arc<dyn FileSystem> = Arc::new(fake);
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let report = run(fs, 4, plan, state.path()).await;
        assert_eq!(
            report.errors.len(),
            1,
            "the injected read failure must surface"
        );
        assert_eq!(
            report.skipped.len(),
            3,
            "the dependency-gated file Remove, the dependency-gated file SetMeta \
             (T-5.1.6), AND the now-self-gated (still non-empty, ENOTEMPTY) parent \
             directory Remove must all be skipped"
        );
        assert!(
            src.path().join("a.txt").exists(),
            "the source must survive a failed copy -- never unlinked before the \
             destination is durable"
        );
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        assert!(!dst.path().join(src_name).join("a.txt").exists());
    }

    /// Runs only the plan's copy phase, then the *whole* plan again from
    /// the top. The second run's `CopyFile` collides with the first run's
    /// own output and is `Skipped` -- and a `Remove` gated on a skipped
    /// copy must not run (T-10.2.1): from inside `execute`, "something is
    /// already at the destination" is no evidence that it is this file,
    /// and it is exactly the situation of a user answering "skip" to a
    /// name conflict with an unrelated file. The source therefore stays.
    ///
    /// This is deliberately the opposite of what this test asserted before
    /// T-10.2.1 (gating on "not `Failed`" so that such a blind re-run would
    /// still delete the sources). A real resume no longer needs that: it
    /// goes through `recovery::prepare_resume`, which recognises a copy
    /// that is already in place *by content* and drops it from the plan,
    /// so the `Remove`'s gate is cleared on evidence -- covered end to end
    /// by `tests/data_safety`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rerunning_a_whole_move_plan_keeps_sources_whose_copy_was_only_skipped() {
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let cancel = CancelToken::new();
        let plan = plan_move(
            &*fs,
            &[vpath_for(src.path())],
            &vpath_for(dst.path()),
            PlanOptions::default(),
            &cancel,
        )
        .await
        .unwrap();

        let copy_phase_end = plan
            .steps
            .iter()
            .position(|s| matches!(s.kind(), StepKind::Remove | StepKind::Verify))
            .expect("this plan has at least one Remove step");

        // Run 1: only the copy phase -- simulates a crash/cancel right
        // after the copy durably succeeded but before any Remove ran.
        let copy_only_plan = Plan::new(plan.steps[..copy_phase_end].to_vec(), plan.options);
        let src_name = src.path().file_name().unwrap().to_str().unwrap();
        let first = run(Arc::clone(&fs), 5, copy_only_plan, state.path()).await;
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert!(
            src.path().join("a.txt").exists(),
            "sanity check: the source must still be present after only the copy phase ran"
        );
        assert!(dst.path().join(src_name).join("a.txt").exists());

        // Run 2: the full plan, re-attempting everything from scratch --
        // the CreateDir merges silently into the already-existing
        // directory (T-5.1.9's own fix: that's normal, not a conflict),
        // while the CopyFile step hits a real Conflict (already exists)
        // and is Skipped, not Succeeded.
        let second = run(Arc::clone(&fs), 6, plan, state.path()).await;
        assert!(second.errors.is_empty(), "{:?}", second.errors);
        assert!(
            second
                .skipped
                .iter()
                .any(|skip| skip.reason.contains("already exists")),
            "the re-attempted CopyFile must be reported as skipped (Conflict): {:?}",
            second.skipped
        );
        assert!(
            second
                .skipped
                .iter()
                .all(|skip| !skip.reason.starts_with("prerequisite")),
            "the steps gated on the skipped copy are not run, and are not reported as \
             skips of their own: {:?}",
            second.skipped
        );
        assert!(
            src.path().join("a.txt").exists(),
            "a Remove gated on a copy that was only skipped must not run"
        );
        assert_eq!(
            std::fs::read(dst.path().join(src_name).join("a.txt")).unwrap(),
            b"hello"
        );
    }
    fn is_symlink(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    }

    async fn plan(fs: &Arc<dyn FileSystem>, sources: &[VPath], dst: &Path) -> Plan {
        plan_move(
            &**fs,
            sources,
            &vpath_for(dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap()
    }

    /// The Gate G3 finding for a move across filesystems (FR-OPS-01): the
    /// links used to be left behind in a source directory that could then
    /// not be removed. Every link arrives as a link with the same text --
    /// relative, dangling, or naming a directory -- and the source is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_recreates_symlinks_and_removes_the_source_links() {
        let src = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("precious.txt"), b"precious").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world").unwrap();
        let links = [
            ("relative", "sub/b.txt".to_string()),
            ("sub/climbing", "../sub/b.txt".to_string()),
            ("dangling", "no/such/file".to_string()),
            ("to_dir", outside.path().to_str().unwrap().to_string()),
        ];
        for (name, target) in &links {
            std::os::unix::fs::symlink(target, src.path().join(name)).unwrap();
        }
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;

        // Every source link's removal is gated on the step that recreates
        // that very link.
        let mut gated_link_removals = 0;
        for step in &plan.steps {
            let Step::Remove {
                target,
                mode: RemoveMode::File,
                depends_on: Some(dependency),
            } = step
            else {
                continue;
            };
            if let Step::Symlink { link_path, .. } = &plan.steps[*dependency as usize] {
                assert_eq!(
                    target.inner().file_name(),
                    link_path.inner().file_name(),
                    "a link's removal must wait for its own recreation"
                );
                gated_link_removals += 1;
            }
        }
        assert_eq!(gated_link_removals, links.len());

        let report = run(fs, 20, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert!(
            !src.path().exists(),
            "nothing may be left behind in the source"
        );
        let moved = dst.path().join(src.path().file_name().unwrap());
        for (name, target) in &links {
            let link = moved.join(name);
            assert!(is_symlink(&link), "{name} must arrive as a link");
            assert_eq!(std::fs::read_link(&link).unwrap().to_str().unwrap(), target);
        }
        assert_eq!(std::fs::read(moved.join("sub/b.txt")).unwrap(), b"world");
        // What a link pointed at outside the tree was not moved, copied
        // or removed along with it.
        assert_eq!(
            std::fs::read(outside.path().join("precious.txt")).unwrap(),
            b"precious"
        );
    }

    /// F6 with the cursor on a link, to another filesystem and within one.
    /// Either way it is the link that moves, never what it points at.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlink_selected_on_its_own_is_moved_as_a_link() {
        for cross_device in [true, false] {
            let src = TempDir::new().unwrap();
            std::fs::write(src.path().join("real.txt"), b"content").unwrap();
            std::os::unix::fs::symlink("real.txt", src.path().join("link")).unwrap();
            std::os::unix::fs::symlink("gone", src.path().join("dangling")).unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();

            let fs: Arc<dyn FileSystem> = if cross_device {
                Arc::new(FakeDeviceFs::new(dst.path()))
            } else {
                Arc::new(LocalFs)
            };
            let sources = [
                vpath_for(&src.path().join("link")),
                vpath_for(&src.path().join("dangling")),
            ];
            let plan = plan(&fs, &sources, dst.path()).await;
            let kinds: Vec<StepKind> = plan.steps.iter().map(|s| s.kind()).collect();
            if cross_device {
                assert_eq!(
                    kinds,
                    [
                        StepKind::Symlink,
                        StepKind::Symlink,
                        StepKind::Remove,
                        StepKind::Remove
                    ]
                );
            } else {
                assert_eq!(kinds, [StepKind::Rename, StepKind::Rename]);
            }

            let report = run(fs, 21, plan, state.path()).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert!(report.skipped.is_empty(), "{:?}", report.skipped);
            for (name, target) in [("link", "real.txt"), ("dangling", "gone")] {
                assert!(
                    std::fs::symlink_metadata(src.path().join(name)).is_err(),
                    "cross_device={cross_device}: the source link {name} must be gone"
                );
                assert_eq!(
                    std::fs::read_link(dst.path().join(name)).unwrap(),
                    Path::new(target),
                    "cross_device={cross_device}"
                );
            }
            assert_eq!(
                std::fs::read(src.path().join("real.txt")).unwrap(),
                b"content",
                "what the link pointed at stays where it was"
            );
            assert!(!dst.path().join("real.txt").exists());
        }
    }

    /// The source link is removed only once the destination link is known
    /// to be on disk: created, its directory flushed, and only then the
    /// removal -- in that order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_makes_the_new_link_durable_before_removing_the_old_one() {
        let src = TempDir::new().unwrap();
        std::os::unix::fs::symlink("somewhere", src.path().join("link")).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fake = Arc::new(FakeDeviceFs::new(dst.path()));
        let fs: Arc<dyn FileSystem> = fake.clone();
        let plan = plan(&fs, &[vpath_for(&src.path().join("link"))], dst.path()).await;
        let report = run(fs, 22, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let calls = fake.calls.lock().unwrap().clone();
        let position = |call: String| {
            calls
                .iter()
                .position(|c| *c == call)
                .unwrap_or_else(|| panic!("no `{call}` among {calls:?}"))
        };
        let created = position(format!("symlink {}/link", dst.path().display()));
        let flushed = position(format!("sync {}", dst.path().display()));
        let removed = position(format!("remove {}/link", src.path().display()));
        assert!(created < flushed && flushed < removed, "{calls:?}");
    }

    /// No destination link, no removal. Three ways of not getting one: the
    /// name is taken and the job's policy skips it, creating it fails, and
    /// it is created but cannot be made durable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_keeps_a_source_link_whose_recreation_did_not_succeed() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Obstacle {
            NameTaken,
            CreationFails,
            NotDurable,
        }
        for obstacle in [
            Obstacle::NameTaken,
            Obstacle::CreationFails,
            Obstacle::NotDurable,
        ] {
            let src = TempDir::new().unwrap();
            std::os::unix::fs::symlink("somewhere", src.path().join("link")).unwrap();
            let dst = TempDir::new().unwrap();
            let state = TempDir::new().unwrap();

            let mut fake = FakeDeviceFs::new(dst.path());
            match obstacle {
                Obstacle::NameTaken => {
                    std::fs::write(dst.path().join("link"), b"someone else's").unwrap();
                }
                Obstacle::CreationFails => fake.fail_symlink = Some(ErrorKind::Permission),
                Obstacle::NotDurable => {
                    fake.fail_sync_containing = Some(dst.path().to_str().unwrap().to_string());
                }
            }
            let fs: Arc<dyn FileSystem> = Arc::new(fake);
            let plan = plan(&fs, &[vpath_for(&src.path().join("link"))], dst.path()).await;
            let report = run(fs, 23, plan.clone(), state.path()).await;
            // "Re-run failed" does not remove it without looking either.
            let again = crate::plan_from_report(&plan, &report);
            assert!(
                again
                    .steps
                    .iter()
                    .any(|s| matches!(s, Step::Symlink { .. }))
            );
            assert!(again.steps.iter().all(|s| !matches!(
                s,
                Step::Remove {
                    depends_on: None,
                    ..
                }
            )));

            assert_eq!(
                std::fs::read_link(src.path().join("link")).unwrap(),
                Path::new("somewhere"),
                "{obstacle:?}: the source link must survive"
            );
            match obstacle {
                Obstacle::NameTaken => {
                    assert!(report.errors.is_empty(), "{:?}", report.errors);
                    assert_eq!(
                        report.skipped.len(),
                        1,
                        "one decision, reported once: {:?}",
                        report.skipped
                    );
                    assert_eq!(
                        std::fs::read(dst.path().join("link")).unwrap(),
                        b"someone else's"
                    );
                }
                Obstacle::CreationFails | Obstacle::NotDurable => {
                    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
                    assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
                    assert!(
                        report.skipped[0]
                            .reason
                            .starts_with("prerequisite step 0 failed"),
                        "the removal must be reported as held back: {:?}",
                        report.skipped
                    );
                }
            }
        }
    }

    /// A fifo or a socket cannot be moved to another filesystem. It stays
    /// exactly where it is, with the directories above it; the report says
    /// so; and everything else in the tree is moved as usual.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_device_move_leaves_special_files_in_place_and_reports_them() {
        use std::os::unix::fs::FileTypeExt;
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world").unwrap();
        crate::planner::tests::make_fifo(&src.path().join("sub/pipe"));
        std::fs::create_dir(src.path().join("clean")).unwrap();
        std::fs::write(src.path().join("clean/c.txt"), b"!").unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(src.path().join("sock")).unwrap();
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(FakeDeviceFs::new(dst.path()));
        let plan = plan(&fs, &[vpath_for(src.path())], dst.path()).await;
        for step in &plan.steps {
            if let Step::Remove { target, .. } = step {
                let target = target.inner().as_str();
                assert!(
                    !target.ends_with("/pipe") && !target.ends_with("/sock"),
                    "no removal may be planned for a special file: {step:?}"
                );
            }
        }
        let report = run(fs, 24, plan, state.path()).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let reasons: std::collections::BTreeMap<String, &str> = report
            .skipped
            .iter()
            .map(|skip| {
                let relative = skip
                    .path
                    .inner()
                    .as_str()
                    .strip_prefix(src.path().to_str().unwrap())
                    .unwrap_or_else(|| panic!("a skip outside the source: {skip:?}"));
                (relative.to_string(), skip.reason.as_str())
            })
            .collect();
        assert_eq!(
            reasons.get("/sub/pipe").copied(),
            Some(
                "named pipe (fifo): special files are not moved to another filesystem; \
                 left where it is"
            )
        );
        assert_eq!(
            reasons.get("/sock").copied(),
            Some("socket: special files are not moved to another filesystem; left where it is")
        );
        // The two directories that still hold something could not be
        // removed, and that is reported too -- nothing else is.
        assert!(reasons.get("/sub").is_some_and(|r| r.contains("not empty")));
        assert!(reasons.get("").is_some_and(|r| r.contains("not empty")));
        assert_eq!(reasons.len(), 4, "{reasons:?}");

        // In place, untouched, still what they were.
        assert!(
            std::fs::symlink_metadata(src.path().join("sub/pipe"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert!(
            std::fs::symlink_metadata(src.path().join("sock"))
                .unwrap()
                .file_type()
                .is_socket()
        );
        // Everything else moved; the directory with nothing special in it
        // is gone from the source.
        assert!(!src.path().join("a.txt").exists());
        assert!(!src.path().join("sub/b.txt").exists());
        assert!(!src.path().join("clean").exists());
        let moved = dst.path().join(src.path().file_name().unwrap());
        assert_eq!(std::fs::read(moved.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(moved.join("sub/b.txt")).unwrap(), b"world");
        assert_eq!(std::fs::read(moved.join("clean/c.txt")).unwrap(), b"!");
        assert!(std::fs::symlink_metadata(moved.join("sub/pipe")).is_err());
        assert!(std::fs::symlink_metadata(moved.join("sock")).is_err());
    }

    /// Within one filesystem a move is a rename, and a rename carries a
    /// fifo as readily as a file: nothing to skip, nothing left behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_device_move_carries_a_special_file_selected_on_its_own() {
        use std::os::unix::fs::FileTypeExt;
        let src = TempDir::new().unwrap();
        crate::planner::tests::make_fifo(&src.path().join("pipe"));
        let dst = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let plan = plan(&fs, &[vpath_for(&src.path().join("pipe"))], dst.path()).await;
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].kind(), StepKind::Rename);

        let report = run(fs, 25, plan, state.path()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert!(std::fs::symlink_metadata(src.path().join("pipe")).is_err());
        assert!(
            std::fs::symlink_metadata(dst.path().join("pipe"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
}
