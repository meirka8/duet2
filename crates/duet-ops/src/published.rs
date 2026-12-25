// SPDX-License-Identifier: MIT
//! Which files a job put at its destinations.
//!
//! A name alone does not say that a file is the user's own copy: another
//! program may have replaced it since. The executor notes the file itself
//! before it gives it its name, so a panel that finds another file there can
//! tell, while the job runs and after it.

use std::sync::{Arc, Mutex};

use duet_types::{FileKey, Metadata};
use duet_vfs::EntryIdentity;

/// By step index, for each try of a step; shared with the running job. Kept
/// for as long as the queue keeps the job: 24 bytes a file.
#[derive(Debug, Clone, Default)]
pub struct Published(Arc<Mutex<Vec<(u32, Keys)>>>);

/// A file's [`duet_types::FileIdentity::key`] on a drive that keeps its
/// number, and on one that does not: the job does not ask which it is.
type Keys = [Option<FileKey>; 2];

impl Published {
    /// `file` is about to be put at `step`'s destination, or just was. Where
    /// the drive does not say when a file was made, nothing is noted: a freed
    /// inode number is given to the next file at once.
    pub(crate) fn note(&self, step: u32, file: &EntryIdentity) {
        let Some((kind, created)) = file.made else {
            return;
        };
        let keys = [false, true].map(|number_changes| {
            let made = Metadata {
                dev: file.dev,
                ino: file.ino,
                created: Some(created),
                number_changes,
                ..Metadata::minimal(kind)
            };
            let made = made.identity().filter(|made| made.created.is_some());
            made.map(|made| made.key())
        });
        let mut published = self.0.lock().unwrap_or_else(|e| e.into_inner());
        published.push((step, keys));
    }

    /// The job is over: nothing is added.
    pub(crate) fn settle(&self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shrink_to_fit();
    }

    /// What the steps put at their destinations: a key per kind of drive.
    pub fn each(&self, mut look: impl FnMut(u32, FileKey)) {
        // Copied: the job waits while this is locked.
        let published = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (step, keys) in published {
            keys.iter().flatten().for_each(|&key| look(step, key));
        }
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{EntryKind, Timestamp};

    use super::*;

    #[test]
    fn a_file_is_known_where_the_drive_says_when_it_was_made() {
        let file = |made| EntryIdentity {
            dev: Some(1),
            ino: Some(7),
            is_dir: Some(false),
            made,
            mount: None,
        };
        let made = |secs| Some((EntryKind::File, Timestamp::new(secs, 0)));
        // As a listing has it, with a size and a time of writing.
        let listed = |ino, secs, number_changes| {
            let meta = Metadata {
                dev: Some(1),
                ino: Some(ino),
                created: Some(Timestamp::new(secs, 0)),
                modified: Some(Timestamp::new(5, 0)),
                size: 9,
                number_changes,
                ..Metadata::minimal(EntryKind::File)
            };
            meta.identity().unwrap().key()
        };
        let job = Published::default();
        job.note(1, &file(None));
        job.note(2, &file(made(0)));
        job.note(3, &file(made(2_000_000_000)));
        let mut found = Vec::new();
        job.each(|step, key| found.push((step, key)));
        let has = |key| found.contains(&(3, key));
        assert_eq!(found.len(), 2, "one step: {found:?}");
        assert!(has(listed(7, 2_000_000_000, false)));
        assert!(!has(listed(8, 2_000_000_000, false)), "another number");
        assert!(!has(listed(7, 2_000_000_001, false)), "its number again");
        assert!(has(listed(8, 2_000_000_000, true)), "renumbered");
    }
}
