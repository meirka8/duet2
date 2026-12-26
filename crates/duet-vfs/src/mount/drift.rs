// SPDX-License-Identifier: MIT
//! Telling a container that changed from a backend whose ctime means
//! nothing.

use duet_types::{ContainerStamp, Metadata, Result, Timestamp, VPath};

use crate::FileSystem;

/// How many further `stat`s in a row must find the ctime moved. More than
/// one, because a copy that puts the modification time back goes on to set
/// owner, mode and attributes, each moving the ctime once more: calling
/// that drift would hide the rewrite.
const RESTATS: usize = 3;

/// Whether the ctime of `path` ([`Metadata::changed`]) moves with every
/// `stat`, so that a changed one says nothing. `first` is a `stat` just
/// made. `false` as soon as another one finds the ctime at rest or anything
/// else about the file different; on an ordinary backend that is one more
/// `stat`, and none where there is no ctime.
///
/// To be asked when a container is opened, before and, if the answer was
/// yes, again after it is parsed, and kept with what identifies it: drift is
/// what both say, not something like `cp -a` setting attributes meanwhile.
/// Asked only when a changed ctime turns up, somebody running `chmod` in a
/// loop could pass a rewrite off as drift.
///
/// # Errors
/// As for `stat`.
pub async fn ctime_drifts(fs: &dyn FileSystem, path: &VPath, first: &Metadata) -> Result<bool> {
    let rest = |m: &Metadata| (m.size, m.modified, m.dev, m.ino);
    let mut last = first.changed;
    if last.is_none() {
        return Ok(false);
    }
    for _ in 0..RESTATS {
        let now = fs.stat(path, true).await?;
        if now.changed.is_none() || now.changed == last || rest(&now) != rest(first) {
            return Ok(false);
        }
        last = now.changed;
    }
    Ok(true)
}

/// The file at `path` as it is now, to be compared with what
/// [`super::MountLease::container`] said of it.
///
/// # Errors
/// As for `stat`.
pub async fn container_stamp(fs: &dyn FileSystem, path: &VPath) -> Result<ContainerStamp> {
    let now = fs.stat_fresh(path).await?;
    let drifts = ctime_drifts(fs, path, &now).await?;
    let known = |t: &Timestamp| *t != Timestamp::EPOCH;
    Ok(ContainerStamp {
        path: path.clone(),
        size: now.size,
        dev: now.dev,
        ino: now.ino,
        created: now.created.filter(known),
        modified: now.modified,
        changed: now.changed.filter(|t| known(t) && !drifts),
    })
}
