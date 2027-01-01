// SPDX-License-Identifier: MIT
//! Device anchors: a job notices when a folder it works in is no longer on
//! the drive it was on when the job was planned.
//!
//! # The problem
//!
//! A job that is paused, waiting at a conflict, retry or out-of-space
//! prompt, or simply between two steps holds no descriptor on its
//! destination volume, so that volume can be unmounted underneath it --
//! by Duet's own drive menu, `umount`, a desktop's eject. When the mount
//! point is a directory the user can write to (an `fstab` disk mounted at
//! `~/backup`), the rest of the job then lands on the *parent*
//! filesystem, in the now-empty mount point directory, and reports
//! success; a move unlinks the sources of those copies. When the disk is
//! mounted again, the copies are hidden under it.
//!
//! # The guard
//!
//! The planners record, for the job's destination folder and for the
//! folders its sources are in, which device and which mount each was on
//! when the job was planned ([`FileSystem::device_of`]: `st_dev` and,
//! where the backend knows it, the Linux mount id, which tells two bind
//! mounts of one filesystem apart): a [`DeviceAnchor`] per folder, in
//! [`crate::Plan::anchors`]. The executor ([`DeviceGuard`]) probes the
//! anchor each of a step's paths is under before the step acts. A gated
//! step (the `Remove` of a cross-device move's source) is checked against
//! the anchors of the step it is gated on too, and every `Remove` against
//! every destination anchor -- a rebuilt plan's removals no longer carry
//! their `depends_on` -- so a source is never unlinked while the
//! destination its copy went to is away.
//!
//! How fresh that probe must be follows from what the step can do
//! ([`Freshness`]). Before anything is created, published under its final
//! name, renamed, linked or removed, and before a copy of 1 MiB or more
//! starts streaming, it is made for the check (`Freshness::Now`): every
//! step kind but the ones below, a copy's publish (its source's folder and
//! its destination's), and the answer to a conflict prompt. Before a step
//! that only stages a small copy under its `.duet-partial-*` name, reads,
//! or changes the metadata of something the job created -- the start of a
//! small `CopyFile`/`Reflink`, a `SetMeta`, a `Verify` -- a successful
//! probe of the same anchor started at most 100 ms earlier will do
//! (`Freshness::Recent`), and, once a waiting task has seen the resume,
//! none from before a pause. Every wait the job can be in (a pause, a
//! prompt, a retry's backoff, an out-of-space pause, the sync window)
//! ends in one of these checks.
//!
//! On a mismatch the job stops: the step fails with a message saying what
//! was found, every step after it fails as "not attempted" with the same
//! reason (nothing is dropped from the report, and "re-run failed" brings
//! all of it back), no further step starts, and copies in flight stop at
//! their next chunk. It is the destination's *own* recorded device that is
//! compared, never the source's, so a cross-device move -- the destination
//! on another device by intent -- is unaffected. A source's folder that is
//! simply gone (renamed or deleted by someone) fails only the step that
//! needed it, as any missing source does.
//!
//! # Re-run and resume
//!
//! Device numbers and mount ids are not stable across a re-plug (`sdb`
//! becomes `sdc`), a remount or a reboot (btrfs subvolumes get anonymous
//! numbers at mount time), so a plan rebuilt for "re-run failed" or for a
//! resume after a crash carries its anchors *without* them
//! ([`DeviceAnchor::forget_device`]): each is recorded afresh the first
//! time the new job checks it. What is kept is whether the folder was the
//! root of a mount at plan time (`mount_root`: on another mount than its
//! parent); a re-recorded anchor that was one and is no longer one -- on
//! the same mount as its parent, the shape of an empty mount point --
//! stops the job the same way.
//!
//! # Cost
//!
//! One probe of an anchor folder per `Now` check, never of the file
//! itself; `LocalFs` answers it with one bare `statx` (no extended
//! attributes). In a copy of many small files that is about two per file
//! (the publish's), the `Recent` checks being shared. See
//! `docs/perf-baseline.md` for the measurement.
//!
//! # What it does not cover
//!
//! - The instant between a `Now` check and the step's own system call: an
//!   unmount that lands there lets that one step act on the parent
//!   filesystem. The job stops at its next check.
//! - Up to 100 ms after an unmount, a `Recent` check can still pass: a
//!   small copy may then stage its file on the filesystem underneath (the
//!   check before its publish removes it instead of publishing it), and a
//!   `SetMeta` may apply to an entry of the same name *under* the mount
//!   point -- one only the user can have put there before the drive was
//!   mounted over it.
//! - Without mount ids (kernels before 5.8, backends that report none), a
//!   bind mount of the *same* filesystem taken away keeps `st_dev` and is
//!   not noticed, nor is a drive unmounted and mounted again under the
//!   same device number between two checks.
//! - A mount *nested inside* an anchor folder (the destination tree
//!   contains another mount point): only the anchors themselves are
//!   watched.
//! - A backend that reports no device (`dev` is `None`): its folders get
//!   no anchor.
//! - Plans other than a copy's and a move's (delete, trash, attributes,
//!   the single-entry creators) carry no anchors.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use duet_types::{ErrorKind, Metadata, Result, VPath, VfsError};
use duet_vfs::{DeviceIdentity, FileSystem};
use serde::{Deserialize, Serialize};

