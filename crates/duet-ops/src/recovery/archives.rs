// SPDX-License-Identifier: MIT
//! Going on with a copy out of an archive (T-6.1.10): only out of the very one it
//! was planned for ([`Plan::containers`]). Files of two versions side by side
//! would look like one copy.

use std::collections::HashMap;

use duet_types::{
    ContainerMatch, ContainerStamp, ErrorKind, MetaPatch, MountId, Timestamp, UnixPathBuf, VPath,
    VfsError,
};
use duet_vfs::FileSystem;
use duet_vfs::mount::{ArchiveChanged, MountOptions, Vfs, container_stamp};

use super::ResumeError;
use crate::journal::{Interrupted, RecoveryReport};
use crate::plan::Plan;
use crate::step::Step;

type Checked<T> = std::result::Result<T, ResumeError>;

impl Interrupted {
    /// `vfs` with the archives held open that the rest of this job reads from, for
    /// [`Self::prepare_resume`], for running what that says, and, if they cannot
    /// be ([`ResumeError::Archive`]), not for a discard, which reads from none.
    ///
    /// `options`: what may be asked for a password, for an archive that cannot be
    /// listed without. Members that need one that is not known are left out by
    /// `prepare_resume`, which asks nobody; if [`Plan::password_protected`] counts
    /// some, the caller can ask, and prepare again.
    ///
    /// # Errors
    /// [`ResumeError::Archive`] and [`ResumeError::Unopened`]. Nothing was touched.
    pub async fn pin(&self, vfs: &Vfs, options: MountOptions) -> Checked<Vfs> {
        let report = self.report();
        let open = open_steps(report);
        let (pinned, _) = pin(vfs, &report.plan, &open, options).await?;
        Ok(pinned)
    }
}

/// [`Interrupted::pin`] for `plan`, which runs again what a job that ended did not
/// do ([`crate::plan_from_report`]): it is told of the archives as they are now.
///
/// # Errors
/// As there.
pub async fn pin_archives(vfs: &Vfs, plan: &mut Plan, options: MountOptions) -> Checked<Vfs> {
    let all: Vec<u32> = (0..plan.steps.len() as u32).collect();
    let (pinned, containers) = pin(vfs, plan, &all, options).await?;
    plan.containers = containers;
    Ok(pinned)
}

async fn pin(
    vfs: &Vfs,
    plan: &Plan,
    open: &[u32],
    options: MountOptions,
) -> Checked<(Vfs, Vec<ContainerStamp>)> {
    let read = Read::of(plan, open);
    // Only to spare the work: nothing is unpacked, and no password asked for, for an
    // archive that is another one. Without this `unchanged`, below, refuses it all the
    // same, on the version that is held open; so no test fails if this is left out.
    for archive in read.keys() {
        look(vfs, plan, archive).await?;
    }
    let mut mounts: Vec<&MountId> = Vec::new();
    for source in read.values().flatten().map(|read| read.source) {
        if !mounts.contains(&source.mount()) {
            mounts.push(source.mount());
        }
    }
    let pinned = match vfs.pin(mounts, "job", options).await {
        Ok(pinned) => pinned,
        Err(error) => {
            for archive in read.keys() {
                look(vfs, plan, archive).await?;
            }
            // The one that could not be opened, which can be within another.
            let at = error.path().map(|path| match path.mount().parent() {
                Some(archive) if path.inner().is_root() => archive,
                _ => path,
            });
            let archive = at.or(read.keys().next().copied()).cloned();
            let archive = archive.unwrap_or_else(|| VPath::local(UnixPathBuf::root()));
            return Err(unreadable(archive, error));
        }
    };
    let containers = unchanged(&pinned, plan, open).await?;
    Ok((pinned, containers))
}

/// The steps of the job that did not succeed, as far as anybody knows.
pub(super) fn open_steps(report: &RecoveryReport) -> Vec<u32> {
    let mut open: Vec<u32> = [
        &report.incomplete_steps,
        &report.not_started_steps,
        &report.unsuccessful_steps,
    ]
    .into_iter()
    .flatten()
    .copied()
    .collect();
    open.sort_unstable();
    open
}

/// A file a step reads out of an archive, and what the plan knows of it.
struct Read<'a> {
    source: &'a VPath,
    size: Option<u64>,
    modified: Option<Timestamp>,
}

