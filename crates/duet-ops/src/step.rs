// SPDX-License-Identifier: MIT
//! `Step` — the atomic unit of work a [`Plan`](crate::Plan) is made of.
//!
//! design.md §9.3: "Steps are concrete: `CreateDir`, `CopyFile`, `Reflink`,
//! `Rename`, `Link`, `SetMeta`, `Remove`, `Verify`." (`Symlink`,
//! `WriteTrashInfo` and `Skip` were added since.) Every field here is
//! plain, owned, serializable data — a `Step` describes *what* to do, never
//! *how* (no `FileSystem` handles, no open file descriptors), so a `Plan`
//! full of them can be journaled, replayed, and inspected by a recovery
//! reader that has no live VFS mount table at all (see [`crate::journal`]).

use duet_types::{MetaPatch, VPath};
use serde::{Deserialize, Serialize};

use crate::conflict::ConflictPolicy;

/// One step in a [`Plan`](crate::Plan)'s ordered step list.
///
/// Every variant that produces or replaces a destination path carries an
/// already-resolved `conflict: Option<ConflictPolicy>` — resolution happens
/// once, at plan-execution time (job-level default, then per-conflict user
/// answer, then "apply to all", per design.md §9.3's Conflicts section), not
/// re-decided per attempt. `None` means the planner found no pre-existing
/// destination at plan time (the common case); the executor still has to
/// re-check immediately before acting, since the world can change between
/// planning and execution — but it re-checks *whether* a conflict now
/// exists, not *how* to resolve one, which the plan already answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Step {
    /// Create a directory at `dest` (non-recursive — mirrors
    /// `FileSystem::create_dir`; the planner is responsible for ordering
    /// ancestor `CreateDir` steps before anything that writes inside them).
    CreateDir {
        dest: VPath,
        /// Permission bits for the new directory. `None` means "backend
        /// default" (see `duet_vfs::Mode::DEFAULT_DIR`); kept as a bare
        /// `u32` rather than depending on `duet-vfs`'s `Mode` type so this
        /// crate's plan data stays serializable and VFS-implementation
        /// agnostic, matching `duet_types::MetaPatch::mode`'s precedent.
        mode: Option<u32>,
    },
    /// Copy `source`'s content to `dest` via the general copy-strategy
    /// ladder (design.md §9.3: `copy_file_range` → sparse-aware buffered
    /// copy with `fadvise`). The planner emits [`Step::Reflink`] instead
    /// when it already knows a same-filesystem reflink applies; `CopyFile`
    /// is the fallback/general path, including cross-device copies.
    CopyFile {
        source: VPath,
        dest: VPath,
        /// Size at planning time, feeding `Plan`'s honest-progress totals
        /// (FR-OPS-03). The actual byte count copied may differ if the
        /// source changes underneath the job; the executor reports the
        /// discrepancy rather than silently trusting this number.
        size: u64,
        conflict: Option<ConflictPolicy>,
    },
    /// Copy-on-write reflink (`ioctl(FICLONE)`) — same filesystem, backend
    /// advertises `Caps::REFLINK`. If the reflink attempt itself fails at
    /// execution time (e.g. cross-subvolume on btrfs), the executor steps
    /// down the copy-strategy ladder for this one step rather than
    /// re-planning the whole job.
    Reflink {
        source: VPath,
        dest: VPath,
        size: u64,
        conflict: Option<ConflictPolicy>,
    },
    /// Move `source` to `dest`. Same-filesystem → `renameat2`; the terminal
    /// step of a cross-device move (copy → verify → fsync → unlink source)
    /// is represented as a `CopyFile`/`Reflink`/`Verify` sequence followed
    /// by a `Remove` of the source, *not* as a `Rename` step — `Rename`
    /// exists only for the case the backend can actually satisfy atomically
    /// (design.md §9.3: "Never unlink before the destination is durable").
    Rename {
        source: VPath,
        dest: VPath,
        conflict: Option<ConflictPolicy>,
        /// `step_index` this rename is contingent on, if any -- the same
        /// dependency-gating mechanism `Link`/`SetMeta`/`Remove`/`Verify`'s
        /// own fields document. `None` for every ordinary same-device
        /// move/rename (the overwhelming majority of `Rename` steps, whose
        /// ordering is purely positional and needs no gate at all).
        ///
        /// T-5.3.1 (freedesktop trash) is what actually needs this: a
        /// trash content move is preceded by a barrier
        /// [`Step::WriteTrashInfo`] (its `.trashinfo` sidecar must be
        /// durable *before* the content moves — see that variant's own
        /// doc comment), and this field is what stops the move from ever
        /// running if the sidecar write failed or was never reached —
        /// exactly the same "never unlink/move past a failed prerequisite"
        /// guarantee `Step::Remove`'s own `depends_on` gives a cross-device
        /// move's terminal removal.
        depends_on: Option<u32>,
    },
    /// Hardlink `dest` to `source` — either an explicit "create hardlink"
    /// user operation, or the second-and-later occurrence of an
    /// already-copied inode in this job's hardlink graph (T-5.1.7,
    /// design.md §9.3: `HashMap<(dev, ino), VPath>`), preserving link
    /// structure instead of duplicating the data. `source` is always a
    /// path *within this job's own destination tree* for the hardlink-graph
    /// case — the already-published first copy of the shared inode, never
    /// the original source file (linking to the original would make the
    /// "copy" alias the source instead of duplicating it, which a copy job
    /// must never do).
    ///
    /// `depends_on`: the `step_index` of the `CopyFile`/`Reflink` step that
    /// produced `source`, so a hardlink is never attempted against a
    /// destination whose own copy failed or was never reached — the same
    /// dependency-gating mechanism `Remove`/`Verify`/`SetMeta`'s own fields
    /// document. `None` for a hardlink with no such prerequisite (e.g. an
    /// explicit user "create hardlink" command against an
    /// already-existing, unrelated file).
    ///
    /// `original`: in a copy or move, the entry of the source tree this
    /// link stands for. If that is not the file `source` was copied from
    /// (any more), it is copied to `dest` itself instead. Not in journals
    /// written before the field existed, where the link is made regardless
    /// (a move then still compares before it removes anything).
    Link {
        source: VPath,
        dest: VPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original: Option<VPath>,
        depends_on: Option<u32>,
    },
    /// Create a symbolic link at `link_path` whose stored target is
    /// `target`: T-5.2.7's "create symlink" user operation (see
    /// [`crate::plan_symlink`]), and what a copy or a cross-device move
    /// plans for every symlink it finds in its source (FR-OPS-01) --
    /// `target` is then the source link's own text, so the link is
    /// recreated and never followed.
    ///
    /// The source/target distinction that separates this from
    /// [`Step::Link`] directly above is worth restating at this layer,
    /// because the field types differ and the difference is load-bearing:
    /// `Link`'s `source` is a real [`VPath`] that must already exist,
    /// since a hardlink is a second directory entry for one existing
    /// inode. `Symlink`'s `target` is a plain `String` stored verbatim
    /// inside the link, never resolved and never required to exist — a
    /// dangling link, a relative `../sibling`, or a target outside this
    /// backend's own path space are all ordinary things to create. See
    /// `duet_vfs::FileSystem::symlink`'s own doc comment for the full
    /// rationale; nothing between here and that call reinterprets
    /// `target`.
    ///
    /// `depends_on`: same dependency-gating mechanism `Link`'s own field
    /// documents — the `step_index` this creation is contingent on, so a
    /// symlink is never created inside a directory whose `CreateDir`
    /// failed. `None` for a standalone user-invoked "create a symlink
    /// here" (what [`crate::plan_symlink`] emits), which has no
    /// prerequisite step, and for the links a copy or move recreates:
    /// like a `CopyFile`, those are ordered after their directory's
    /// `CreateDir` by position alone.
    Symlink {
        target: String,
        link_path: VPath,
        depends_on: Option<u32>,
    },
    /// Apply a metadata patch to `target`. The *order* fields within `patch`
    /// are applied in (mode → xattrs/ACL/SELinux label → timestamps →
    /// ownership last, per design.md §9.3 — writing xattrs perturbs ctime,
    /// and `chown` clears setuid/setgid bits for a non-`CAP_FSETID` caller)
    /// is the VFS backend's concern (`duet_vfs::local::meta::set_meta`),
    /// not encoded in the data here.
    ///
    /// `depends_on` (T-5.1.6): the `step_index` of the `CreateDir`/
    /// `CopyFile`/`Reflink` step that produced `target`, so metadata is
    /// never applied to a destination whose own creation/copy step failed
    /// or was never reached -- the same dependency-gating mechanism
    /// `Remove`/`Verify`'s own fields already document. `None` for a
    /// standalone metadata edit with no such prerequisite (not emitted by
    /// any planner today, but the field stays generally useful).
    SetMeta {
        target: VPath,
        patch: MetaPatch,
        depends_on: Option<u32>,
    },
    /// Remove `target`. Deletes are journaled *before* execution (design.md
    /// §9.3: "so the undo stack has something to work from for trash
    /// operations"), which is exactly what an `Intent` journal record
    /// already guarantees for every step kind — nothing `Remove`-specific
    /// is needed beyond picking [`RemoveMode`] correctly.
    ///
    /// `depends_on`: for the terminal `Remove` of a cross-device move (the
    /// source, once its copy is durable), the `step_index` of the
    /// `CopyFile`/`Reflink`/`Verify` step this removal is contingent on —
    /// `None` for a plain delete with no such prerequisite. See the
    /// executor's own dependency-gating doc comment (T-5.1.5) for exactly
    /// what "contingent on" means operationally: this is what keeps a
    /// cross-device move from ever unlinking a source whose destination
    /// copy failed, which nothing enforced before this field existed (the
    /// step loop previously advanced through `Failed`/`Skipped` outcomes
    /// unconditionally).
    Remove {
        target: VPath,
        mode: RemoveMode,
        depends_on: Option<u32>,
    },
    /// Verify `dest` against `source` (or against a recorded expected hash)
    /// by content hash — FR-OPS-08's optional post-copy verification, or
    /// the optional (`PlanOptions::verify`-gated — design.md §9.3: "verify
    /// (if enabled)") verify step of a cross-device move before the source
    /// is unlinked. Read-only: never mutates either path.
    ///
    /// `depends_on`: the `step_index` of the `CopyFile`/`Reflink` step
    /// that produced `dest`, so a copy that failed or was skipped never
    /// gets "verified" against stale/nonexistent content — same
    /// dependency-gating mechanism `Remove`'s own field documents.
    /// `None` for a verify with no such prerequisite (not currently
    /// emitted by any planner, but the field stays generally useful, not
    /// move-specific).
    Verify {
        source: VPath,
        dest: VPath,
        algorithm: VerifyAlgorithm,
        depends_on: Option<u32>,
    },
    /// Writes a freedesktop-trash-spec `.trashinfo` sidecar file to
    /// `info_path` (T-5.3.1, design.md §9.10/FR-CFG-07) — `content` is the
    /// already-formatted `[Trash Info]` block
    /// (`duet_platform::trash::resolve_trash_destination`'s output),
    /// written verbatim at mode `0600`.
    ///
    /// Carries no `depends_on` of its own — it runs first, unconditionally,
    /// as the barrier the paired trash-content [`Step::Rename`] depends on
    /// (see that field's own doc comment). Written *before* the content
    /// move rather than after: design.md's own journal philosophy is
    /// "declare intent before the side effect" (an `Intent` journal record
    /// before every step's effect, a `Completion` after), and this
    /// ordering extends the same principle one step further — if a crash
    /// lands between the two, an orphaned `.trashinfo` pointing at content
    /// still sitting at its original path is recoverable and inspectable
    /// (T-5.2.5's resume can still complete the interrupted move), whereas
    /// trashed content with no metadata at all would be functionally
    /// unrestorable (the original path is lost). A single small metadata-
    /// only write, closer in shape to [`Step::SetMeta`] than to
    /// [`Step::CopyFile`] — no partial-file staging needed for a write
    /// this small and atomic.
    WriteTrashInfo { info_path: VPath, content: String },
    /// Do nothing to `path`, and say why: the planner found an entry it
    /// will not carry over, and this step is how the plan, the journal and
    /// the job's report all get to know about it (FR-OPS-01).
    ///
    /// A copy or cross-device move emits one for every fifo, socket and
    /// device node in its source (there is no honest way to "copy" one:
    /// a pipe has no content, a socket belongs to the process that bound
    /// it, a device node needs privilege and names hardware), and for a
    /// symlink whose target cannot be read back as text. Running it has no
    /// side effect at all and always ends [`StepOutcome::Skipped`] with
    /// `reason`, so the job finishes "completed with skips" and lists the
    /// entry, instead of claiming a complete copy it did not make. In a
    /// move nothing is gated on it and no `Remove` is planned for `path`:
    /// the source stays exactly where it is.
    ///
    /// It is a step, rather than a list kept beside the plan, so that
    /// everything that already follows a step keeps working unchanged: the
    /// `Intent`/`Completion` records, a resume after a crash (which runs
    /// it again and so reports it again -- the first report died with the
    /// process), and "re-run the skipped items".
    ///
    /// [`StepOutcome::Skipped`]: crate::StepOutcome::Skipped
    Skip { path: VPath, reason: String },
}

