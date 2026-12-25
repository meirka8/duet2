// SPDX-License-Identifier: MIT
//! Where the ids are kept that a failed drive got later (the module above).
//!
//! They are learned at any time, also when no job runs, so that they belong in
//! no job's journal: a finished one is not written to any more, and one that
//! runs has a writer of its own. They go to a file beside the journals,
//! `failed-drives.<boot>`, a [`JournalRecord::DriveFailed`] with *all* ids of the
//! drive for each time something was learned. The look at the journals when Duet
//! starts reads it as well. That of another boot says nothing any more, and is
//! removed.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::{Mount, boot_id};
use crate::journal::JournalRecord;

const NAME: &str = "failed-drives.";

fn file(state_dir: &Path) -> PathBuf {
    state_dir.join(format!("{NAME}{}", boot_id()))
}

/// Appends `mounts`, and returns once they are on the drive.
pub(super) fn write(state_dir: &Path, mounts: &[Mount]) -> std::io::Result<()> {
    let mut text = Vec::new();
    for mount in mounts {
        // A line of its own also after one that a crash cut off.
        text.push(b'\n');
        let mount = mount.clone();
        serde_json::to_writer(&mut text, &JournalRecord::DriveFailed { mount })?;
        text.push(b'\n');
    }
    let at = file(state_dir);
    let mut options = OpenOptions::new();
    let mut to = options.create(true).append(true).open(at)?;
    to.write_all(&text)?;
    to.sync_all()?;
    File::open(state_dir)?.sync_all()
}

/// What was written since the computer was started.
///
/// # Errors
/// With the file that cannot be read.
pub(super) fn read(state_dir: &Path) -> Result<Vec<Mount>, (PathBuf, std::io::Error)> {
    let own = file(state_dir);
    for entry in std::fs::read_dir(state_dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(NAME) && entry.path() != own {
            // (If it stays, it does no harm: it is not read.)
            let _ = std::fs::remove_file(entry.path());
        }
    }
    // Opening a pipe would wait for ever.
    if !std::fs::symlink_metadata(&own).is_ok_and(|at| at.is_file()) {
        return Ok(Vec::new());
    }
    let text = std::fs::read(&own).map_err(|e| (own, e))?;
    let lines = text.split(|byte| *byte == b'\n');
    let mounts = lines.filter_map(|line| match serde_json::from_slice(line) {
        Ok(JournalRecord::DriveFailed { mount }) => Some(mount),
        // Empty, or cut off by a crash before anybody relied on it.
        _ => None,
    });
    Ok(mounts.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_learned_is_read_again_in_this_boot_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let mount = |ids: &[u64]| Mount {
            dev: Some(1),
            ids: ids.to_vec(),
            boot: boot_id().to_string(),
        };
        assert_eq!(read(dir.path()).unwrap(), []);
        write(dir.path(), &[mount(&[1, 2])]).unwrap();
        // A crash in the middle of the next.
        let own = file(dir.path());
        let mut torn = OpenOptions::new().append(true).open(&own).unwrap();
        torn.write_all(b"\n{\"DriveFailed\":{\"mo\xff").unwrap();
        write(dir.path(), &[mount(&[1, 2, 3]), mount(&[9])]).unwrap();
        let old = dir.path().join("failed-drives.another-boot");
        std::fs::copy(&own, &old).unwrap();
        let all = [mount(&[1, 2]), mount(&[1, 2, 3]), mount(&[9])];
        assert_eq!(read(dir.path()).unwrap(), all);
        assert!(!old.exists());
    }
}
