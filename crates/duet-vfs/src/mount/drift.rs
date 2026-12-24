// SPDX-License-Identifier: MIT
//! Telling a container that changed from a backend whose ctime means
//! nothing.

use duet_types::{Metadata, Result, VPath};

use crate::FileSystem;

/// How many further `stat`s in a row must find the ctime moved. More than
/// one, because a copy that puts the modification time back goes on to set
/// owner, mode and attributes, each moving the ctime once more: calling
/// that drift would hide the rewrite.
const RESTATS: usize = 3;

/// Whether the ctime of `path` moves with every `stat`, so that a changed
/// one says nothing. For a container that differs from what was recorded in
/// its ctime ([`Metadata::changed`]) alone, `first` being the `stat` that
/// showed it. `false`, that is, take it for a change, as soon as a `stat`
/// finds the ctime at rest or anything else about the file different.
///
/// Nothing is remembered: the next check asks again.
///
/// # Errors
/// As for `stat`.
pub async fn ctime_drifts(fs: &dyn FileSystem, path: &VPath, first: &Metadata) -> Result<bool> {
    let rest = |m: &Metadata| (m.size, m.modified, m.dev, m.ino);
    let mut last = first.changed;
    for _ in 0..RESTATS {
        let now = fs.stat(path, true).await?;
        if now.changed.is_none() || now.changed == last || rest(&now) != rest(first) {
            return Ok(false);
        }
        last = now.changed;
    }
    Ok(true)
}
