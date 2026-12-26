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
//! - a banner at the top of the operation manager, for as long as the queue
//!   stays paused, that names the filesystem that ran out of space and says
//!   how to resume;
//! - while the manager is closed, one persistent warning toast in its place
//!   (no autohide, a fixed notification id, so a second full job replaces it
//!   rather than stacking a second one) with the same information; clicking
//!   it opens the manager. The two are never shown together;
//! - the `ops.queue.resume_all` command (`Shift+R` in the operation
//!   manager, or the palette), which calls `resume_queue` and takes both
//!   down.
//!
//! The toast appears at once with generic wording ("the destination
//! disk"), so a slow lookup never hides it, and is replaced in place when
//! the filesystem's name comes back. The name is the mount point of the
//! path the failing operation reported (`QueuePausedForSpace::path`),
//! found by walking up from it and comparing `st_dev`. That is filesystem
//! I/O, so [`full_drive`] runs on the core Tokio runtime
//! (`Workspace::on_queue_paused_for_space`) and the label comes back
//! through a channel; the UI thread does no I/O. A lookup carries the
//! pause's generation, so one that lands after the queue was resumed (or
//! in a later pause) is dropped.
//!
//! A drive can say that it is full and show free space all the same (a quota,
//! FAT's top folder); then the notice says that too, because freeing space may
//! not be what helps (`QueuePausedForSpace::shows_free`).
//!
//! An ext4 drive whose lists of what is used are damaged says the same; where the
//! kernel has counted errors on it, the notice says that instead
//! ([`duet_vfs::local::is_damaged`]).
//!
//! Limitation: `st_dev` changes at every btrfs subvolume (and is shared by
//! a bind mount and its source), so on btrfs the name is the subvolume's
//! root, which may sit below the mount point.

use std::path::{Path, PathBuf};

use duet_ops::Mend;
use duet_types::VPath;
use duet_widgets::layout::WindowExt as _;
use duet_widgets::toast;
use gpui::{App, Window};

use crate::file_table::write_byte_count;

/// The type whose `TypeId` identifies the one out-of-space toast, so it
/// can be replaced and removed by id (`Notification::id`).
pub(crate) struct SpacePauseNotice;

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
    /// Those of them that show enough free space all the same, and how much.
    showing_room: Vec<(String, u64)>,
    /// Those of them that are damaged.
    damaged: Vec<(String, Mend)>,
    /// The toast does not say what it should (or is not shown yet).
    outdated: bool,
    /// The toast was put up and not taken down since.
    shown: bool,
    /// Bumped by every [`Self::clear`]; a lookup started in an earlier
    /// pause carries an older value and is ignored.
    generation: u64,
}

impl SpacePause {
    #[cfg(test)]
    pub(crate) fn is_paused(&self) -> bool {
        self.paused
    }

    /// A job reported `QueuePausedForSpace`. The first report of a pause
    /// shows the toast at once, with generic wording; [`Self::resolved`]
    /// replaces it when the filesystem's name is known. Returns the
    /// generation to hand back to [`Self::resolved`].
    pub(crate) fn begin(&mut self) -> u64 {
        if !self.paused {
            self.paused = true;
            self.outdated = true;
        }
        self.generation
    }

    /// The off-thread lookup started by [`Self::begin`] came back. Ignored
    /// if the queue was resumed since (`generation` is stale). `None` (no
    /// path was reported) keeps the generic wording. `shows_free`: as the
    /// event has it.
    pub(crate) fn resolved(
        &mut self,
        generation: u64,
        drive: Option<FullDrive>,
        shows_free: Option<u64>,
    ) {
        if !self.paused || generation != self.generation {
            return;
        }
        let Some(FullDrive { name, mend }) = drive else {
            return;
        };
        if mend.is_damaged && !self.is_damaged(&name) {
            self.damaged.push((name.clone(), mend));
            self.outdated = true;
        }
        if let Some(bytes) = shows_free
            && !self.showing_room.iter().any(|(known, _)| *known == name)
        {
            self.showing_room.push((name.clone(), bytes));
            self.outdated = true;
        }
        if !self.filesystems.contains(&name) {
            self.filesystems.push(name);
            self.outdated = true;
        }
    }

