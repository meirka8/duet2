// SPDX-License-Identifier: MIT
//! Finishing a rename that was cut off half way.
//!
//! Where a filesystem takes no rename flags, `LocalFs` renames a file by a
//! second link and the removal of the first name (`duet_vfs`'
//! `local::norepl`). Killed in between, the file has both names. A resumed
//! job would find the new name taken, by the very file it wants to put
//! there, so the resume removes the old name first.

use duet_types::VPath;
use duet_vfs::{FileSystem, ListOpts, RemoveKind};
use futures_util::StreamExt;

use crate::journal::RecoveryReport;
use crate::step::Step;

/// Removes the old name of every file a dangling `Rename` left with both.
/// Anything not certain to be that is left for the job's conflict handling.
pub(crate) async fn finish_all(fs: &dyn FileSystem, report: &RecoveryReport) {
    for &index in &report.incomplete_steps {
        let Some(Step::Rename { source, dest, .. }) = report.plan.steps.get(index as usize) else {
            continue;
        };
        let landed = report.plan.landed.iter();
        let dest = landed
            .rev()
            .find(|landing| landing.step_index == index)
            .map_or(dest, |landing| &landing.dest);
        if one_file_two_names(fs, source, dest).await {
            // A failure leaves the conflict to the job.
            let _ = fs.remove(source, RemoveKind::File).await;
        }
    }
}

/// Whether `a` and `b` are two hard links to one file. The same inode at
/// both paths does not say so: where case does not count, `a.txt` and
/// `A.txt` reach the one name there is, and removing it would remove the
/// file. So there must be two links, and each name must be in its folder as
/// it is written; and not be one name in one folder reached by two paths.
async fn one_file_two_names(fs: &dyn FileSystem, a: &VPath, b: &VPath) -> bool {
    let (Ok(at_a), Ok(at_b)) = (fs.stat(a, false).await, fs.stat(b, false).await) else {
        return false;
    };
    if at_a.is_dir()
        || at_a.nlink.is_none_or(|n| n < 2)
        || at_a.ino.is_none()
        || at_a.dev.is_none()
        || (at_a.dev, at_a.ino) != (at_b.dev, at_b.ino)
    {
        return false;
    }
    let (Some(dir_a), Some(dir_b)) = (a.parent(), b.parent()) else {
        return false;
    };
    if a.inner().file_name() == b.inner().file_name() {
        let (Ok(x), Ok(y)) = (fs.stat(&dir_a, true).await, fs.stat(&dir_b, true).await) else {
            return false;
        };
        if x.ino.is_none() || (x.dev, x.ino) == (y.dev, y.ino) {
            return false;
        }
    }
    is_listed(fs, &dir_a, a).await && is_listed(fs, &dir_b, b).await
}

async fn is_listed(fs: &dyn FileSystem, dir: &VPath, path: &VPath) -> bool {
    let mut chunks = fs.read_dir(dir, ListOpts::names_only());
    while let Some(Ok(entries)) = chunks.next().await {
        if entries
            .iter()
            .any(|e| Some(e.name.as_ref()) == path.inner().file_name())
        {
            return true;
        }
    }
    false
}

// The two spellings of one name are tested where there is a filesystem that
// ignores case: `tests/data_safety/same_name.rs`.
#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;
    use duet_vfs::LocalFs;

    use super::*;

    #[tokio::test]
    async fn only_two_links_under_two_names_are_a_half_made_rename() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = |name: &str| tmp.path().join(name);
        let at =
            |name: &str| VPath::local(UnixPathBuf::from_os_lossy(host(name).as_os_str()).unwrap());
        let halves = async |a: &str, b: &str| one_file_two_names(&LocalFs, &at(a), &at(b)).await;
        std::fs::create_dir_all(host("d")).unwrap();
        std::fs::write(host("a"), b"x").unwrap();
        std::fs::write(host("same"), b"x").unwrap();
        assert!(!halves("a", "d/a").await, "nothing at the new name");
        assert!(!halves("a", "same").await, "another file");
        std::fs::hard_link(host("a"), host("d/a")).unwrap();
        std::fs::hard_link(host("a"), host("b")).unwrap();
        assert!(halves("a", "d/a").await);
        assert!(halves("a", "b").await);
        assert!(!halves("a", "same").await, "another file, now linked too");
        // One name, reached twice: by itself, and through another path to
        // its folder.
        assert!(!halves("a", "a").await);
        std::os::unix::fs::symlink(tmp.path(), host("again")).unwrap();
        assert!(!halves("a", "again/a").await);
        assert!(!halves("d", "d").await, "folders have no second link");
    }
}