use crate::step::Step;

/// Which side of a job an anchored folder is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AnchorRole {
    /// The folder a copy or move writes into.
    Destination,
    /// A folder the job's sources are in (or a source folder that is a
    /// mount point itself).
    Source,
}

/// A folder of a job and the device it was on when the job was planned.
/// See the module documentation of `anchor` in this crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAnchor {
    pub path: VPath,
    pub role: AnchorRole,
    /// `st_dev` when the job was planned; `None` in a rebuilt plan (re-run,
    /// resume), whose job records it the first time it checks.
    #[serde(default)]
    pub dev: Option<u64>,
    /// The mount id (Linux `STATX_MNT_ID`) when the job was planned, where
    /// the backend reports one: tells two bind mounts of one filesystem
    /// apart, which share `dev`. `None` when unknown, and in a rebuilt plan.
    #[serde(default)]
    pub mount_id: Option<u64>,
    /// The folder was the root of a mount when the job was planned: on a
    /// different mount (or device) than its parent.
    #[serde(default)]
    pub mount_root: bool,
}

impl DeviceAnchor {
    /// The anchor of a rebuilt plan: same folder, device to be recorded
    /// again by the job that runs it (see the module documentation).
    pub fn forget_device(&self) -> DeviceAnchor {
        DeviceAnchor {
            dev: None,
            mount_id: None,
            ..self.clone()
        }
    }

    fn identity(&self) -> Option<DeviceIdentity> {
        self.dev.map(|dev| DeviceIdentity {
            dev: Some(dev),
            mount_id: self.mount_id,
        })
    }
}

/// Whether two answers of [`FileSystem::device_of`] name the same mount:
/// the same device and, when both know it, the same mount id.
fn same_mount(a: DeviceIdentity, b: DeviceIdentity) -> bool {
    a.dev == b.dev
        && match (a.mount_id, b.mount_id) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
}

/// Collects a planner's anchors, one per folder, probing each folder once.
#[derive(Default)]
pub(crate) struct AnchorBuilder {
    anchors: Vec<DeviceAnchor>,
    /// Folder -> its identity, for every folder already probed (`None`: it
    /// reported no device, or could not be probed).
    probed: HashMap<VPath, Option<DeviceIdentity>>,
}

impl AnchorBuilder {
    /// Anchors `dest_dir`, the folder a copy or move writes into. A folder
    /// that cannot be probed gets no anchor (the job fails on it anyway).
    pub(crate) async fn destination(&mut self, fs: &dyn FileSystem, dest_dir: &VPath) {
        self.anchor(fs, dest_dir, AnchorRole::Destination).await;
    }

    /// Anchors the folder `source` is in, and `source` itself when it is a
    /// folder on a different mount than its parent (a mount point being
    /// copied or moved as a whole). `meta` is the planner's own `lstat` of
    /// `source`.
    pub(crate) async fn source(&mut self, fs: &dyn FileSystem, source: &VPath, meta: &Metadata) {
        let Some(parent) = source.parent() else {
            return;
        };
        self.anchor(fs, &parent, AnchorRole::Source).await;
        if meta.is_dir() {
            self.anchor_if_mount_root(fs, source).await;
        }
    }

    pub(crate) fn finish(self) -> Vec<DeviceAnchor> {
        self.anchors
    }

    async fn probe(&mut self, fs: &dyn FileSystem, path: &VPath) -> Option<DeviceIdentity> {
        if let Some(identity) = self.probed.get(path) {
            return *identity;
        }
        let identity = fs
            .device_of(path)
            .await
            .ok()
            .filter(|identity| identity.dev.is_some());
        self.probed.insert(path.clone(), identity);
        identity
    }

    /// Whether `path` (with `identity`) is on another mount than its parent.
    async fn is_mount_root(
        &mut self,
        fs: &dyn FileSystem,
        path: &VPath,
        identity: DeviceIdentity,
    ) -> bool {
        match path.parent() {
            Some(parent) => self
                .probe(fs, &parent)
                .await
                .is_some_and(|parent| !same_mount(parent, identity)),
            None => false,
        }
    }

    async fn anchor_if_mount_root(&mut self, fs: &dyn FileSystem, path: &VPath) {
        if self.anchors.iter().any(|a| &a.path == path) {
            return;
        }
        let Some(identity) = self.probe(fs, path).await else {
            return;
        };
        if self.is_mount_root(fs, path, identity).await {
            self.push(path, AnchorRole::Source, identity, true);
        }
    }

