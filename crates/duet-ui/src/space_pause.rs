// SPDX-License-Identifier: MIT
//! The UI half of the queue-wide out-of-space pause (FR-OPS-02, T-5.1.10,
//! design.md §9.3: "pause the whole queue, not just the job").
//!
//! `duet_ops::QueueManager` pauses every active job and holds every
//! queued one when a step hits `ErrorKind::Space`, emits
//! `JobEvent::QueuePausedForSpace`, and waits for
//! `QueueManager::resume_queue`. This module is what the user sees in
//! between:
//!
//! - one persistent warning toast (no autohide, a fixed notification id,
//!   so a second full job replaces it rather than stacking a second one)
//!   that names the filesystem that ran out of space and says how to
//!   resume; clicking it opens the operation manager;
//! - a banner at the top of the operation manager carrying the same
//!   information for as long as the queue stays paused, since a toast can
//!   be dismissed;
//! - the `ops.queue.resume_all` command (`Shift+R` in the operation
//!   manager, or the palette), which calls `resume_queue` and takes both
//!   down.
//!
//! The filesystem's name is its mount point, found by walking up from the
//! path the failing step writes to and comparing `st_dev`. That is
//! filesystem I/O, so [`filesystem_label`] runs on the core Tokio runtime
//! (`Workspace::on_queue_paused_for_space`) and the label comes back
//! through a channel; the UI thread does no I/O.

use std::path::{Path, PathBuf};

use duet_ops::{Job, JobState, Step};
use duet_types::{MountId, VPath};
use duet_widgets::layout::WindowExt as _;
use duet_widgets::toast::Notification;
use gpui::{App, Window};

/// The type whose `TypeId` identifies the one out-of-space toast, so it
/// can be replaced and removed by id (`Notification::id`).
pub(crate) struct SpacePauseNotice;

/// What [`SpacePause::apply_pending`] still has to do to the toast on the
/// next render, the first moment with a live `Window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeChange {
    Show,
    Hide,
}

/// The workspace's record of the queue-wide space pause. Set by
/// `JobEvent::QueuePausedForSpace`, cleared only by the workspace's own
/// `resume_queue` call, which are the only two ways `QueueManager`'s own
/// `space_paused` flag changes.
#[derive(Debug, Default)]
pub(crate) struct SpacePause {
    paused: bool,
    /// Mount points (or, for a non-local destination, its address) that
    /// ran out of space during this pause, in the order they were
    /// resolved, without duplicates.
    filesystems: Vec<String>,
    pending: Option<NoticeChange>,
}

impl SpacePause {
    #[cfg(test)]
    pub(crate) fn is_paused(&self) -> bool {
        self.paused
    }

    /// A job reported `QueuePausedForSpace`. The toast is shown once the
    /// filesystem's name is resolved ([`Self::resolved`]); until then only
    /// the manager's banner (generic wording) reflects the pause.
    pub(crate) fn begin(&mut self) {
        self.paused = true;
    }

    /// The off-thread lookup for one `QueuePausedForSpace` came back.
    /// Ignored if the queue was resumed in the meantime. `None` (the job
    /// or its destination could not be found) still shows the toast,
    /// with generic wording.
    pub(crate) fn resolved(&mut self, filesystem: Option<String>) {
        if !self.paused {
            return;
        }
        if let Some(name) = filesystem
            && !self.filesystems.contains(&name)
        {
            self.filesystems.push(name);
        }
        self.pending = Some(NoticeChange::Show);
    }

    /// The queue was resumed: forget the pause and take the toast down.
    pub(crate) fn clear(&mut self) {
        let was_paused = std::mem::take(&mut self.paused);
        self.filesystems.clear();
        if was_paused {
            self.pending = Some(NoticeChange::Hide);
        }
    }

    /// The toast's text: what happened, where, and how to resume.
    pub(crate) fn notice_text(&self) -> String {
        if self.filesystems.is_empty() {
            "No space left on the destination disk. All operations are paused: free some \
             space, then press Shift+R in the operation manager (Ctrl+O) to resume them."
                .to_string()
        } else {
            format!(
                "No space left on {}. All operations are paused: free some space, then press \
                 Shift+R in the operation manager (Ctrl+O) to resume them.",
                self.filesystems.join(", ")
            )
        }
    }

    /// The operation manager's banner, `None` while the queue is not
    /// paused for space.
    pub(crate) fn banner_text(&self) -> Option<String> {
        if !self.paused {
            return None;
        }
        Some(if self.filesystems.is_empty() {
            "Paused: no space left on the destination disk. Free some space, then press \
             Shift+R to resume the queue."
                .to_string()
        } else {
            format!(
                "Paused: no space left on {}. Free some space, then press Shift+R to resume \
                 the queue.",
                self.filesystems.join(", ")
            )
        })
    }

    /// Shows, replaces or removes the toast. Called from
    /// `Workspace::render`, the first place with a live `Window` after an
    /// event arrived on the queue's (window-less) consumer task.
    pub(crate) fn apply_pending(&mut self, window: &mut Window, cx: &mut App) {
        match self.pending.take() {
            Some(NoticeChange::Show) => {
                let note = Notification::warning(self.notice_text())
                    .id::<SpacePauseNotice>()
                    .autohide(false)
                    .on_click(|_, window, cx| {
                        window
                            .dispatch_action(Box::new(crate::workspace::OpenOperationManager), cx);
                    });
                window.push_notification(note, cx);
            }
            Some(NoticeChange::Hide) => window.remove_notification::<SpacePauseNotice>(cx),
            None => {}
        }
    }
}

