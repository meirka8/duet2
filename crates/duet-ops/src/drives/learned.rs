// SPDX-License-Identifier: MIT
//! Where the ids are kept that a failed drive got later (the module above).
//!
//! They are learned at any time, also when no job runs, so that they belong in
//! no job's journal: a finished one is not written to any more, and one that
//! runs has a writer of its own. They go to a file beside the journals,
//! `failed-drives.<boot>`, a [`JournalRecord::DriveFailed`] with *all* ids of the
//! drive for each time something was learned. The look at the journals when Duet
//! starts reads it as well. That of another boot is not read. It can be another
//! computer's, which has the same home folder and is still running, so that it is
//! removed only after some weeks.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{Mount, boot_id};
use crate::journal::JournalRecord;

const NAME: &str = "failed-drives.";
/// Far more than is ever learned: a larger file is not Duet's.
const MOST: u64 = 16 << 20;
/// After this long without a change, that of another boot is removed.
const OLD: Duration = Duration::from_secs(12 * 7 * 24 * 60 * 60);

fn file(state_dir: &Path) -> PathBuf {
    state_dir.join(format!("{NAME}{}", boot_id()))
}

/// Opens it, or what another program has put in its place: that is refused, and
/// neither waited for (a pipe) nor followed (a symlink).
fn open(options: &mut OpenOptions, at: &Path) -> std::io::Result<(File, u64)> {
    let options = options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(at)?;
    let there = file.metadata()?;
    if !there.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "it is not a file"));
    }
    Ok((file, there.len()))
}

fn too_large() -> Error {
    Error::new(ErrorKind::FileTooLarge, "it is too large")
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
    append(state_dir, &file(state_dir), &text)
}

/// Appends `text` to the file `at` in `state_dir`, and returns once it is on the
/// drive.
pub(super) fn append(state_dir: &Path, at: &Path, text: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    let (mut to, len) = open(options.create(true).append(true), at)?;
    if len + text.len() as u64 > MOST {
        return Err(too_large());
    }
    to.write_all(text)?;
    to.sync_all()?;
    duet_vfs::local::close_written(to)?;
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
        if name.to_string_lossy().starts_with(NAME) && entry.path() != own && is_old(&entry) {
            // (If it stays, it does no harm: it is not read.)
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let text = match content(&own) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err((own, e)),
    };
    let lines = text.split(|byte| *byte == b'\n');
    let mounts = lines.filter_map(|line| match serde_json::from_slice(line) {
        Ok(JournalRecord::DriveFailed { mount }) => Some(mount),
        // Empty, or cut off by a crash before anybody relied on it.
        _ => None,
    });
    Ok(mounts.collect())
}

fn is_old(entry: &std::fs::DirEntry) -> bool {
    let changed = entry.metadata().and_then(|there| there.modified());
    changed.is_ok_and(|then| then.elapsed().is_ok_and(|age| age > OLD))
}

/// All of it; an error if it is not a file or too large.
pub(super) fn content(at: &Path) -> std::io::Result<Vec<u8>> {
    let (file, _) = open(OpenOptions::new().read(true), at)?;
    let mut text = Vec::new();
    // (Not by its length: it can grow meanwhile.)
    if file.take(MOST + 1).read_to_end(&mut text)? as u64 > MOST {
        return Err(too_large());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What another program put in its place is neither waited for, nor
    /// followed, nor read to its end; and is said.
    #[test]
    fn something_else_in_its_place_is_refused_at_once() {
        use rustix::fs::{CWD, FileType, Mode, mknodat};
        let mounts = [Mount {
            dev: Some(1),
            ids: vec![1],
            boot: boot_id().to_string(),
        }];
        let refused = |state: &Path| {
            let (at, _) = read(state).unwrap_err();
            assert_eq!(at, file(state));
            write(state, &mounts).unwrap_err();
        };
        let dir = tempfile::TempDir::new().unwrap();
        let own = file(dir.path());

        mknodat(CWD, &own, FileType::Fifo, Mode::from(0o600), 0).unwrap();
        refused(dir.path());
        // Also with somebody at the other end.
        let mut both = OpenOptions::new();
        let _other_end = both.read(true).write(true).open(&own).unwrap();
        refused(dir.path());
        std::fs::remove_file(&own).unwrap();

        let target = dir.path().join("target");
        std::fs::write(&target, b"mine").unwrap();
        std::os::unix::fs::symlink(&target, &own).unwrap();
        refused(dir.path());
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
        std::fs::remove_file(&own).unwrap();

        File::create(&own).unwrap().set_len(3 << 30).unwrap();
        refused(dir.path());
        assert_eq!(own.metadata().unwrap().len(), 3 << 30);
    }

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
        // Another computer's, perhaps, with the same home folder.
        let recent = dir.path().join("failed-drives.another-computer");
        std::fs::copy(&own, &recent).unwrap();
        let then = std::time::SystemTime::now() - OLD - Duration::from_secs(60);
        let as_old = OpenOptions::new().append(true).open(&old).unwrap();
        as_old.set_modified(then).unwrap();
        let all = [mount(&[1, 2]), mount(&[1, 2, 3]), mount(&[9])];
        assert_eq!(read(dir.path()).unwrap(), all);
        assert!(!old.exists() && recent.exists());
    }
}
