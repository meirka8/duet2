// SPDX-License-Identifier: MIT
//! What a job does to files, it does to the ones the panel showed when the
//! key was pressed (FR-SEL-04), as delete does: another program may have put
//! another one in the place of one of them since. Right before the job goes
//! into the queue they are compared ([`AsShown::check`]). If one is another
//! file, nothing is done and the dialog, which stays open, says so; Enter
//! once more is then about what was there.
//!
//! A copy takes nothing away, and many programs save by putting a new file in
//! the old one's place: it goes on, unless there is something of another kind
//! now, such as a folder.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use duet_ops::{CancelToken, JobKind};
use duet_search::FileNumbers;
use duet_types::{EntryKind, FileIdentity, VPath};

use crate::delete_dialog::{Accepted, Listed, identity_of};
use crate::dialog_job::Prepared;
use crate::file_table::{TargetFile, local_vpath};
use crate::location::name_for_title;

/// What is done to the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    Copy,
    Move,
    Rename,
    ChangeAttributes,
    /// A paste of files that were cut in Duet.
    PasteCut,
}

impl Act {
    /// Of the copy/move dialog.
    pub(crate) fn of(kind: JobKind) -> Self {
        match kind {
            JobKind::Copy => Self::Copy,
            _ => Self::Move,
        }
    }
}

/// Files are not the ones that were shown: what to tell the user.
pub(crate) struct Replaced(pub(crate) String);

/// The files a dialog is about, as the panel showed them.
#[derive(Clone)]
pub(crate) struct AsShown {
    listed: Arc<HashMap<VPath, Listed>>,
    act: Act,
    /// Those the user was told about, as they were then.
    accepted: Arc<Mutex<HashMap<VPath, Accepted>>>,
}

/// What `files` of the folder `dir` are, as far as the listing says.
pub(crate) fn listed<'a>(
    files: impl IntoIterator<Item = &'a TargetFile>,
    dir: &Path,
) -> HashMap<VPath, Listed> {
    let files = files.into_iter().filter_map(|file| {
        let path = local_vpath(&dir.join(&file.name)).ok()?;
        Some((path, Listed::of(file)))
    });
    files.collect()
}

impl AsShown {
    pub(crate) fn new(listed: Arc<HashMap<VPath, Listed>>, act: Act) -> Self {
        Self {
            listed,
            act,
            accepted: Arc::default(),
        }
    }

    /// `work`, if these are still the same files when it has prepared the job.
    pub(crate) async fn after<E: From<String> + From<Replaced>, P: Into<E>>(
        self,
        work: impl Future<Output = Result<Prepared, P>>,
        cancel: CancelToken,
    ) -> Result<Prepared, E> {
        let prepared = work.await.map_err(Into::into)?;
        self.check::<E>(cancel).await?;
        Ok(prepared)
    }

    async fn check<E: From<String> + From<Replaced>>(self, cancel: CancelToken) -> Result<(), E> {
        let act = self.act;
        let all = self.listed.len();
        let look = move || self.replaced(&cancel);
        let replaced = tokio::task::spawn_blocking(look)
            .await
            .map_err(|_| crate::dialog_job::NOT_STARTED.to_string())?;
        if replaced.is_empty() {
            return Ok(());
        }
        Err(E::from(Replaced(format!(
            "{} {}",
            what_happened(act, &replaced, all),
            what_now(act, all)
        ))))
    }

    /// Those that are not what the user knows of them, who is told now. What
    /// is gone is left for the plan to report. Blocking.
    fn replaced(&self, cancel: &CancelToken) -> Vec<(VPath, Listed, FileIdentity)> {
        let mut accepted = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
        let mut numbers = FileNumbers::default();
        let mut replaced = Vec::new();
        for (path, shown) in self.listed.iter() {
            if cancel.is_cancelled() {
                break;
            }
            let Some(now) = identity_of(path, &mut numbers) else {
                continue;
            };
            let same = match (accepted.get(path), self.act) {
                (Some(before), Act::Copy) => before.file.kind == now.kind,
                (Some(before), _) => before.file.is_what_was_accepted(&now, before.again),
                (None, Act::Copy) => shown.kind == EntryKind::Unknown || shown.kind == now.kind,
                (None, _) => shown.is(&now),
            };
            if !same {
                replaced.push((path.clone(), *shown, now));
            }
        }
        for (path, _, file) in &replaced {
            let again = accepted.contains_key(path);
            let file = *file;
            accepted.insert(path.clone(), Accepted { file, again });
        }
        replaced
    }
}

/// The first sentence: what is not as it was.
fn what_happened(act: Act, replaced: &[(VPath, Listed, FileIdentity)], all: usize) -> String {
    let cut = act == Act::PasteCut;
    let [(path, shown, now)] = replaced else {
        let some = replaced.len();
        return if cut {
            format!("{some} of the {all} items were replaced or changed since they were cut.")
        } else {
            format!(
                "{some} of the {all} items were replaced or changed since the panel showed them."
            )
        };
    };
    let name = name_for_title(path.inner().file_name().unwrap_or_default()).0;
    if shown.kind != now.kind {
        return match now.kind {
            EntryKind::Directory => {
                format!("\u{201c}{name}\u{201d} was replaced and is a folder now.")
            }
            EntryKind::Symlink => {
                format!("\u{201c}{name}\u{201d} was replaced and is a link now.")
            }
            EntryKind::File => {
                format!("\u{201c}{name}\u{201d} was replaced and is an ordinary file now.")
            }
            _ => format!("\u{201c}{name}\u{201d} was replaced and is a special file now."),
        };
    }
    // Without a time of creation the drive does not say which.
    match (now.created.is_none(), cut) {
        (true, true) => {
            format!("\u{201c}{name}\u{201d} was replaced or changed since it was cut.")
        }
        (true, false) => {
            format!("\u{201c}{name}\u{201d} was replaced or changed since the panel showed it.")
        }
        (false, true) => format!("\u{201c}{name}\u{201d} was replaced since it was cut."),
        (false, false) => {
            format!("\u{201c}{name}\u{201d} was replaced since the panel showed it.")
        }
    }
}

/// The second one: that nothing was done, and what the user can do.
/// `all`: how many there were.
fn what_now(act: Act, all: usize) -> &'static str {
    match act {
        Act::Copy => "Nothing was copied. Press Enter to copy what is there now, Esc to cancel.",
        Act::Move => "Nothing was moved. Press Enter to move what is there now, Esc to cancel.",
        Act::Rename => {
            "Nothing was renamed. Press Enter to rename what is there now, Esc to cancel."
        }
        Act::ChangeAttributes => {
            "Nothing was changed. Press Enter to change what is there now, Esc to cancel."
        }
        Act::PasteCut if all == 1 => {
            "Nothing was moved, and it is not cut any more. Cut it again to move the one that is \
             there now."
        }
        Act::PasteCut => {
            "Nothing was moved, and the items are not cut any more. Cut them again to move what is \
             there now."
        }
    }
}