impl Step {
    /// The step's kind, independent of its field values — what the crash-
    /// safety table (`docs/crash-safety.md`, T-2.3.2) is organised by, and
    /// what `JournalRecord`/progress-reporting code matches on without
    /// having to destructure every variant's full field set.
    pub fn kind(&self) -> StepKind {
        match self {
            Step::CreateDir { .. } => StepKind::CreateDir,
            Step::CopyFile { .. } => StepKind::CopyFile,
            Step::Reflink { .. } => StepKind::Reflink,
            Step::Rename { .. } => StepKind::Rename,
            Step::Link { .. } => StepKind::Link,
            Step::Symlink { .. } => StepKind::Symlink,
            Step::SetMeta { .. } => StepKind::SetMeta,
            Step::Remove { .. } => StepKind::Remove,
            Step::Verify { .. } => StepKind::Verify,
            Step::WriteTrashInfo { .. } => StepKind::WriteTrashInfo,
            Step::Skip { .. } => StepKind::Skip,
        }
    }

    /// The `step_index` this step is contingent on, if it carries such a
    /// dependency at all — the same field the executor's own dependency
    /// gate reads (`crate::executor`'s `step_depends_on`, which now
    /// delegates here) and the thing [`crate::plan_from_report`] has to
    /// *remap* when it rebuilds a subset of a plan's steps into a smaller
    /// re-run plan.
    ///
    /// `Link`, `Symlink`, `SetMeta`, `Remove`, `Verify`, and (since T-5.3.1)
    /// `Rename` carry a `depends_on` field; `CreateDir`, `CopyFile`,
    /// `Reflink`, `WriteTrashInfo`, and `Skip` do not, and their `None` here is a
    /// genuine "there is no dependency to express," not a missing one —
    /// their ordering is *positional* instead (`WriteTrashInfo` in
    /// particular is *itself* always the barrier something else depends
    /// on, never the dependent — see its own doc comment). See
    /// [`crate::plan_mkdir`]'s own doc comment: "`Step::CreateDir` has no
    /// `depends_on` field, and doesn't need one... Position in
    /// `Plan::steps` therefore already guarantees ordering."
    ///
    /// Every variant is matched explicitly (no wildcard arm), same
    /// reasoning as [`Step::kind`]'s: a future `Step` variant that carries
    /// a dependency should fail to compile here rather than silently
    /// report `None` and lose its gating.
    pub fn depends_on(&self) -> Option<u32> {
        match self {
            Step::Link { depends_on, .. }
            | Step::Symlink { depends_on, .. }
            | Step::SetMeta { depends_on, .. }
            | Step::Remove { depends_on, .. }
            | Step::Verify { depends_on, .. }
            | Step::Rename { depends_on, .. } => *depends_on,
            Step::CreateDir { .. } | Step::CopyFile { .. } | Step::Reflink { .. } => None,
            Step::WriteTrashInfo { .. } => None,
            Step::Skip { .. } => None,
        }
    }