impl<'a> Read<'a> {
    /// What the `open` steps of `plan` read, by the archive on the disk.
    fn of(plan: &'a Plan, open: &[u32]) -> HashMap<&'a VPath, Vec<Read<'a>>> {
        let mut read: HashMap<&VPath, Vec<Read>> = HashMap::new();
        let mut at: HashMap<u32, (&VPath, usize)> = HashMap::new();
        for &index in open {
            let Some(step) = plan.steps.get(index as usize) else {
                continue;
            };
            let Some((source, archive)) = step.reads().and_then(|s| Some((s, outermost(s)?)))
            else {
                continue;
            };
            let files = read.entry(archive).or_default();
            at.insert(index, (archive, files.len()));
            files.push(Read {
                source,
                size: match step {
                    Step::CopyFile { size, .. } | Step::Reflink { size, .. } => Some(*size),
                    _ => None,
                },
                modified: None,
            });
        }
        if read.is_empty() {
            return read;
        }
        for step in &plan.steps {
            if let Step::SetMeta {
                patch: MetaPatch { modified, .. },
                depends_on: Some(copy),
                ..
            } = step
                && let Some((archive, i)) = at.get(copy)
                && let Some(files) = read.get_mut(archive)
            {
                files[*i].modified = *modified;
            }
        }
        read
    }
}

/// The file on the disk that `path` is in; `None` if it is in no archive.
fn outermost(path: &VPath) -> Option<&VPath> {
    let mut container = path.mount().parent()?;
    while let Some(around) = container.mount().parent() {
        container = around;
    }
    Some(container)
}

/// Whether what the `open` steps of `plan` have to read is what was planned: the
/// archives, and, where they do not say so by themselves
/// ([`ContainerMatch::Perhaps`]), the size and time of each file. Answers with
/// [`Plan::containers`] as they are now. No I/O if nothing is read from an archive.
///
/// `fs` has to hold them open ([`Interrupted::pin`]): it then reads what was
/// looked at here, or fails.
pub(super) async fn unchanged(
    fs: &dyn FileSystem,
    plan: &Plan,
    open: &[u32],
) -> Checked<Vec<ContainerStamp>> {
    let mut containers = plan.containers.clone();
    for (archive, files) in Read::of(plan, open) {
        let (now, is_certain) = look(fs, plan, archive).await?;
        // At least one: that says whether `fs` can read it at all.
        let files = &files[..if is_certain { 1 } else { files.len() }];
        for file in files {
            let there = match fs.stat(file.source, false).await {
                Ok(there) => there,
                Err(e) if e.kind() == ErrorKind::NotFound => return Err(another(archive)),
                Err(e) => return Err(unreadable(archive.clone(), e)),
            };
            let size = file.size.unwrap_or(there.size);
            let modified = file.modified.or(there.modified);
            if (size, modified) != (there.size, there.modified) {
                return Err(another(archive));
            }
        }
        for was in containers.iter_mut().filter(|was| was.path == *archive) {
            *was = now.clone();
        }
    }
    Ok(containers)
}

/// `archive` as it is now, and whether it is certainly the one of `plan`.
async fn look(
    fs: &dyn FileSystem,
    plan: &Plan,
    archive: &VPath,
) -> Checked<(ContainerStamp, bool)> {
    let now = match container_stamp(fs, archive).await {
        Ok(now) => now,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(ResumeError::Archive {
                archive: archive.clone(),
                gone: true,
            });
        }
        Err(e) => return Err(unreadable(archive.clone(), e)),
    };
    let numbers_are_lent = fs.numbers_are_lent(archive).await;
    let mut was = plan.containers.iter().filter(|was| was.path == *archive);
    // (Without one nothing says that it is the same.)
    let found = was
        .next()
        .map_or(ContainerMatch::Different, |was| match numbers_are_lent {
            true => was.compare_unnumbered(&now),
            false => was.compare(&now),
        });
    match found {
        ContainerMatch::Same => Ok((now, true)),
        ContainerMatch::Perhaps => Ok((now, false)),
        ContainerMatch::Different => Err(another(archive)),
    }
}

fn another(archive: &VPath) -> ResumeError {
    ResumeError::Archive {
        archive: archive.clone(),
        gone: false,
    }
}

fn unreadable(archive: VPath, error: Box<VfsError>) -> ResumeError {
    match ArchiveChanged::of(&error) {
        Some(changed) => another(&changed.container),
        None => ResumeError::Unopened { archive, error },
    }
}
