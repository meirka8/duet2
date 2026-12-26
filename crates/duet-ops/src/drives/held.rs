// SPDX-License-Identifier: MIT
//! Jobs that wait because their drive was cut off and nobody has checked it since
//! ([`super::cut`]). The queue holds them before they have a journal
//! ([`crate::QueueManager`], "Held jobs").
//!
//! The check needs the drive unmounted. So a held job waits also until its drive is
//! there again, and its plan is then made to fit: a mount has a number of its own,
//! and on FAT and exFAT so has a folder each time, by which the guards of the job
//! know both ([`crate::anchor`], [`crate::plan::JobRoot::mount`]). That is only done
//! for a drive with the same volume ID and size as when the job was held. Any other
//! one the guards refuse, as always.

use std::path::Path;

use duet_types::{ContainerMatch, ContainerStamp, ErrorKind, VPath};
use duet_vfs::mount::container_stamp;
use duet_vfs::{DeviceIdentity, Drive, FileSystem, OnDrive};
use serde::{Deserialize, Serialize};

use super::cut::{CutDrive, Unchecked, WrittenTo, name, written_by};
use crate::job::JobKind;
use crate::plan::Plan;

/// Why a job is held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeldFor {
    /// What it writes to was cut off, and nobody has checked it since. Several can
    /// be one drive. The answer is [`crate::QueueManager::drives_checked`].
    Check(Vec<CutDrive>),
    /// All was checked, but the drive with these folders is not there.
    Drive(Vec<VPath>),
    /// Whether there is something to ask cannot be told: what is noted about such
    /// drives cannot be read. Why.
    Notes(String),
}

/// Where a job's folders were when it was held.
#[derive(Debug)]
pub(crate) struct Stood {
    written: Vec<WrittenTo>,
    places: Vec<Place>,
}

#[derive(Debug)]
struct Place {
    at: VPath,
    on: OnDrive,
}

/// What the start of a job of `kind` has to wait for. `anyway`: not for notes that
/// cannot be read.
pub(crate) async fn at_the_start(
    fs: &dyn FileSystem,
    state_dir: &Path,
    kind: JobKind,
    plan: &Plan,
    anyway: bool,
) -> Option<(HeldFor, Stood)> {
    let (why, written) = match Unchecked::now(fs, state_dir, None).await {
        Ok(unchecked) if unchecked.is_empty() => return None,
        Ok(unchecked) => {
            let written = written_by(fs, kind, plan).await;
            let cut = unchecked.among(&written);
            if cut.is_empty() {
                return None;
            }
            (HeldFor::Check(cut), written)
        }
        Err(_) if anyway => return None,
        Err(e) => {
            // A cut harms none of its drives.
            let written = written_by(fs, kind, plan).await;
            if written.is_empty() {
                return None;
            }
            (HeldFor::Notes(e.to_string()), written)
        }
    };
    Some((why, Stood::of(fs, plan, written).await))
}

/// The same for one that is held: its plan, for the mounts there are now, once
/// nothing is left to wait for.
///
/// # Errors
/// What it waits for.
pub(crate) async fn look_again(
    fs: &dyn FileSystem,
    state_dir: &Path,
    plan: &Plan,
    stood: &Stood,
    anyway: bool,
) -> Result<Plan, HeldFor> {
    match Unchecked::now(fs, state_dir, None).await {
        Ok(unchecked) => {
            // (By what it stood on: while that is unmounted, its folders are
            // somewhere else or nowhere.)
            let cut = unchecked.among(&stood.written);
            if !cut.is_empty() {
                return Err(HeldFor::Check(cut));
            }
        }
        Err(_) if anyway => {}
        Err(e) => return Err(HeldFor::Notes(e.to_string())),
    }
    let mut away = Vec::new();
    for place in &stood.places {
        if !place.is_there(fs).await {
            away.push(place.at.clone());
        }
    }
    if !away.is_empty() {
        return Err(HeldFor::Drive(away));
    }
    Ok(stood.as_mounted_now(fs, plan.clone()).await)
}