    /// The path this step creates or puts an entry at, for the step kinds
    /// that can meet a conflict there (`CreateDir`, `CopyFile`, `Reflink`,
    /// `Rename`, `Link`, `Symlink`) -- what the executor marks as the job's
    /// own output (`crate::executor`, "A job never overwrites its own
    /// output"). Exhaustive for the same reason as [`Step::depends_on`].
    pub fn written_path(&self) -> Option<&VPath> {
        match self {
            Step::CreateDir { dest, .. }
            | Step::CopyFile { dest, .. }
            | Step::Reflink { dest, .. }
            | Step::Rename { dest, .. }
            | Step::Link { dest, .. } => Some(dest),
            Step::Symlink { link_path, .. } => Some(link_path),
            // Written `create_new`, never through conflict resolution.
            Step::WriteTrashInfo { .. } => None,
            Step::SetMeta { .. }
            | Step::Remove { .. }
            | Step::Verify { .. }
            | Step::Skip { .. } => None,
        }
    }

    /// The file whose content the step reads. (A [`Step::Link`] may have to, but
    /// is made of a file with a number, which a member of an archive is not.)
    pub(crate) fn reads(&self) -> Option<&VPath> {
        match self {
            Step::CopyFile { source, .. }
            | Step::Reflink { source, .. }
            | Step::Verify { source, .. } => Some(source),
            _ => None,
        }
    }