    fn is_damaged(&self, name: &str) -> bool {
        self.damaged.iter().any(|(damaged, _)| damaged == name)
    }

    /// After a restart there is no queue to resume, but the jobs are offered.
    fn needs_restart(&self) -> bool {
        self.damaged.iter().any(|(_, mend)| mend.is_system)
    }

    /// What the user does before Shift+R, and after.
    fn what_first(&self) -> (&'static str, &'static str) {
        let sound = self.filesystems.iter().any(|name| !self.is_damaged(name));
        let unmounted = self.damaged.iter().any(|(_, mend)| !mend.is_system);
        match (sound || self.filesystems.is_empty(), unmounted) {
            (true, _) => ("free some space, then ", ""),
            // (Freeing space would not help.)
            (false, true) => ("", " afterwards"),
            (false, false) => ("", ""),
        }
    }

    /// What to add to the names: for each drive that is damaged or has room.
    fn room_text(&self) -> String {
        let damaged = self.damaged.iter().map(|(name, mend)| {
            let which = match &self.filesystems[..] {
                [_] => "The drive",
                _ => name,
            };
            let check = match (mend.is_system, mend.is_mounted_twice) {
                (true, _) => RESTART,
                (false, true) => "Unmount it everywhere it is mounted and check it with fsck.",
                (false, false) => "Unmount it and check it with fsck.",
            };
            format!(" {which} is damaged and may only seem full. {check}")
        });
        let is_sound = |(name, _): &&(String, u64)| !self.is_damaged(name);
        let room = self.showing_room.iter().filter(is_sound).map(|(name, bytes)| {
            let mut free = String::new();
            write_byte_count(&mut free, *bytes);
            format!(
                " {name} shows {free} free all the same: there may be a quota, or a folder there \
                 may take no more entries."
            )
        });
        damaged.chain(room).collect()
    }

    /// The queue was resumed: forget the pause and take the toast down.
    pub(crate) fn clear(&mut self) {
        self.paused = false;
        self.filesystems.clear();
        self.showing_room.clear();
        self.damaged.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// The toast's text: what happened, where, and how to resume.
    pub(crate) fn notice_text(&self) -> String {
        if self.filesystems.is_empty() {
            "No space left on the destination disk. All operations are paused: free some \
             space, then press Shift+R in the operation manager (Ctrl+O) to resume them."
                .to_string()
        } else if self.needs_restart() {
            let (full, room) = (self.filesystems.join(", "), self.room_text());
            format!("No space left on {full}.{room} All operations are paused.")
        } else {
            let (first, then) = self.what_first();
            format!(
                "No space left on {}.{} All operations are paused: {first}press Shift+R in the \
                 operation manager (Ctrl+O){then} to resume them.",
                self.filesystems.join(", "),
                self.room_text()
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
        } else if self.needs_restart() {
            let (full, room) = (self.filesystems.join(", "), self.room_text());
            format!("Paused: no space left on {full}.{room}")
        } else {
            let (first, then) = match self.what_first() {
                ("", then) => ("Press", then),
                (_, then) => ("Free some space, then press", then),
            };
            format!(
                "Paused: no space left on {}.{} {first} Shift+R{then} to resume the queue.",
                self.filesystems.join(", "),
                self.room_text()
            )
        })
    }

    /// Shows, replaces or removes the toast: `Some(true)` to show it now,
    /// `Some(false)` to take it down.
    fn notice_change(&mut self, manager_open: bool) -> Option<bool> {
        let wanted = self.paused && !manager_open;
        if wanted && (self.outdated || !self.shown) {
            (self.shown, self.outdated) = (true, false);
            return Some(true);
        }
        if !wanted && std::mem::take(&mut self.shown) {
            return Some(false);
        }
        None
    }

    /// Brings the toast in line with the pause; the operation manager, when
    /// open, says the same in its banner. Called from `Workspace::render`,
    /// the first place with a live `Window` after an event arrived on the
    /// queue's (window-less) consumer task.
    pub(crate) fn sync_notice(&mut self, manager_open: bool, window: &mut Window, cx: &mut App) {
        match self.notice_change(manager_open) {
            Some(true) => {
                let note = toast::warning(self.notice_text())
                    .id::<SpacePauseNotice>()
                    .autohide(false)
                    .on_click(|_, window, cx| {
                        window
                            .dispatch_action(Box::new(crate::workspace::OpenOperationManager), cx);
                    });
                window.push_notification(note, cx);
            }
            Some(false) => window.remove_notification::<SpacePauseNotice>(cx),
            None => {}
        }
    }
}

/// (A drive whose sixth field in fstab is 0 is not checked.)
const RESTART: &str = "Restart the computer, which usually checks it while starting. Duet offers \
                       the unfinished jobs again when you open it.";

/// What the notice says of a drive that is full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FullDrive {
    /// Its mount point for a local path, the address itself otherwise.
    pub(crate) name: String,
    mend: Mend,
}