/// The path the job writes at the step it is on (or, failing that, at the
/// first step that writes anything) -- the place that ran out of space.
pub(crate) fn probe_path(job: &Job) -> Option<VPath> {
    let current = match job.state {
        JobState::Running { current_step } | JobState::Paused { current_step } => {
            Some(current_step as usize)
        }
        _ => None,
    };
    current
        .and_then(|ix| job.plan.steps.get(ix))
        .and_then(written_path)
        .or_else(|| job.plan.steps.iter().find_map(written_path))
        .cloned()
}

/// The path a step creates or changes. Every variant is matched, so a new
/// `Step` fails to compile here instead of being silently ignored.
fn written_path(step: &Step) -> Option<&VPath> {
    match step {
        Step::CreateDir { dest, .. }
        | Step::CopyFile { dest, .. }
        | Step::Reflink { dest, .. }
        | Step::Rename { dest, .. }
        | Step::Link { dest, .. }
        | Step::Verify { dest, .. } => Some(dest),
        Step::Symlink { link_path, .. } => Some(link_path),
        Step::SetMeta { target, .. } | Step::Remove { target, .. } => Some(target),
        Step::WriteTrashInfo { info_path, .. } => Some(info_path),
        Step::Skip { .. } => None,
    }
}

/// How the notice names the filesystem holding `path`: its mount point
/// for a local path, the address itself otherwise. Does blocking I/O
/// (`stat` up the ancestor chain): call it off the UI thread.
pub(crate) fn filesystem_label(path: &VPath) -> String {
    if path.mount() == &MountId::local() {
        let local = Path::new(path.inner().as_str());
        if let Some(mount) = mount_point_of(local) {
            return mount.display().to_string();
        }
    }
    path.to_string()
}

/// The mount point of the filesystem holding `path`: the highest ancestor
/// of its nearest existing ancestor that is still on the same device.
/// `None` if not even `/` can be read.
fn mount_point_of(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;

    let mut existing = path;
    let dev = loop {
        match std::fs::metadata(existing) {
            Ok(meta) => break meta.dev(),
            Err(_) => existing = existing.parent()?,
        }
    };
    let mut mount = existing;
    while let Some(parent) = mount.parent() {
        match std::fs::metadata(parent) {
            Ok(meta) if meta.dev() == dev => mount = parent,
            _ => break,
        }
    }
    Some(mount.to_path_buf())
}

#[cfg(test)]
mod tests {
    use duet_ops::{JobId, JobKind, Plan, PlanOptions};
    use duet_types::UnixPathBuf;

    use super::*;

    fn local(path: &str) -> VPath {
        VPath::local(UnixPathBuf::new(path).unwrap())
    }

    fn job_with(steps: Vec<Step>, state: JobState) -> Job {
        Job {
            id: JobId(1),
            kind: JobKind::Copy,
            plan: Plan::new(steps, PlanOptions::default()),
            state,
            priority: 0,
        }
    }

    #[test]
    fn probe_path_prefers_the_step_the_job_is_on() {
        let steps = vec![
            Step::CreateDir {
                dest: local("/a"),
                mode: None,
            },
            Step::CopyFile {
                source: local("/src/f"),
                dest: local("/b/f"),
                size: 1,
                conflict: None,
            },
        ];
        let job = job_with(steps, JobState::Paused { current_step: 1 });
        assert_eq!(probe_path(&job), Some(local("/b/f")));
    }

    #[test]
    fn probe_path_falls_back_to_the_first_written_path() {
        let steps = vec![
            Step::Skip {
                path: local("/skipped"),
                reason: "exists".to_string(),
            },
            Step::CreateDir {
                dest: local("/a"),
                mode: None,
            },
        ];
        let job = job_with(steps, JobState::Queued);
        assert_eq!(probe_path(&job), Some(local("/a")));
    }

    #[test]
    fn mount_point_of_a_missing_path_is_found_from_its_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not/yet/there");
        let mount = mount_point_of(&missing).unwrap();
        assert!(
            dir.path().starts_with(&mount),
            "{} must be an ancestor of {}",
            mount.display(),
            dir.path().display()
        );
    }

    #[test]
    fn the_root_directory_is_its_own_mount_point() {
        assert_eq!(mount_point_of(Path::new("/")), Some(PathBuf::from("/")));
    }

    #[test]
    fn the_notice_names_each_full_filesystem_once_and_resume_takes_it_down() {
        let mut pause = SpacePause::default();
        assert_eq!(pause.banner_text(), None);
        pause.begin();
        assert!(pause.banner_text().unwrap().contains("destination disk"));
        pause.resolved(Some("/mnt/a".to_string()));
        pause.resolved(Some("/mnt/a".to_string()));
        pause.resolved(Some("/mnt/b".to_string()));
        assert!(
            pause
                .notice_text()
                .starts_with("No space left on /mnt/a, /mnt/b.")
        );
        assert_eq!(pause.pending, Some(NoticeChange::Show));
        pause.clear();
        assert!(!pause.is_paused());
        assert_eq!(pause.pending, Some(NoticeChange::Hide));
        assert_eq!(pause.banner_text(), None);
    }

    #[test]
    fn a_lookup_that_lands_after_resume_shows_nothing() {
        let mut pause = SpacePause::default();
        pause.begin();
        pause.clear();
        pause.pending = None;
        pause.resolved(Some("/mnt/a".to_string()));
        assert_eq!(pause.pending, None);
        assert!(pause.filesystems.is_empty());
    }
}