    /// The path beside which the step makes its entry under a scratch name
    /// (`Intent`'s `partial_name`) before it gets this one. A link only does
    /// where it replaces something, or has to copy the file after all.
    pub(crate) fn staged_beside(&self) -> Option<&VPath> {
        match self {
            Step::CopyFile { dest, .. } | Step::Reflink { dest, .. } | Step::Link { dest, .. } => {
                Some(dest)
            }
            Step::Symlink { link_path, .. } => Some(link_path),
            Step::CreateDir { .. }
            | Step::Rename { .. }
            | Step::WriteTrashInfo { .. }
            | Step::SetMeta { .. }
            | Step::Remove { .. }
            | Step::Verify { .. }
            | Step::Skip { .. } => None,
        }
    }

    /// Points [`Step::written_path`] at `path` -- what a resume checks for
    /// a step the journal says was published under an alternate name
    /// ([`crate::Plan::landed`]). A no-op for kinds without one.
    pub(crate) fn set_written_path(&mut self, path: VPath) {
        match self {
            Step::CreateDir { dest, .. }
            | Step::CopyFile { dest, .. }
            | Step::Reflink { dest, .. }
            | Step::Rename { dest, .. }
            | Step::Link { dest, .. } => *dest = path,
            Step::Symlink { link_path, .. } => *link_path = path,
            Step::WriteTrashInfo { .. }
            | Step::SetMeta { .. }
            | Step::Remove { .. }
            | Step::Verify { .. }
            | Step::Skip { .. } => {}
        }
    }