/// The one that holds `path`. Does blocking I/O (`stat` up the ancestor
/// chain, `/sys`): call it off the UI thread.
pub(crate) fn full_drive(path: &VPath) -> FullDrive {
    if let Ok(local) = duet_vfs::local::local_path(path)
        && let Some(mount) = mount_point_of(&local)
    {
        return FullDrive {
            name: mount.display().to_string(),
            mend: Mend::of_folder(&mount),
        };
    }
    FullDrive {
        name: path.to_string(),
        mend: Mend::default(),
    }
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
    // Above the folder itself, not above a link to it.
    let existing = existing.canonicalize().ok()?;
    let mut mount = existing.as_path();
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
    use duet_types::UnixPathBuf;

    use super::*;

    fn sound(name: &str) -> Option<FullDrive> {
        Some(FullDrive {
            name: name.to_string(),
            mend: Mend::default(),
        })
    }

    #[test]
    fn a_damaged_drive_is_to_be_checked() {
        let mut pause = SpacePause::default();
        let generation = pause.begin();
        pause.resolved(generation, sound("/mnt/a"), Some(40 << 20));
        assert_eq!(pause.notice_change(false), Some(true));
        let damaged = FullDrive {
            name: "/mnt/a".to_string(),
            mend: Mend {
                is_damaged: true,
                ..Mend::default()
            },
        };
        pause.resolved(generation, Some(damaged), Some(40 << 20));
        assert_eq!(pause.notice_change(false), Some(true));
        let check = "is damaged and may only seem full. Unmount it and check it with fsck.";
        for text in [pause.notice_text(), pause.banner_text().unwrap()] {
            assert!(
                text.contains(&format!("on /mnt/a. The drive {check}")),
                "{text}"
            );
            assert!(!text.contains("quota"), "{text}");
            assert!(!text.to_lowercase().contains("free some"), "{text}");
            assert!(text.contains(" afterwards to resume"), "{text}");
        }
        pause.resolved(generation, sound("/mnt/b"), None);
        assert!(pause.notice_text().contains("free some space"));
        assert!(pause.banner_text().unwrap().contains("Free some space"));
        assert!(
            pause
                .notice_text()
                .contains(&format!("/mnt/b. /mnt/a {check}"))
        );
        pause.clear();
        pause.begin();
        assert!(!pause.notice_text().contains("damaged"));
    }

    /// Nobody can unmount it.
    #[test]
    fn the_drive_of_the_system_is_to_be_checked_when_it_starts() {
        let mut pause = SpacePause::default();
        let generation = pause.begin();
        let system = FullDrive {
            name: "/".to_string(),
            mend: Mend {
                is_damaged: true,
                is_system: true,
                is_mounted_twice: true,
            },
        };
        pause.resolved(generation, Some(system), None);
        assert_eq!(
            pause.banner_text().unwrap(),
            "Paused: no space left on /. The drive is damaged and may only seem full. Restart \
             the computer, which usually checks it while starting. Duet offers the unfinished \
             jobs again when you open it."
        );
        let text = pause.notice_text();
        assert!(
            !text.contains("nmount") && !text.contains("Shift+R"),
            "{text}"
        );
    }

    #[test]
    fn a_non_local_path_is_named_by_its_address() {
        let path = VPath::new(
            duet_types::MountId::Root {
                scheme: duet_types::Scheme::new("sftp").unwrap(),
                authority: Some(duet_types::Authority::host_only("host")),
            },
            UnixPathBuf::new("/srv/f").unwrap(),
        );
        assert_eq!(full_drive(&path), sound(&path.to_string()).unwrap());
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
    fn mount_point_of_a_linked_folder_is_that_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/proc/self", &link).unwrap();
        let mount = mount_point_of(&link.join("missing"));
        assert_eq!(mount, Some(PathBuf::from("/proc")));
    }

    #[test]
    fn the_root_directory_is_its_own_mount_point() {
        assert_eq!(mount_point_of(Path::new("/")), Some(PathBuf::from("/")));
    }

    #[test]
    fn the_notice_names_each_full_filesystem_once_and_resume_takes_it_down() {
        let mut pause = SpacePause::default();
        assert_eq!(pause.banner_text(), None);
        let generation = pause.begin();
        assert!(pause.banner_text().unwrap().contains("destination disk"));
        // The generic toast shows before any lookup returns.
        assert_eq!(pause.notice_change(false), Some(true));
        assert_eq!(pause.begin(), generation);
        // A second report does not show it again.
        assert_eq!(pause.notice_change(false), None);
        pause.resolved(generation, sound("/mnt/a"), None);
        pause.resolved(generation, sound("/mnt/a"), None);
        pause.resolved(generation, sound("/mnt/b"), None);
        assert!(
            pause
                .notice_text()
                .starts_with("No space left on /mnt/a, /mnt/b.")
        );
        assert_eq!(pause.notice_change(false), Some(true));
        // The manager's banner says it: never both.
        assert_eq!(pause.notice_change(true), Some(false));
        assert_eq!(pause.notice_change(true), None);
        assert_eq!(pause.notice_change(false), Some(true));
        pause.clear();
        assert!(!pause.is_paused());
        assert_eq!(pause.notice_change(false), Some(false));
        assert_eq!(pause.banner_text(), None);
    }

    #[test]
    fn a_full_drive_that_shows_room_is_said_to() {
        let mut pause = SpacePause::default();
        let generation = pause.begin();
        pause.resolved(generation, sound("/mnt/a"), None);
        assert!(!pause.notice_text().contains("quota"));
        assert_eq!(pause.notice_change(false), Some(true));
        // Another job there needs less.
        pause.resolved(generation, sound("/mnt/a"), Some(40 << 20));
        assert_eq!(pause.notice_change(false), Some(true));
        for text in [pause.notice_text(), pause.banner_text().unwrap()] {
            assert!(
                text.contains("on /mnt/a. /mnt/a shows 40.0 MB free"),
                "{text}"
            );
            assert!(text.contains("quota") && text.contains("Shift+R"), "{text}");
        }
        pause.clear();
        assert!(
            !{
                pause.begin();
                pause.notice_text()
            }
            .contains("quota")
        );
    }

    #[test]
    fn a_lookup_that_lands_after_resume_shows_nothing() {
        let mut pause = SpacePause::default();
        let stale = pause.begin();
        pause.clear();
        pause.resolved(stale, sound("/mnt/a"), None);
        assert_eq!(pause.notice_change(false), None);
        assert!(pause.filesystems.is_empty());
        // Nor in a later pause.
        let current = pause.begin();
        assert_ne!(current, stale);
        pause.resolved(stale, sound("/mnt/a"), None);
        assert!(pause.filesystems.is_empty());
        pause.resolved(current, sound("/mnt/b"), None);
        assert_eq!(pause.filesystems, vec!["/mnt/b".to_string()]);
    }
}