    async fn anchor(&mut self, fs: &dyn FileSystem, path: &VPath, role: AnchorRole) {
        if let Some(existing) = self.anchors.iter_mut().find(|a| &a.path == path) {
            // The same folder is a source's folder and the destination
            // (a copy into the folder it is made from): say "destination".
            if role == AnchorRole::Destination {
                existing.role = role;
            }
            return;
        }
        let Some(identity) = self.probe(fs, path).await else {
            return;
        };
        let mount_root = self.is_mount_root(fs, path, identity).await;
        self.push(path, role, identity, mount_root);
    }

    fn push(&mut self, path: &VPath, role: AnchorRole, identity: DeviceIdentity, root: bool) {
        self.anchors.push(DeviceAnchor {
            path: path.clone(),
            role,
            dev: identity.dev,
            mount_id: identity.mount_id,
            mount_root: root,
        });
    }
}

/// Why a check failed.
#[derive(Debug, Clone, Copy)]
enum Mismatch {
    /// On another device or mount than the one recorded.
    Moved,
    /// The folder is gone.
    Gone,
    /// A rebuilt plan's anchor that was a mount root is no longer one.
    NotMounted,
}

/// How recent the evidence for a check has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Freshness {
    /// A probe made for this check. Before anything is created, published
    /// under its final name, renamed, linked or removed, and before a large
    /// copy starts streaming.
    Now,
    /// A successful probe of the anchor that started at most [`RECENT`]
    /// ago, and not before the job was last paused, will do. Before a step
    /// that only stages a small copy under its `.duet-partial-*` name
    /// (which the `Now` check before its publish removes again when the
    /// drive is gone), reads, or changes metadata of what the job created.
    Recent,
}

/// How old a successful probe may be for a [`Freshness::Recent`] check.
const RECENT: std::time::Duration = std::time::Duration::from_millis(100);

/// A copy at least this large starts only after a [`Freshness::Now`]
/// check: within [`RECENT`] of an unmount it would otherwise stream that
/// much onto the filesystem underneath before its publish check stops it.
const LARGE_COPY_BYTES: u64 = 1024 * 1024;

/// The freshness `step` is checked with before it acts.
fn freshness_for(step: &Step) -> Freshness {
    match step {
        Step::CopyFile { size, .. } | Step::Reflink { size, .. } if *size < LARGE_COPY_BYTES => {
            Freshness::Recent
        }
        Step::SetMeta { .. } | Step::Verify { .. } => Freshness::Recent,
        _ => Freshness::Now,
    }
}

struct Guarded {
    anchor: DeviceAnchor,
    /// The identity checks compare against: the plan's, or the one recorded
    /// at the first check when the plan has none.
    recorded: Mutex<Option<DeviceIdentity>>,
    /// When the latest successful probe of this anchor *started*, in
    /// nanoseconds since [`DeviceGuard::origin`] (plus one, so `0` is
    /// "never").
    verified_at: AtomicU64,
}

/// Why the job was stopped.
struct Halt {
    reason: String,
    /// Only a source is not where it was: what was copied is, and can still be
    /// given its mode.
    is_only_a_source: bool,
}

/// The executor's side of the anchors: see the module documentation.
pub(crate) struct DeviceGuard {
    anchors: Vec<Guarded>,
    /// Anchor path (inner, as a string) -> indices into `anchors` (one per
    /// mount the same inner path exists in).
    by_path: HashMap<String, Vec<usize>>,
    /// Indices of the destination anchors, which every `Remove` is checked
    /// against: a rebuilt move's source removals carry no `depends_on` on
    /// their copies any more, and must still not run while the copies'
    /// destination is away.
    destinations: Vec<usize>,
    origin: std::time::Instant,
    /// A [`Freshness::Recent`] check accepts only a probe started after
    /// this ([`DeviceGuard::forget_checks`]).
    fresh_after: AtomicU64,
    /// Set by the first mismatch; every later check fails with it.
    halted: Mutex<Option<Halt>>,
    /// `halted.is_some()`, cheap enough to ask on every chunk of a copy.
    stopped: AtomicBool,
}

