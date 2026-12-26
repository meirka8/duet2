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

use super::Mount;
use super::cut::{CutDrive, Unchecked, WrittenTo, is_as_prepared, name, written_by};
use crate::job::JobKind;
use crate::journal::Interrupted;
use crate::plan::{JobRoot, NO_MOUNT_IDS, Plan};
use crate::recovery::{ResumeError, ResumePlan};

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
    let why = match Unchecked::now(fs, state_dir, None, &written).await {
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
    /// It cannot be gone on with. Why, for the user.
    Over(String),
}

fn not_worked_out(why: &str) -> String {
    format!(
        "what is left of the interrupted operation could not be worked out again after its \
         drive had been cut off or mounted again: {why}. It was not gone on with. Duet \
         offers it again the next time it is started."
    )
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
                Some((why, stood)) => {
                    return match cannot_go_on_after(&why, plan) {
                        Some(why) => Found::Over(why),
                        None => Found::Waits(why, Some(stood)),
                    };
                }
                None => plan.clone(),
            },
        };
        let Some(interrupted) = self.interrupted else {
            return Found::Free(Box::new(free));
        };
        // (Its journal knows its folders as they were when it began.)
        let known = Known::by(&[&interrupted.report().plan, plan], self.stood);
        let mut resume = interrupted.prepare_again(fs, &known).await;
        for is_last in [false, true] {
            let Ok(ResumePlan { plan, .. }) = &mut resume else {
                break;
            };
            plan.goes_on_with = Some(interrupted.report().job_id);
            // Something can have changed in the middle of it. If it always has, that
            // must not go on for ever.
            if is_as_prepared(fs, state_dir, kind, plan).await {
                break;
            }
            if is_last {
                return Found::Over(not_worked_out("its drive does not stay the same"));
            }
            resume = interrupted.prepare_again(fs, &known).await;
        }
        let why = match resume {
            Ok(resume) => return Found::Free(Box::new(resume.plan)),
            Err(ResumeError::Unchecked(cut)) => {
                let why = HeldFor::Check(cut);
                if let Some(why) = cannot_go_on_after(&why, plan) {
                    return Found::Over(why);
                }
                why
            }
            Err(ResumeError::Unread(e)) => HeldFor::Notes(e.to_string()),
            Err(e) => match self.stood {
                // It went again meanwhile.
                Some(stood) if !stood.away(fs).await.is_empty() => {
                    HeldFor::Drive(stood.away(fs).await)
                }
                _ if matches!(e, ResumeError::NeverAgain { .. }) => {
                    return Found::Over(format!(
                        "what is left of the interrupted operation cannot be gone on with any \
                         more: {e}. It can only be discarded, which Duet offers the next time \
                         it is started."
                    ));
                }
                _ => return Found::Over(not_worked_out(&e.to_string())),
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
    match Unchecked::now(fs, state_dir, None, &stood.written).await {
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
    let known = Known::by(&[], Some(stood));
    Ok(known.as_mounted_now(fs, plan.clone()).await)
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
}

/// Which drives mounts were of, by volume ID and size; `None`: that is not known.
pub(crate) struct Known(Vec<(Mount, Option<Name>)>);

type Name = (String, u64);

impl Known {
    /// By what `plans` have recorded, and the look when the job was held.
    pub(super) fn by(plans: &[&Plan], stood: Option<&Stood>) -> Known {
        let written = plans.iter().filter_map(|plan| plan.drives.written.as_ref());
        let written = written.flatten().map(WrittenTo::known);
        let places = stood.into_iter().flat_map(|stood| &stood.places);
        let places = places.map(|place| (Mount::from(place.on.mount), name(place.on.id.clone())));
        Known(written.chain(places).collect())
    }

    fn of<'a>(&'a self, mount: &'a Mount) -> impl Iterator<Item = &'a Option<Name>> {
        let is_it = |one: &Mount| one.dev.is_some() && one.dev == mount.dev && one.may_be(mount);
        self.0
            .iter()
            .filter(move |(one, _)| is_it(one))
            .map(|(_, name)| name)
    }

    /// If what is at `at` now is the drive that was mounted as `then`, and is mounted
    /// otherwise: how.
    async fn mounted_again(
        &self,
        fs: &dyn FileSystem,
        at: &VPath,
        then: &Mount,
    ) -> Option<DeviceIdentity> {
        let mut names = self.of(then).flatten();
        let known = names.next()?;
        // (Before Linux 6.8 two can have had the same numbers.)
        if names.any(|other| other != known) {
            return None;
        }
        let Ok(Drive::Is(now)) = fs.drive_of(at).await else {
            return None;
        };
        let is_same = Mount::from(now.mount) == *then;
        (!is_same && name(now.id).as_ref() == Some(known)).then_some(now.mount)
    }

    /// `plan` with the numbers its folders have now, as far as they are on the drives
    /// they were on, which were mounted again. (Any other one is refused.)
    pub(crate) async fn as_mounted_now(&self, fs: &dyn FileSystem, mut plan: Plan) -> Plan {
        for anchor in &mut plan.anchors {
            let then = mount(anchor.dev, anchor.mount_id);
            if let Some(now) = self.mounted_again(fs, &anchor.path, &then).await {
                (anchor.dev, anchor.mount_id) = (now.dev, now.mount_id);
            }
        }
        for root in &mut plan.roots {
            let then = mount_of(root);
            if self.mounted_again(fs, &root.path, &then).await.is_some() {
                root.know_again(fs).await;
            }
        }
        for archive in &mut plan.containers {
            let then = mount(archive.dev, None);
            if self.mounted_again(fs, &archive.path, &then).await.is_some() {
                know_again(archive, fs).await;
            }
        }
        plan
    }
}

fn mount(dev: Option<u64>, id: Option<u64>) -> Mount {
    Mount::from(DeviceIdentity { dev, mount_id: id })
}

fn mount_of(root: &JobRoot) -> Mount {
    let id = root.mount.as_ref().map(|mount| mount.id);
    let dev = root.identity.map(|(dev, _)| dev);
    let mut then = mount(dev, id.filter(|id| *id != NO_MOUNT_IDS));
    if let Some(on) = &root.mount {
        then.boot.clone_from(&on.boot);
    }
    then
}

/// Why the rest of an interrupted job with this plan can never go on after what it
/// has to wait for, if that is a check: that needs the drive unmounted, and nothing tells the
/// folders of this one again then. To be said before the user checks it for nothing.
pub(crate) fn cannot_go_on_after(why: &HeldFor, plan: &Plan) -> Option<String> {
    let HeldFor::Check(_) = why else {
        return None;
    };
    plan.goes_on_with?;
    let written = Known::by(&[plan], None);
    let is_lost = |root: &JobRoot| {
        let is_lent = root.mount.as_ref().is_some_and(|mount| mount.lent);
        let then = mount_of(root);
        is_lent && written.of(&then).next().is_some() && written.of(&then).all(Option::is_none)
    };
    plan.roots.iter().any(is_lost).then(|| {
        "its drive has to be checked for errors first, and has no volume ID, so that Duet \
         cannot tell it again once it was unmounted for that. What is left of the \
         interrupted operation cannot be gone on with, only discarded, which Duet offers the \
         next time it is started. Nothing was done."
            .to_string()
    })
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

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;

    use super::*;
    use crate::anchor::AnchorRole;
    use crate::job::JobId;
    use crate::plan::{PlanOptions, RootMount};

    /// Whether the user is asked to check a drive that could not be told again after it.
    #[tokio::test]
    async fn the_rest_of_a_job_that_no_check_can_help_is_not_asked_about() {
        let at = VPath::local(UnixPathBuf::new("/stick").unwrap());
        for (lent, id, resumed, is_lost) in [
            (true, None, true, true),
            (true, Some(("ABCD", 1)), true, false),
            (false, None, true, false),
            (true, None, false, false),
        ] {
            let mut plan = Plan::new(Vec::new(), PlanOptions::default());
            plan.goes_on_with = resumed.then_some(JobId(1));
            plan.roots = vec![JobRoot {
                path: at.clone(),
                identity: Some((7, 8)),
                born: None,
                mount: Some(RootMount {
                    id: 9,
                    boot: super::super::boot_id().to_string(),
                    lent,
                }),
                role: AnchorRole::Destination,
            }];
            let id = id.map(|(uuid, size): (&str, u64)| (uuid.to_string(), size));
            plan.drives.written =
                Some(vec![WrittenTo::of_a_test(&at, mount(Some(7), Some(9)), id)]);
            let check = HeldFor::Check(Vec::new());
            assert_eq!(cannot_go_on_after(&check, &plan).is_some(), is_lost);
            for other in [HeldFor::Notes(String::new()), HeldFor::Drive(Vec::new())] {
                assert_eq!(cannot_go_on_after(&other, &plan), None);
            }
        }
    }
}
