// SPDX-License-Identifier: MIT
//! How many entries a job may have given up for new ones that are not known to
//! be on disk yet, where such a one may have to be taken away again
//! ([`duet_vfs::FileSystem::entry_is_only_a_name`] is false: FAT, exFAT, NTFS,
//! FUSE, network). A flush that fails costs what those had replaced.
//!
//! New files wait in the job's [`SyncWindow`] by the thousand. What replaces an
//! entry goes in groups of [`MAX`] for each drive: it enters one just before the
//! replace ([`Groups::enter`]) and leaves it when its own step is over, so when
//! the flush has answered and a failure is remembered. A group that has begun to
//! be flushed, or is full, takes nobody in; the next one begins when everybody
//! has left.
//!
//! The copies of a group are flushed together, in a small window of their own
//! ([`Groups::window`]). A copy that may replace something joins that window
//! before it has entered, so the window knows that more may come; it waits
//! [`MAX_WAIT`] for them at most, since one of them may be asking the user.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use duet_vfs::FileSystem;
use tokio::sync::Notify;

use crate::durability::{Limits, Participant, SyncWindow};

/// The most entries of a group.
pub(crate) const MAX: usize = 8;
/// The most content of a group of more than one.
pub(crate) const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How long a group that is not full waits for more.
const MAX_WAIT: Duration = Duration::from_millis(20);

/// The groups of one job run, one at a time for each drive.
#[derive(Default)]
pub(crate) struct Groups {
    /// By `st_dev`; those that do not say which drive they are on share one.
    open: Mutex<HashMap<Option<u64>, Group>>,
    left: Notify,
    window: OnceLock<Option<SyncWindow>>,
}

#[derive(Debug, Default)]
struct Group {
    members: usize,
    bytes: u64,
    closed: bool,
}

/// A place in a group. Dropping it leaves the group.
pub(crate) struct Member {
    groups: Arc<Groups>,
    drive: Option<u64>,
}

impl Drop for Member {
    fn drop(&mut self) {
        // (A step can panic, and must not take the job with it here.)
        let mut open = self.groups.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = open.get_mut(&self.drive) {
            group.members -= 1;
            if group.members == 0 {
                open.remove(&self.drive);
                self.groups.left.notify_waiters();
            }
        }
    }
}

impl Groups {
    /// A place in the group of `drive` for something with `bytes` of content;
    /// `None` if it has to wait for the next one.
    pub(crate) fn enter(self: &Arc<Self>, drive: Option<u64>, bytes: u64) -> Option<Member> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let group = open.entry(drive).or_default();
        let fits = group.members == 0 || group.bytes.saturating_add(bytes) <= MAX_BYTES;
        if group.closed || !fits {
            self.close(group);
            return None;
        }
        group.members += 1;
        group.bytes = group.bytes.saturating_add(bytes);
        if group.members == MAX || group.bytes >= MAX_BYTES {
            self.close(group);
        }
        Some(Member {
            groups: Arc::clone(self),
            drive,
        })
    }

    /// Nobody more gets into `group`: its window need not wait for others.
    fn close(&self, group: &mut Group) {
        if !group.closed {
            group.closed = true;
            if let Some(Some(window)) = self.window.get() {
                window.flush_at(group.members);
            }
        }
    }

    /// Returns when a group has ended, or a moment later: to be asked again
    /// either way.
    pub(crate) async fn wait(&self) {
        let _ = tokio::time::timeout(Duration::from_millis(20), self.left.notified()).await;
    }

    /// A place in the window that flushes the copies of a group, for a copy that
    /// may enter one. `beside`: the job's own. `None`: there is no such window,
    /// and the job's own has to do.
    pub(crate) fn join(
        self: &Arc<Self>,
        fs: &Arc<dyn FileSystem>,
        beside: &SyncWindow,
    ) -> Option<Participant> {
        let window = self.window.get_or_init(|| {
            let groups: Weak<Groups> = Arc::downgrade(self);
            let limits = Limits {
                max_wait: MAX_WAIT,
                ..Limits::DEFAULT
            };
            // What is flushed now is a group, full or not: one that came to it
            // after its time was up would give up something before the answer is
            // there. (Never more than `MAX` in all, with or without this.)
            let begins = move || {
                if let Some(groups) = groups.upgrade() {
                    let mut open = groups.open.lock().unwrap_or_else(|e| e.into_inner());
                    for group in open.values_mut() {
                        group.closed = true;
                    }
                }
            };
            beside.spawn_beside(Arc::clone(fs), limits, Box::new(begins))
        });
        window.as_ref()?.join(1).pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_has_eight_places_and_the_next_begins_when_all_have_left() {
        let groups = Arc::new(Groups::default());
        let mut members: Vec<Member> = (0..MAX)
            .map(|_| groups.enter(Some(1), 10).expect("a place"))
            .collect();
        assert!(groups.enter(Some(1), 0).is_none());
        // Another drive has its own.
        let other = groups.enter(Some(2), 10).expect("another drive");
        while members.pop().is_some() {
            assert_eq!(groups.enter(Some(1), 0).is_some(), members.is_empty());
        }
        drop(other);
        assert!(groups.open.lock().unwrap().is_empty());
    }

    #[test]
    fn a_group_has_a_limit_for_its_content_and_a_larger_file_is_alone() {
        let groups = Arc::new(Groups::default());
        let small = groups.enter(None, 10).unwrap();
        assert!(
            groups.enter(None, MAX_BYTES).is_none(),
            "not beside another"
        );
        assert!(groups.enter(None, 1).is_none(), "the large one has waited");
        drop(small);
        let large = groups.enter(None, 5 * MAX_BYTES).expect("alone");
        assert!(groups.enter(None, 0).is_none());
        drop(large);
        let _first = groups.enter(None, MAX_BYTES / 2).unwrap();
        let _second = groups.enter(None, MAX_BYTES / 2).unwrap();
        assert!(groups.enter(None, 0).is_none());
    }
}