impl DeviceGuard {
    pub(crate) fn new(anchors: &[DeviceAnchor]) -> DeviceGuard {
        let mut by_path: HashMap<String, Vec<usize>> = HashMap::new();
        let mut destinations = Vec::new();
        let mut guarded = Vec::with_capacity(anchors.len());
        for anchor in anchors {
            by_path
                .entry(anchor.path.inner().as_str().to_string())
                .or_default()
                .push(guarded.len());
            if anchor.role == AnchorRole::Destination {
                destinations.push(guarded.len());
            }
            guarded.push(Guarded {
                recorded: Mutex::new(anchor.identity()),
                anchor: anchor.clone(),
                verified_at: AtomicU64::new(0),
            });
        }
        DeviceGuard {
            anchors: guarded,
            by_path,
            destinations,
            origin: std::time::Instant::now(),
            fresh_after: AtomicU64::new(0),
            halted: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }

    /// (Also after a panic: this is what stops the job then.)
    fn reason(&self) -> std::sync::MutexGuard<'_, Option<Halt>> {
        self.halted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why the job was stopped, once it has been.
    pub(crate) fn halted(&self) -> Option<String> {
        self.reason().as_ref().map(|halt| halt.reason.clone())
    }

    /// The same, unless it was only for a source.
    pub(crate) fn halted_for_more_than_a_source(&self) -> Option<String> {
        let halt = self.reason();
        let halt = halt.as_ref().filter(|halt| !halt.is_only_a_source);
        halt.map(|halt| halt.reason.clone())
    }

    /// Whether a [`Step::SetMeta`] may still act, though nothing else may.
    pub(crate) fn halted_only_for_a_source(&self) -> bool {
        self.reason()
            .as_ref()
            .is_some_and(|halt| halt.is_only_a_source)
    }

    /// Stops the job for another reason: before its first step
    /// (`crate::executor::one_folder`), or because one panicked.
    pub(crate) fn stop(&self, reason: String) {
        self.halt_for(reason, false);
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// The reason that stays, and whether it is the first. (A source that is gone
    /// does not hide that the destination is as well.)
    fn halt_for(&self, reason: String, is_only_a_source: bool) -> (String, bool) {
        let mut halted = self.reason();
        let first = halted.is_none();
        let stays = matches!(&*halted, Some(h) if !h.is_only_a_source || is_only_a_source);
        if !stays {
            *halted = Some(Halt {
                reason: reason.clone(),
                is_only_a_source,
            });
        }
        let reason = halted.as_ref().map_or(reason, |halt| halt.reason.clone());
        (reason, first)
    }

    /// Whether the job has been stopped: what a copy in flight asks between
    /// chunks, so it stops streaming.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Makes every later check probe afresh: called when the job resumes
    /// from a pause, which can have lasted any length of time.
    pub(crate) fn forget_checks(&self) {
        self.fresh_after.store(self.now(), Ordering::SeqCst);
    }

    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }

    /// Checks every anchor `step` touches -- its own paths and, for a gated
    /// step, those of the step it is gated on (`steps` is the plan's step
    /// list); a `Remove` also every destination anchor -- as fresh as the
    /// step needs ([`Freshness`]). A `SetMeta` has nothing to do with the
    /// source of what it completes, which may be gone by then.
    pub(crate) async fn check_step(
        &self,
        fs: &dyn FileSystem,
        step: &Step,
        steps: &[Step],
    ) -> Result<()> {
        let needs_sources = !matches!(step, Step::SetMeta { .. });
        // A job without anchors can be stopped as well.
        self.goes_on(needs_sources)?;
        if self.anchors.is_empty() {
            return Ok(());
        }
        let mut paths = step_paths(step);
        if let Some(dependency) = step.depends_on().and_then(|i| steps.get(i as usize)) {
            match (step, dependency) {
                (
                    Step::SetMeta { .. },
                    Step::CopyFile { dest, .. }
                    | Step::Reflink { dest, .. }
                    | Step::Rename { dest, .. }
                    | Step::Verify { dest, .. }
                    | Step::Link { dest, .. },
                ) => paths.push(dest),
                _ => paths.extend(step_paths(dependency)),
            }
        }
        let mut indices = self.indices_of(&paths);
        if matches!(step, Step::Remove { .. }) {
            for &index in &self.destinations {
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
        }
        self.check_indices(fs, &indices, freshness_for(step), needs_sources)
            .await
    }

    /// Checks the anchor each of `paths` is under (the nearest anchored
    /// folder that is it or contains it).
    pub(crate) async fn check_paths(
        &self,
        fs: &dyn FileSystem,
        paths: &[&VPath],
        freshness: Freshness,
    ) -> Result<()> {
        let indices = self.indices_of(paths);
        self.check_indices(fs, &indices, freshness, true).await
    }

    fn indices_of(&self, paths: &[&VPath]) -> Vec<usize> {
        let mut indices: Vec<usize> = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(index) = self.anchor_of(path)
                && !indices.contains(&index)
            {
                indices.push(index);
            }
        }
        indices
    }

    async fn check_indices(
        &self,
        fs: &dyn FileSystem,
        indices: &[usize],
        freshness: Freshness,
        needs_sources: bool,
    ) -> Result<()> {
        self.goes_on(needs_sources)?;
        for &index in indices {
            self.verify(fs, index, freshness).await?;
            self.goes_on(needs_sources)?;
        }
        Ok(())
    }

    /// An error if the job was stopped, for a source only if that matters.
    fn goes_on(&self, needs_sources: bool) -> Result<()> {
        let halted = match needs_sources {
            true => self.halted(),
            false => self.halted_for_more_than_a_source(),
        };
        halted.map_or(Ok(()), |reason| Err(halted_error(reason)))
    }

    fn anchor_of(&self, path: &VPath) -> Option<usize> {
        let mut prefix = path.inner().as_str();
        loop {
            let key = if prefix.is_empty() { "/" } else { prefix };
            if let Some(indices) = self.by_path.get(key)
                && let Some(&index) = indices
                    .iter()
                    .find(|&&i| self.anchors[i].anchor.path.mount() == path.mount())
            {
                return Some(index);
            }
            if prefix.is_empty() {
                return None;
            }
            prefix = &prefix[..prefix.rfind('/')?];
        }
    }

    async fn verify(&self, fs: &dyn FileSystem, index: usize, freshness: Freshness) -> Result<()> {
        let guarded = &self.anchors[index];
        let started = self.now();
        if freshness == Freshness::Recent {
            let at = guarded.verified_at.load(Ordering::SeqCst);
            if at != 0
                && at > self.fresh_after.load(Ordering::SeqCst)
                && started.saturating_sub(at) <= RECENT.as_nanos() as u64
            {
                return Ok(());
            }
        }
        let path = &guarded.anchor.path;
        let now = match fs.device_of(path).await {
            Ok(identity) => identity,
            // A source's folder that is gone (renamed or removed by
            // someone) fails the step that needed it, like any missing
            // source; it is no evidence about the destination's drive.
            Err(e)
                if e.kind() == ErrorKind::NotFound && guarded.anchor.role == AnchorRole::Source =>
            {
                return Err(Box::new(VfsError::new(
                    ErrorKind::NotFound,
                    format!(
                        "the source folder {} no longer exists",
                        path.inner().as_str()
                    ),
                )));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(self.halt(&guarded.anchor, Mismatch::Gone));
            }
            // Anything else (an I/O error, a dropped connection) is the
            // step's error, handled like any other: retried when
            // transient, reported when not.
            Err(e) => return Err(e),
        };
        if now.dev.is_some() {
            let recorded = *guarded.recorded.lock().unwrap();
            if recorded.is_none()
                && guarded.anchor.mount_root
                && let Some(parent) = path.parent()
                && let Ok(parent_now) = fs.device_of(&parent).await
                && same_mount(parent_now, now)
            {
                return Err(self.halt(&guarded.anchor, Mismatch::NotMounted));
            }
            // The first check of a rebuilt plan's anchor records it; a
            // concurrent one that got there first is compared against.
            let recorded = *guarded.recorded.lock().unwrap().get_or_insert(now);
            if !same_mount(recorded, now) {
                return Err(self.halt(&guarded.anchor, Mismatch::Moved));
            }
        }
        guarded.verified_at.fetch_max(started, Ordering::SeqCst);
        Ok(())
    }

    fn halt(&self, anchor: &DeviceAnchor, why: Mismatch) -> Box<VfsError> {
        let folder = match anchor.role {
            AnchorRole::Destination => "the destination folder",
            AnchorRole::Source => "the source folder",
        };
        let path = anchor.path.inner().as_str();
        let what = match why {
            Mismatch::Moved => format!(
                "{folder} {path} is no longer on the drive it was on when the job was planned \
                 (the drive may have been unmounted)"
            ),
            Mismatch::Gone => format!(
                "{folder} {path} no longer exists (its drive may have been unmounted, or the \
                 folder moved or deleted)"
            ),
            Mismatch::NotMounted => format!(
                "{folder} {path} was a mounted drive when the job was planned and is no longer \
                 one (is the drive mounted?)"
            ),
        };
        let reason = format!("{what}; the job was stopped and no further step was started");
        let (reason, first) = self.halt_for(reason, anchor.role == AnchorRole::Source);
        self.stopped.store(true, Ordering::Relaxed);
        if first {
            // T-10.2.1 crash point: the guard has just stopped the job; the
            // step that found the mismatch has a durable `Intent`, nothing
            // of its effect, and no `Completion`.
            duet_vfs::failpoint::hit("guard.stopped", 0);
        }
        halted_error(reason)
    }
}

/// The first folder a job writes into that was the root of a mount when the
/// job was planned and is not one now. (Its device number may differ: a
/// drive plugged in again gets a new one.)
pub(crate) async fn unmounted_destination<'a>(
    fs: &dyn FileSystem,
    anchors: &'a [DeviceAnchor],
) -> Option<&'a DeviceAnchor> {
    for anchor in anchors {
        if anchor.role == AnchorRole::Destination
            && anchor.mount_root
            && let Some(parent) = anchor.path.parent()
            && let (Ok(now), Ok(above)) = (
                fs.device_of(&anchor.path).await,
                fs.device_of(&parent).await,
            )
            && now.dev.is_some()
            && same_mount(above, now)
        {
            return Some(anchor);
        }
    }
    None
}