    /// The path a step that follows another acts on *because* it is that
    /// step's output: a `SetMeta`'s target, a `Verify`'s destination, a
    /// `Link`'s source. `None` for every other kind.
    pub(crate) fn followed_path_mut(&mut self) -> Option<&mut VPath> {
        match self {
            Step::SetMeta { target, .. } => Some(target),
            Step::Verify { dest, .. } => Some(dest),
            Step::Link { source, .. } => Some(source),
            _ => None,
        }
    }

    /// Planned byte count this step contributes to `Plan`'s totals, or `0`
    /// for steps with no content-transfer size of their own (everything
    /// but `CopyFile`/`Reflink`).
    pub fn planned_bytes(&self) -> u64 {
        match self {
            Step::CopyFile { size, .. } | Step::Reflink { size, .. } => *size,
            _ => 0,
        }
    }
}

/// [`Step`] without its field payload — a cheap, `Copy` tag for
/// classification (journal records, progress events, the crash-safety
/// table). See [`Step::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StepKind {
    CreateDir,
    CopyFile,
    Reflink,
    Rename,
    Link,
    Symlink,
    SetMeta,
    Remove,
    Verify,
    WriteTrashInfo,
    Skip,
}

/// Which removal semantics a [`Step::Remove`] uses.
///
/// A deliberately plain, serializable mirror of `duet_vfs::RemoveKind`
/// rather than a re-export of it: `duet-vfs`'s type isn't
/// `Serialize`/`Deserialize` (it has no reason to be, at the `FileSystem`
/// trait layer), and plan/journal data must be. The executor (T-5.1.x) maps
/// this to `duet_vfs::RemoveKind` at the one call site that actually invokes
/// `FileSystem::remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RemoveMode {
    /// A single file, symlink, or other non-directory node.
    File,
    /// A directory that must already be empty.
    EmptyDir,
    /// Recursively remove a directory and everything under it. The only
    /// mode whose interruption mid-way leaves genuinely partial state on
    /// disk (some descendants gone, others not) rather than an atomic
    /// all-or-nothing change — see `docs/crash-safety.md`.
    Recursive,
}

/// Which algorithm a [`Step::Verify`] uses to compare `source` and `dest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VerifyAlgorithm {
    /// BLAKE3 content hash (FR-OPS-08's specified algorithm, T-5.1.12).
    Blake3,
    /// Cheap fallback: compare sizes only, no content read. Used where a
    /// full hash isn't warranted (e.g. verifying a reflink, which cannot
    /// have corrupted data in transit — design.md §9.3's `CopyOutcome`
    /// doc comment).
    SizeOnly,
}
