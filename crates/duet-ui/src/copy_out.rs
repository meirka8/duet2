// SPDX-License-Identifier: MIT
//! F5 out of an archive (T-6.1.10): what the copy dialog does besides, for
//! files that are in one. [`crate::copy_move_dialog`] is the dialog.
//!
//! **Which version.** The job reads the archive as the panel showed it, through
//! the panel's own lease ([`Reads::Shown`]), and holds it open from the
//! planning to its end. If the file is another one by then, nothing is copied
//! and the user is told; the next Enter is about the one there is
//! ([`Reads::Now`]).
//!
//! **What is found** while the job is prepared (files that need a password, too
//! little room) is said in the dialog, all at once, and the prepared job waits
//! there ([`Held`]). Enter lets it go on, Alt+P asks for the password. With
//! nothing to say the job is in the queue after one Enter, as ever.
//!
//! Everything `async` here reads files: on the core runtime only.

use duet_ops::{CancelToken, JobKind, Plan, PlanOptions, PlannerError, Step, Target, plan_copy};
use duet_types::{MountId, VPath, VfsError};
use duet_vfs::mount::ArchiveChanged;
use duet_vfs::{FileSystem, MountLease, Vfs};

use crate::archives::{Archives, OpenError, OpenTicket, WithTheWork};
use crate::dialog_job::{NoPlan, NotPrepared, Prepared};
use crate::file_table::write_byte_count;
use crate::location::shown_path;

/// The archive the files of a copy dialog are in.
pub(crate) struct ArchiveSource {
    /// `None` only while this is dropped.
    lease: Option<MountLease>,
    runtime: tokio::runtime::Handle,
    /// A branch view that is not complete yet.
    pub(crate) still_listing: bool,
    /// The only file, as the panel names it: a path in a branch view.
    pub(crate) only: Option<String>,
}

impl ArchiveSource {
    pub(crate) fn new(
        lease: MountLease,
        runtime: tokio::runtime::Handle,
        still_listing: bool,
        only: Option<String>,
    ) -> Self {
        Self {
            lease: Some(lease),
            runtime,
            still_listing,
            only,
        }
    }

    fn lease(&self) -> &MountLease {
        self.lease.as_ref().expect("until it is dropped")
    }

    /// The (outermost) archive's file on disk.
    pub(crate) fn file(&self) -> Option<std::path::PathBuf> {
        crate::location::container_on_disk(&crate::archives::root_of(self.lease().id().clone()))
    }

    /// The archive as the panel shows it.
    pub(crate) fn shown(&self) -> Reads {
        Reads::Shown(self.lease().clone())
    }

    /// The archive as it is now.
    pub(crate) fn now(&self) -> Reads {
        Reads::Now(self.lease().id().clone(), OpenTicket::default())
    }
}

impl Drop for ArchiveSource {
    /// It may be the last one, which closes files.
    fn drop(&mut self) {
        let lease = self.lease.take();
        self.runtime.spawn_blocking(move || drop(lease));
    }
}

/// Which version of the archive a job reads.
#[allow(clippy::large_enum_variant)] // one per Enter
pub(crate) enum Reads {
    Shown(MountLease),
    Now(MountId, OpenTicket),
    /// The one an earlier Enter was about.
    Pinned(Vfs),
}

impl Reads {
    /// `archives`, with this version held open.
    async fn pin(self, archives: &Archives) -> Result<Vfs, NotPrepared> {
        match self {
            Reads::Shown(lease) => archives.vfs().pinned([lease]).await.map_err(not_opened),
            // (Looks at the files again: one that was replaced since is told of
            // now, and not by each file of the job.)
            Reads::Pinned(vfs) => archives
                .vfs()
                .pinned(vfs.pins().iter().cloned())
                .await
                .map_err(not_opened),
            Reads::Now(mount, ticket) => {
                let _given_up = WithTheWork(ticket.clone());
                let pinned = archives.pin(&mount, &ticket).await;
                pinned.map_err(|e| match e {
                    OpenError::Failed(e) if ArchiveChanged::of(&e).is_some() => changed(),
                    e => {
                        let archive = mount.parent().cloned();
                        let archive = archive.map(|at| shown_path(&at)).unwrap_or_default();
                        let why = e.message(&archive).unwrap_or_default();
                        NotPrepared::new(format!("{why} Nothing was copied."))
                    }
                })
            }
        }
    }
}

/// A job that is ready but for what the user was told.
pub(crate) struct Held {
    pub(crate) prepared: Prepared,
    /// What it reads through.
    pub(crate) vfs: Vfs,
    /// The first file whose password is not known, and the archive it is in.
    pub(crate) locked: Option<(VPath, MountLease)>,
    /// All of them are such: without a password nothing would be copied.
    pub(crate) nothing_else: bool,
}