fn halted_error(reason: String) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, reason))
}

/// The paths a step reads, writes or removes.
fn step_paths(step: &Step) -> Vec<&VPath> {
    match step {
        Step::CreateDir { dest, .. } => vec![dest],
        Step::CopyFile { source, dest, .. }
        | Step::Reflink { source, dest, .. }
        | Step::Rename { source, dest, .. }
        | Step::Verify { source, dest, .. } => vec![source, dest],
        Step::Link {
            source,
            dest,
            original,
            ..
        } => [source, dest].into_iter().chain(original).collect(),
        Step::Symlink { link_path, .. } => vec![link_path],
        Step::SetMeta { target, .. } | Step::Remove { target, .. } => vec![target],
        Step::WriteTrashInfo { info_path, .. } => vec![info_path],
        Step::Skip { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use duet_types::UnixPathBuf;
    use duet_vfs::LocalFs;

    use super::*;
    use crate::planner::{CancelToken, plan_copy};
    use crate::{PlanOptions, plan_from_report};

    fn vp(path: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
    }

    fn anchor(path: &Path, dev: Option<u64>, mount_root: bool) -> DeviceAnchor {
        DeviceAnchor {
            path: vp(path),
            role: AnchorRole::Destination,
            dev,
            mount_id: None,
            mount_root,
        }
    }

    fn set_recorded_dev(guard: &DeviceGuard, dev: u64) {
        *guard.anchors[0].recorded.lock().unwrap() = Some(DeviceIdentity {
            dev: Some(dev),
            mount_id: None,
        });
    }

    fn real_dev(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().dev()
    }

    #[test]
    fn a_path_belongs_to_the_nearest_anchor_above_it() {
        let guard = DeviceGuard::new(&[
            anchor(Path::new("/a"), Some(1), false),
            anchor(Path::new("/a/b"), Some(2), false),
            anchor(Path::new("/"), Some(3), false),
        ]);
        let of = |p: &str| guard.anchor_of(&vp(Path::new(p)));
        assert_eq!(of("/a/b/c/d"), Some(1));
        assert_eq!(of("/a/b"), Some(1));
        assert_eq!(of("/a/bb"), Some(0));
        assert_eq!(of("/a"), Some(0));
        assert_eq!(of("/z/y"), Some(2));

        let no_root = DeviceGuard::new(&[anchor(Path::new("/a"), Some(1), false)]);
        assert_eq!(no_root.anchor_of(&vp(Path::new("/z"))), None);
        // Another mount's path of the same spelling is not under it.
        let elsewhere = VPath::new(
            duet_types::MountId::Root {
                scheme: duet_types::Scheme::new("sftp").unwrap(),
                authority: Some(duet_types::Authority::host_only("host")),
            },
            UnixPathBuf::new("/a/x").unwrap(),
        );
        assert_eq!(no_root.anchor_of(&elsewhere), None);
    }

    #[tokio::test]
    async fn a_folder_on_another_device_stops_every_later_check() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let dev = real_dev(tmp.path());
        let guard = DeviceGuard::new(&[
            anchor(tmp.path(), Some(dev ^ 1), false),
            anchor(&other, Some(dev), false),
        ]);
        // An unrelated anchor that matches passes on its own...
        guard
            .check_paths(&LocalFs, &[&vp(&other.join("f"))], Freshness::Now)
            .await
            .unwrap();
        let err = guard
            .check_paths(&LocalFs, &[&vp(&tmp.path().join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(
            err.to_string().contains("is no longer on the drive"),
            "{err}"
        );
        assert!(guard.halted().is_some());
        // ...but not once the job is stopped.
        let again = guard
            .check_paths(&LocalFs, &[&vp(&other.join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert!(again.to_string().contains("is no longer on the drive"));
    }

    /// A `Recent` check may lean on a `stat` made a moment ago, never on
    /// one from before a pause; a `Now` check always looks.
    #[tokio::test]
    async fn only_a_recent_check_reuses_an_earlier_stat_and_never_across_a_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let dev = real_dev(tmp.path());
        let file = vp(&tmp.path().join("f"));
        let changed = || {
            let guard = DeviceGuard::new(&[anchor(tmp.path(), Some(dev), false)]);
            (guard, dev ^ 1)
        };

        let (guard, other) = changed();
        guard
            .check_paths(&LocalFs, &[&file], Freshness::Now)
            .await
            .unwrap();
        // The drive "changes" (its recorded device no longer matches).
        set_recorded_dev(&guard, other);
        guard
            .check_paths(&LocalFs, &[&file], Freshness::Recent)
            .await
            .unwrap();
        let err = guard
            .check_paths(&LocalFs, &[&file], Freshness::Now)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is no longer on the drive"),
            "{err}"
        );

        let (guard, other) = changed();
        guard
            .check_paths(&LocalFs, &[&file], Freshness::Now)
            .await
            .unwrap();
        set_recorded_dev(&guard, other);
        guard.forget_checks();
        assert!(
            guard
                .check_paths(&LocalFs, &[&file], Freshness::Recent)
                .await
                .is_err(),
            "a check made before a pause must not count after it"
        );

        let (guard, other) = changed();
        guard
            .check_paths(&LocalFs, &[&file], Freshness::Now)
            .await
            .unwrap();
        set_recorded_dev(&guard, other);
        std::thread::sleep(RECENT + std::time::Duration::from_millis(20));
        assert!(
            guard
                .check_paths(&LocalFs, &[&file], Freshness::Recent)
                .await
                .is_err(),
            "a stat older than RECENT must not count"
        );
    }

    #[tokio::test]
    async fn a_vanished_folder_stops_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        let guard = DeviceGuard::new(&[anchor(&gone, Some(real_dev(tmp.path())), false)]);
        let err = guard
            .check_paths(&LocalFs, &[&vp(&gone.join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");
    }

    #[tokio::test]
    async fn a_rebuilt_plan_records_the_device_afresh_unless_the_mount_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        // Not a mount root at plan time: whatever device it is on now is
        // the one, and later checks hold it to that.
        let guard = DeviceGuard::new(&[anchor(&dir, None, false)]);
        guard
            .check_paths(&LocalFs, &[&vp(&dir.join("f"))], Freshness::Now)
            .await
            .unwrap();
        assert_eq!(
            guard.anchors[0]
                .recorded
                .lock()
                .unwrap()
                .and_then(|id| id.dev),
            Some(real_dev(&dir))
        );
        guard
            .check_paths(&LocalFs, &[&vp(&dir.join("g"))], Freshness::Now)
            .await
            .unwrap();

        // A mount root at plan time that now shares its parent's device is
        // an empty mount point.
        let guard = DeviceGuard::new(&[anchor(&dir, None, true)]);
        let err = guard
            .check_paths(&LocalFs, &[&vp(&dir.join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is no longer one"), "{err}");
    }

    #[tokio::test]
    async fn a_guard_with_no_anchors_never_looks() {
        let guard = DeviceGuard::new(&[]);
        guard
            .check_paths(&duet_vfs::NullFs, &[&vp(Path::new("/x"))], Freshness::Now)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn plan_copy_anchors_its_folders_and_a_rebuilt_plan_forgets_their_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/a"), b"a").unwrap();
        std::fs::create_dir(&dst).unwrap();
        let plan = plan_copy(
            &LocalFs,
            &[vp(&src)],
            &vp(&dst),
            PlanOptions::default(),
            &CancelToken::new(),
        )
        .await
        .unwrap();
        let id = |p: &Path| futures_util::FutureExt::now_or_never(LocalFs.device_of(&vp(p)));
        let dst_id = id(&dst).unwrap().unwrap();
        let tmp_id = id(tmp.path()).unwrap().unwrap();
        let up_id = id(tmp.path().parent().unwrap()).unwrap().unwrap();
        assert_eq!(
            plan.anchors,
            vec![
                DeviceAnchor {
                    path: vp(&dst),
                    role: AnchorRole::Destination,
                    dev: dst_id.dev,
                    mount_id: dst_id.mount_id,
                    mount_root: false,
                },
                DeviceAnchor {
                    path: vp(tmp.path()),
                    role: AnchorRole::Source,
                    dev: tmp_id.dev,
                    mount_id: tmp_id.mount_id,
                    mount_root: !same_mount(up_id, tmp_id),
                },
            ]
        );
        let report = crate::JobReport {
            files_completed: 0,
            bytes_completed: 0,
            skipped: Vec::new(),
            errors: vec![crate::StepFailure {
                step_index: 0,
                path: None,
                kind: ErrorKind::Fatal,
                message: String::new(),
            }],
            started_at: None,
            finished_at: None,
            renamed: Vec::new(),
            landed: Vec::new(),
            no_destination: false,
            noted: Vec::new(),
            folders: Default::default(),
            remarks: Vec::new(),
            left_open: None,
            was_cancelled: false,
            in_question: Vec::new(),
            in_question_reasons: Vec::new(),
        };
        let rerun = plan_from_report(&plan, &report);
        assert_eq!(rerun.anchors.len(), 2);
        assert!(
            rerun
                .anchors
                .iter()
                .all(|a| a.dev.is_none() && a.mount_id.is_none())
        );
        assert_eq!(rerun.anchors[1].mount_root, plan.anchors[1].mount_root);
    }

    #[test]
    fn large_copies_removals_and_creations_are_checked_now_small_copies_recently() {
        let path = vp(Path::new("/d/f"));
        let copy = |size| Step::CopyFile {
            source: path.clone(),
            dest: path.clone(),
            size,
            conflict: None,
        };
        assert_eq!(freshness_for(&copy(4096)), Freshness::Recent);
        assert_eq!(freshness_for(&copy(LARGE_COPY_BYTES)), Freshness::Now);
        assert_eq!(
            freshness_for(&Step::Remove {
                target: path.clone(),
                mode: crate::RemoveMode::File,
                depends_on: None,
            }),
            Freshness::Now
        );
        assert_eq!(
            freshness_for(&Step::CreateDir {
                dest: path.clone(),
                mode: None
            }),
            Freshness::Now
        );
    }

    /// A rebuilt move's `Remove` has no `depends_on` left, and its own path
    /// is under a source anchor: it must still not run while the
    /// destination is away.
    #[tokio::test]
    async fn every_remove_is_checked_against_every_destination_anchor() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let dev = real_dev(tmp.path());
        let guard = DeviceGuard::new(&[
            anchor(&dst, Some(dev ^ 1), false),
            DeviceAnchor {
                role: AnchorRole::Source,
                ..anchor(&src, Some(dev), false)
            },
        ]);
        let remove = Step::Remove {
            target: vp(&src.join("a")),
            mode: crate::RemoveMode::File,
            depends_on: None,
        };
        let err = guard
            .check_step(&LocalFs, &remove, std::slice::from_ref(&remove))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("the destination folder"), "{err}");
    }

    /// What was copied gets its mode though its source is gone, or on another drive,
    /// and nothing else is done then; but not once the copy's own drive is gone.
    #[tokio::test]
    async fn a_copy_gets_its_mode_without_its_source() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        std::fs::create_dir(&dst).unwrap();
        let dev = real_dev(tmp.path());
        let copy = Step::CopyFile {
            source: vp(&src.join("a")),
            dest: vp(&dst.join("a")),
            size: 1,
            conflict: None,
        };
        let set_meta = Step::SetMeta {
            target: vp(&dst.join("a")),
            patch: Default::default(),
            depends_on: Some(0),
        };
        let steps = [copy, set_meta];
        let guard = |src_dev, dst_dev| {
            DeviceGuard::new(&[
                anchor(&dst, Some(dst_dev), false),
                DeviceAnchor {
                    role: AnchorRole::Source,
                    ..anchor(&src, Some(src_dev), false)
                },
            ])
        };
        let gone = guard(dev, dev);
        gone.check_step(&LocalFs, &steps[1], &steps).await.unwrap();

        std::fs::create_dir(&src).unwrap();
        let moved = guard(dev ^ 1, dev);
        let copied = moved.check_step(&LocalFs, &steps[0], &steps).await;
        assert!(copied.is_err());
        assert!(moved.is_stopped() && moved.halted_only_for_a_source());
        moved.check_step(&LocalFs, &steps[1], &steps).await.unwrap();
        let copied = moved.check_step(&LocalFs, &steps[0], &steps).await;
        assert!(copied.is_err());

        // Both: the reason is the destination's from then on.
        let both = guard(dev ^ 1, dev ^ 1);
        let source = vp(&src.join("a"));
        let paths = [&source];
        let read = both.check_paths(&LocalFs, &paths, Freshness::Now);
        assert!(read.await.is_err());
        for _ in 0..2 {
            let set = both.check_step(&LocalFs, &steps[1], &steps).await;
            let error = set.unwrap_err().to_string();
            assert!(error.contains("the destination folder"), "{error}");
            assert!(!both.halted_only_for_a_source());
        }
        // Nor after a mistake, whatever came before.
        let moved = guard(dev ^ 1, dev);
        let read = moved.check_paths(&LocalFs, &paths, Freshness::Now);
        assert!(read.await.is_err());
        moved.stop("a mistake".to_string());
        assert_eq!(moved.halted().as_deref(), Some("a mistake"));
        let set = moved.check_step(&LocalFs, &steps[1], &steps).await;
        assert!(set.is_err());
    }

    /// A plan of an older Duet, or on a backend without device numbers.
    #[tokio::test]
    async fn a_stopped_job_without_anchors_takes_no_step() {
        let tmp = tempfile::tempdir().unwrap();
        let step = Step::CreateDir {
            dest: vp(&tmp.path().join("new")),
            mode: None,
        };
        let guard = DeviceGuard::new(&[]);
        let check = || guard.check_step(&LocalFs, &step, std::slice::from_ref(&step));
        check().await.unwrap();
        guard.stop("a step panicked".to_string());
        let err = check().await.unwrap_err();
        assert!(err.to_string().contains("a step panicked"), "{err}");
    }

    /// A source's folder that is gone fails that step only; it says nothing
    /// about the destination's drive.
    #[tokio::test]
    async fn a_vanished_source_folder_fails_the_step_without_stopping_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        let guard = DeviceGuard::new(&[DeviceAnchor {
            role: AnchorRole::Source,
            ..anchor(&gone, Some(real_dev(tmp.path())), false)
        }]);
        let err = guard
            .check_paths(&LocalFs, &[&vp(&gone.join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(guard.halted().is_none());
        assert!(!guard.is_stopped());
    }

    /// Two bind mounts of one filesystem share `st_dev`; the mount id tells
    /// them apart.
    #[tokio::test]
    async fn another_mount_of_the_same_device_is_a_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let now = LocalFs.device_of(&vp(tmp.path())).await.unwrap();
        let Some(mount_id) = now.mount_id else {
            // A kernel without mount ids (before 5.8): nothing to compare.
            return;
        };
        let guard = DeviceGuard::new(&[DeviceAnchor {
            mount_id: Some(mount_id ^ 1),
            ..anchor(tmp.path(), now.dev, false)
        }]);
        let err = guard
            .check_paths(&LocalFs, &[&vp(&tmp.path().join("f"))], Freshness::Now)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is no longer on the drive"),
            "{err}"
        );
        assert!(guard.is_stopped());
    }

    #[test]
    fn a_plan_journaled_before_anchors_existed_loads_without_any() {
        let json = r#"{"steps":[],"totals":{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0},"options":{"default_conflict":"Skip","verify":false}}"#;
        let plan: crate::Plan = serde_json::from_str(json).unwrap();
        assert!(plan.anchors.is_empty());
    }
}