impl Stood {
    async fn of(fs: &dyn FileSystem, plan: &Plan, written: Vec<WrittenTo>) -> Stood {
        let roots = plan.roots.iter().map(|root| &root.path);
        let anchors = plan.anchors.iter().map(|anchor| &anchor.path);
        let archives = plan.containers.iter().map(|archive| &archive.path);
        let folders = archives.chain(written.iter().map(WrittenTo::at));
        let mut places: Vec<Place> = Vec::new();
        for at in roots.chain(anchors).chain(folders) {
            if !places.iter().any(|place| place.at == *at)
                && let Ok(Drive::Is(on)) = fs.drive_of(at).await
            {
                let at = at.clone();
                places.push(Place { at, on });
            }
        }
        Stood { written, places }
    }

    /// With the numbers its folders have now, as far as they are on the drives they
    /// were on, which were mounted again.
    async fn as_mounted_now(&self, fs: &dyn FileSystem, mut plan: Plan) -> Plan {
        for place in &self.places {
            let Ok(Drive::Is(now)) = fs.drive_of(&place.at).await else {
                continue;
            };
            if now.mount == place.on.mount || !place.is_surely_on(&now) {
                continue;
            }
            // (One that was not on the drive of the plan even then is refused.)
            let was_there = |dev: Option<u64>, id: Option<u64>| {
                let then = place.on.mount;
                dev == then.dev && (id.is_none() || then.mount_id.is_none() || id == then.mount_id)
            };
            for anchor in &mut plan.anchors {
                if anchor.path == place.at
                    && anchor.dev.is_some()
                    && was_there(anchor.dev, anchor.mount_id)
                {
                    let DeviceIdentity { dev, mount_id } = now.mount;
                    (anchor.dev, anchor.mount_id) = (dev, mount_id);
                }
            }
            for root in &mut plan.roots {
                let dev = root.identity.map(|(dev, _)| dev);
                if root.path == place.at
                    && dev.is_some()
                    && was_there(dev, root.mount.as_ref().map(|mount| mount.id))
                {
                    root.know_again(fs).await;
                }
            }
            for archive in &mut plan.containers {
                if archive.path == place.at && was_there(archive.dev, None) {
                    know_again(archive, fs).await;
                }
            }
        }
        plan
    }
}

/// An archive a job reads from, on a drive that was mounted again: the numbers it has
/// now, by which the job does not replace it with what is in it. One that was changed
/// meanwhile keeps the old ones, and is not read.
async fn know_again(archive: &mut ContainerStamp, fs: &dyn FileSystem) {
    let Ok(now) = container_stamp(fs, &archive.path).await else {
        return;
    };
    let mut was = archive.clone();
    was.dev = now.dev;
    let found = match fs.numbers_are_lent(&archive.path).await {
        true => was.compare_unnumbered(&now),
        false => was.compare(&now),
    };
    if found != ContainerMatch::Different {
        *archive = now;
    }
}

impl Place {
    /// Whether the drive is there again, or still. (A folder that is gone from it is
    /// not waited for: the job says so.)
    async fn is_there(&self, fs: &dyn FileSystem) -> bool {
        let mut at = self.at.clone();
        loop {
            match fs.drive_of(&at).await {
                Ok(Drive::Is(now)) => {
                    let has_no_name = now.id.is_none() && self.on.id.is_none();
                    return self.is_surely_on(&now)
                        || has_no_name && now.journal_is_certain == self.on.journal_is_certain;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => match at.parent() {
                    Some(parent) => at = parent,
                    None => return false,
                },
                _ => return false,
            }
        }
    }

    fn is_surely_on(&self, now: &OnDrive) -> bool {
        self.on.id.is_some() && name(now.id.clone()) == name(self.on.id.clone())
    }
}