/// What the dialog has to know of what it says.
#[allow(clippy::large_enum_variant)] // one per Enter
pub(crate) enum Found {
    /// The archive is not the one that was shown.
    ArchiveChanged,
    Held(Held),
}

fn changed() -> NotPrepared {
    let mut why = NotPrepared::new(ARCHIVE_CHANGED.to_string());
    why.found = Some(Box::new(Found::ArchiveChanged));
    why
}

pub(crate) const ARCHIVE_CHANGED: &str = "The archive was changed since the panel showed it. Nothing was copied. Press Enter to copy \
     what is in it now, Esc to cancel.";

/// The folder typed is in an archive.
pub(crate) fn into_an_archive(kind: JobKind) -> NotPrepared {
    let why = match kind {
        JobKind::Move => {
            "That folder is in an archive. Adding files to archives isn\u{2019}t available yet. \
             Nothing was moved. Choose another folder."
        }
        _ => {
            "That folder is in an archive. Adding files to archives isn\u{2019}t available yet. \
             Nothing was copied. Choose another folder."
        }
    };
    NotPrepared::new(why.to_string())
}

fn not_opened(e: Box<VfsError>) -> NotPrepared {
    if ArchiveChanged::of(&e).is_some() {
        return changed();
    }
    NoPlan::of(JobKind::Copy, &PlannerError::Vfs(e)).into()
}

/// What a copy out of an archive is made from.
pub(crate) struct CopyOut<'a> {
    pub(crate) archives: Archives,
    pub(crate) reads: Reads,
    pub(crate) sources: Vec<VPath>,
    pub(crate) dest: Target<'a>,
    /// Where `dest` is.
    pub(crate) folder: &'a VPath,
    pub(crate) options: PlanOptions,
    /// The folder the other panel shows ([`NoPlan::of_typed`]).
    pub(crate) starts_in: Option<VPath>,
}

impl CopyOut<'_> {
    /// Plans the copy; `prepare` makes the rest of the job. Fails with
    /// [`NotPrepared::found`] if there is something to tell first.
    pub(crate) async fn prepare(
        self,
        cancel: &CancelToken,
        prepare: impl FnOnce(Plan, Vfs) -> Prepared,
    ) -> Result<Prepared, NotPrepared> {
        let vfs = self.reads.pin(&self.archives).await?;
        let plan = plan_copy(&vfs, &self.sources, self.dest, self.options, cancel).await;
        let plan = match plan {
            Ok(plan) => plan,
            Err(PlannerError::Vfs(e)) if ArchiveChanged::of(&e).is_some() => return Err(changed()),
            Err(e) => {
                return Err(match is_in_an_archive(&self.archives, self.folder).await {
                    true => into_an_archive(JobKind::Copy),
                    false => NoPlan::of_typed(JobKind::Copy, &e, self.starts_in.as_ref()).into(),
                });
            }
        };
        let plan = plan.with_containers(vfs.pins().iter().filter_map(MountLease::container));

        let found = Findings {
            locked: plan.password_protected(),
            copied: plan.steps.iter().filter(|step| makes_a_file(step)).count(),
            needed: plan.totals.bytes,
            free: free_at(&vfs, self.folder).await,
        };
        let message = found.message();
        let nothing_else = found.nothing_else();
        let locked = plan.password_protected_files().next().and_then(|file| {
            let mut pins = vfs.pins().iter();
            let archive = pins.find(|lease| lease.id() == file.mount())?;
            Some((file.clone(), archive.clone()))
        });
        let prepared = prepare(plan, vfs.clone());
        let Some(message) = message else {
            return Ok(prepared);
        };
        let mut why = NotPrepared::new(message);
        why.found = Some(Box::new(Found::Held(Held {
            prepared,
            vfs,
            locked,
            nothing_else,
        })));
        Err(why)
    }
}

/// The user was told what there is to tell of `held`: it goes on, if its
/// archive is still the one it was planned for.
pub(crate) async fn go_on(archives: &Archives, held: Held) -> Result<Prepared, NotPrepared> {
    Reads::Pinned(held.vfs).pin(archives).await?;
    Ok(held.prepared)
}

fn byte_count(bytes: u64) -> String {
    let mut text = String::new();
    write_byte_count(&mut text, bytes);
    text
}

pub(crate) fn makes_a_file(step: &Step) -> bool {
    matches!(
        step,
        Step::CopyFile { .. } | Step::Reflink { .. } | Step::Link { .. } | Step::Symlink { .. }
    )
}

