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
//!
//! **What is left of an interrupted job** is worked out anew instead
//! ([`Interrupted::prepare_resume`]). Its plan leaves out what was found finished, and
//! the cut or the check can have damaged that since: the old plan would call it done.

use std::path::Path;

use duet_types::{ContainerMatch, ContainerStamp, ErrorKind, VPath};
use duet_vfs::mount::container_stamp;
use duet_vfs::{DeviceIdentity, Drive, FileSystem, OnDrive};
use serde::{Deserialize, Serialize};

use super::cut::{CutDrive, Unchecked, WrittenTo, name, written_by};
use crate::job::JobKind;
use crate::journal::Interrupted;
use crate::plan::Plan;
use crate::recovery::ResumeError;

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
    /// Whether it has to wait is being looked at, and that takes long: the drive with
    /// these folders may not answer. Or what is left of an interrupted job is being
    /// worked out again.
    Look(Vec<VPath>),
}

/// The folders of a job, for [`HeldFor::Look`]. Asks no drive.
pub(crate) fn folders_of(plan: &Plan) -> Vec<VPath> {
    let mut folders: Vec<VPath> = Vec::new();
    let roots = plan.roots.iter().map(|root| root.path.clone());
    let first = || {
        plan.steps
            .iter()
            .find_map(|step| step.written_path()?.parent())
    };
    for folder in roots {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    if folders.is_empty() {
        folders.extend(first());
    }
    folders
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
    // First: whoever writes to no such drive is not held up by one that hangs.
    let written = written_by(fs, kind, plan).await;
    if written.is_empty() {
        return None;
    }
    let why = match Unchecked::now(fs, state_dir, None).await {
        Ok(unchecked) if unchecked.is_empty() => return None,
        Ok(unchecked) => {
            let cut = unchecked.among(&written);
            if cut.is_empty() {
                return None;
            }
            HeldFor::Check(cut)
        }
        Err(_) if anyway => return None,
        Err(e) => HeldFor::Notes(e.to_string()),
    };
    Some((why, Stood::of(fs, plan, written).await))
}

/// A held job.
pub(crate) struct Held<'a> {
    pub(crate) kind: JobKind,
    pub(crate) plan: &'a Plan,
    /// `None`: nobody has looked yet.
    pub(crate) stood: Option<&'a Stood>,
    /// The one it goes on with.
    pub(crate) interrupted: Option<&'a Interrupted>,
    pub(crate) anyway: bool,
}

/// What a look at a held job found.
pub(crate) enum Found {
    /// Nothing to wait for any more. Its plan now.
    Free(Box<Plan>),
    /// Where its folders were, if nobody knew yet.
    Waits(HeldFor, Option<Stood>),
    /// It cannot be gone on with. Why.
    Over(String),
}

impl Held<'_> {
    pub(crate) async fn look(self, fs: &dyn FileSystem, state_dir: &Path) -> Found {
        let Held { kind, plan, .. } = self;
        let free = match self.stood {
            Some(stood) => match look_again(fs, state_dir, plan, stood, self.anyway).await {
                Ok(plan) => plan,
                Err(why) => return Found::Waits(why, None),
            },
            None => match at_the_start(fs, state_dir, kind, plan, self.anyway).await {
                Some((why, stood)) => return Found::Waits(why, Some(stood)),
                None => plan.clone(),
            },
        };
        let Some(interrupted) = self.interrupted else {
            return Found::Free(Box::new(free));
        };
        let why = match interrupted.prepare_resume(fs).await {
            Ok(resume) => {
                let mut plan = resume.plan;
                plan.goes_on_with = Some(interrupted.report().job_id);
                return Found::Free(Box::new(plan));
            }
            Err(ResumeError::Unchecked(cut)) => HeldFor::Check(cut),
            Err(ResumeError::Unread(e)) => HeldFor::Notes(e.to_string()),
            Err(e) => match self.stood {
                // It went again meanwhile.
                Some(stood) if !stood.away(fs).await.is_empty() => {
                    HeldFor::Drive(stood.away(fs).await)
                }
                _ => return Found::Over(e.to_string()),
            },
        };
        let stood = match self.stood {
            Some(_) => None,
            None => Some(Stood::of(fs, plan, written_by(fs, kind, plan).await).await),
        };
        Found::Waits(why, stood)
    }
}

/// [`at_the_start`] for one that is held: its plan, for the mounts there are now, once
/// nothing is left to wait for.
///
/// # Errors
/// What it waits for.
async fn look_again(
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
    let away = stood.away(fs).await;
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

    /// The folders whose drives are not there.
    async fn away(&self, fs: &dyn FileSystem) -> Vec<VPath> {
        let mut away = Vec::new();
        for place in &self.places {
            if !place.is_there(fs).await {
                away.push(place.at.clone());
            }
        }
        away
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
                    // (Its name can have been unknown for a moment only.)
                    return now.mount == self.on.mount
                        || self.is_surely_on(&now)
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