/// How much fits where `folder` is or will be. `None` if it cannot be told: some
/// remote drives say 0.
async fn free_at(fs: &dyn FileSystem, folder: &VPath) -> Option<u64> {
    #[cfg(test)]
    if let Some(free) = room::get() {
        return Some(free).filter(|free| *free > 0);
    }
    let mut at = Some(folder.clone());
    while let Some(folder) = at {
        if let Ok(volume) = fs.volume_stats(&folder).await {
            return Some(volume.available_bytes).filter(|free| *free > 0);
        }
        at = folder.parent();
    }
    None
}

/// Whether `folder`, a path on disk where no folder can be, goes on inside an
/// archive. (The path of an archive itself does not: that is a file to replace.)
pub(crate) async fn is_in_an_archive(archives: &Archives, folder: &VPath) -> bool {
    let mut at = Some(folder.clone());
    while let Some(place) = at {
        match archives.vfs().stat(&place, true).await {
            Ok(meta) if meta.is_dir() => return false,
            Ok(_) => return place != *folder && archives.is_archive(&place).await,
            Err(_) => at = place.parent(),
        }
    }
    false
}

/// What there is to say of a planned copy.
#[derive(Debug, Clone, Copy)]
struct Findings {
    /// Files left out for want of a password.
    locked: usize,
    /// The others.
    copied: usize,
    needed: u64,
    free: Option<u64>,
}

impl Findings {
    fn nothing_else(self) -> bool {
        self.locked > 0 && self.copied == 0
    }

    /// Whole messages, one per line (T-9.1.14): what was found, and then what
    /// the keys do.
    fn message(self) -> Option<String> {
        if self.nothing_else() {
            return Some(match self.locked {
                1 => "The file is password-protected. Nothing was copied.\nPress Enter to enter \
                      the password, Esc to cancel."
                    .to_string(),
                n => format!(
                    "All {n} files are password-protected. Nothing was copied.\nPress Enter to \
                     enter the password, Esc to cancel."
                ),
            });
        }
        let locked = match self.locked {
            0 => None,
            1 => Some("1 file is password-protected and won\u{2019}t be copied.".to_string()),
            n => Some(format!(
                "{n} files are password-protected and won\u{2019}t be copied."
            )),
        };
        let room = self.free.filter(|free| *free < self.needed).map(|free| {
            format!(
                "This needs {}, but only {} is free there.",
                byte_count(self.needed),
                byte_count(free)
            )
        });
        let keys = match (&locked, &room) {
            (None, None) => return None,
            (Some(_), None) => {
                "Press Enter to copy the others, Alt+P to enter the password, Esc to cancel."
            }
            (None, Some(_)) => "Press Enter to copy anyway, Esc to cancel.",
            (Some(_), Some(_)) => {
                "Press Enter to copy the others anyway, Alt+P to enter the password, Esc to cancel."
            }
        };
        let lines = locked.into_iter().chain(room).chain([keys.to_string()]);
        Some(lines.collect::<Vec<_>>().join("\n"))
    }
}

/// How much room a test says there is.
#[cfg(test)]
pub(crate) mod room {
    use std::sync::Mutex;

    static FREE: Mutex<Option<u64>> = Mutex::new(None);

    pub(crate) fn set(free: Option<u64>) {
        *FREE.lock().unwrap() = free;
    }

    pub(super) fn get() -> Option<u64> {
        *FREE.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(locked: usize, copied: usize, needed: u64, free: Option<u64>) -> Option<String> {
        let found = Findings {
            locked,
            copied,
            needed,
            free,
        };
        found.message()
    }

    #[test]
    fn what_is_found_is_said_at_once() {
        assert_eq!(said(0, 3, 10, Some(10)), None);
        assert_eq!(said(0, 3, 10, None), None, "nobody knows");
        assert_eq!(said(0, 0, 0, Some(0)), None);
        assert_eq!(
            said(0, 3, 4_509_715_661, Some(1_181_116_007)).unwrap(),
            "This needs 4.2 GB, but only 1.1 GB is free there.\nPress Enter to copy anyway, Esc to \
             cancel."
        );
        assert_eq!(
            said(3, 1, 0, None).unwrap(),
            "3 files are password-protected and won\u{2019}t be copied.\nPress Enter to copy the \
             others, Alt+P to enter the password, Esc to cancel."
        );
        let both = said(1, 1, 2, Some(1)).unwrap();
        assert_eq!(both.lines().count(), 3, "{both}");
        assert!(both.starts_with("1 file is password-protected"), "{both}");
        assert!(both.contains("copy the others anyway"), "{both}");
    }

    /// There is nothing Enter could go on with: it asks for the password.
    #[test]
    fn nothing_but_locked_files_wants_the_password() {
        for (locked, begins) in [(1, "The file is"), (3, "All 3 files are")] {
            let said = said(locked, 0, 5, Some(1)).unwrap();
            assert!(said.starts_with(begins), "{said}");
            assert!(said.contains("Press Enter to enter the password"), "{said}");
        }
    }
}
