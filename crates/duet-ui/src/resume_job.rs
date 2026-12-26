// SPDX-License-Identifier: MIT
//! Going on with a job that was interrupted (FR-OPS-07): the half of
//! [`crate::recovery_dialog`]'s Enter that is on the core runtime.
//!
//! A job that copies out of archives (T-6.1.10) reads the very ones it was
//! planned for: they are opened first and held open ([`Interrupted::pin`]),
//! then the rest is planned, and the new job runs on the same router. Any other
//! job runs on the local disk, as it did.
//!
//! **Passwords** are asked for on the way, as Duet forgot them with the last
//! run: one for an archive whose list of files is encrypted, at once, as
//! nothing can be done without; one for files only after the user was told how
//! many there are ([`Tell::Locked`]), as the others can be copied without.
//!
//! **Giving up.** The interrupted job is ours while this runs, and nobody else's.
//! It is given back before the dialog hears of the end, or "Discard" would find it
//! in use. While an archive is opened or the user is asked, giving up ends this at
//! once; while the rest is planned, which removes partial files, only after it.
//! Whether the new job gets into the queue is decided by the [`Handover`].

use std::path::PathBuf;
use std::sync::Arc;

use duet_ops::{ConflictResolver, Interrupted, JobId, Plan, QueueManager, ResumeError};
use duet_types::VPath;
use duet_vfs::{FileSystem, LocalFs, Vfs};
use tokio::sync::{mpsc, oneshot};

use crate::archives::{
    Archives, Destination, OpenError, OpenTicket, PasswordNeed, ToUnlock, Unlocked, Why,
    WithTheWork,
};
use crate::copy_move_dialog::JOB_CONCURRENCY;
use crate::copy_out::makes_a_file;
use crate::dialog_job::Handover;
use crate::drive_menu::step_paths;
use crate::location::shown_path;
use crate::recovery_dialog::{Settled, not_resolved, not_resumed, not_taken, take};

/// What the dialog hears while the job is prepared.
#[allow(clippy::large_enum_variant)] // a few per job
pub(crate) enum Tell {
    /// An archive is being opened.
    Opening(OpenTicket),
    /// What is left to do is being looked at.
    Preparing,
    /// This password is needed; the answer says how the question ended.
    Password {
        need: PasswordNeed,
        what: ToUnlock,
        answer: oneshot::Sender<Result<Unlocked, OpenError>>,
    },
    /// Some files are left out for want of a password, unless the user has one.
    Locked(Locked, oneshot::Sender<Go>),
}

/// The files of the job that are left out for want of a password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Locked {
    pub(crate) files: usize,
    /// There is no other file left to copy.
    pub(crate) nothing_else: bool,
}

/// What the user says to [`Tell::Locked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Go {
    WithoutThem,
    ToThePassword,
}

/// Why the job stays in the list: what to tell the user, if he does not know.
pub(crate) type Stays = Option<String>;

/// The plan, and what it runs on.
struct Rest {
    plan: Plan,
    fs: Arc<dyn FileSystem>,
}

pub(crate) struct Resume {
    pub(crate) job: JobId,
    pub(crate) archives: Archives,
    pub(crate) queue: Arc<QueueManager>,
    pub(crate) state_dir: PathBuf,
    pub(crate) resolver: Arc<dyn ConflictResolver>,
    pub(crate) handover: Handover,
    /// Ends once the user gives it up.
    pub(crate) given_up: oneshot::Receiver<()>,
    pub(crate) tell: mpsc::UnboundedSender<Tell>,
}

/// Whether all that `plan` reads and writes is on the local disk.
pub(crate) fn is_local(plan: &Plan) -> bool {
    let is_local = |path: &VPath| path.mount().is_local();
    let mut paths = plan.steps.iter().flat_map(step_paths);
    plan.containers.is_empty() && paths.all(is_local)
}

impl Resume {
    /// Puts the rest of the job into the queue. `done` hears about it, unless it was
    /// given up; `later`, of a problem that shows only after that.
    pub(crate) async fn run(
        mut self,
        done: oneshot::Sender<Result<Settled, Stays>>,
        later: oneshot::Sender<String>,
    ) {
        #[cfg(test)]
        self.handover.pass_gate().await;
        let interrupted = match take(self.job, &self.state_dir).await {
            Ok(interrupted) => interrupted,
            Err(e) => {
                let _ = done.send(not_taken(&e).map(Settled::with).map_err(Some));
                return;
            }
        };
        let rest = match self.rest_of(&interrupted).await {
            Ok(rest) => rest,
            Err(why) => {
                // Given back first: "Discard" can be what comes next.
                drop(interrupted);
                let _ = done.send(Err(why));
                return;
            }
        };
        if !self.handover.hand_over() {
            return;
        }
        if rest.plan.steps.is_empty() {
            // Every dangling step had in fact finished; only its
            // `Completion` record was lost with the process.
            let reason = "nothing left to resume: every interrupted step had already taken effect";
            let resolved = interrupted
                .resolve(reason)
                .map(|()| Settled::default())
                .map_err(|e| Some(not_resolved(&e)));
            let _ = done.send(resolved);
            return;
        }
        let (_, closed) = self.queue.enqueue_resumed(
            interrupted,
            rest.plan,
            0,
            rest.fs,
            self.state_dir,
            JOB_CONCURRENCY,
            Some(self.resolver),
        );
        // It can wait behind others for long: the dialog does not. (What
        // was left behind the resumed job reports itself.)
        let _ = done.send(Ok(Settled {
            notice: None,
            goes_on: true,
        }));
        if let Ok(Err(e)) = closed.await {
            let _ = later.send(not_resolved(&e));
        }
    }

    /// `prepare_resume` (T-10.2.1), not a bare `plan_from_recovery`: it removes the
    /// interrupted attempt's orphaned partials (the resumed copies stage through
    /// fresh names, so nothing else ever would), leaves out the steps whose effect
    /// already made it to disk before the crash, and re-gates anything that depended
    /// on a step the journal recorded as failed. A folder of the job that is away, an
    /// archive that is another one, or a partial that cannot be removed, aborts before
    /// anything is enqueued or resolved: the job stays in the list.
    async fn rest_of(&mut self, interrupted: &Interrupted) -> Result<Rest, Stays> {
        let refused = |e: &ResumeError| Some(not_resumed(interrupted.report(), e));
        if is_local(&interrupted.report().plan) {
            let resume = interrupted.prepare_resume(&LocalFs).await;
            return Ok(Rest {
                plan: resume.map_err(|e| refused(&e))?.plan,
                fs: Arc::new(LocalFs),
            });
        }
        let pinned = self.pin(interrupted).await?;
        loop {
            let _ = self.tell.send(Tell::Preparing);
            // (Again after a password: the files it opens are planned now.)
            let resume = interrupted.prepare_resume(&pinned).await;
            let plan = resume.map_err(|e| refused(&e))?.plan;
            if self.goes_without_locked(&plan, &pinned).await? {
                let fs = Arc::new(pinned);
                return Ok(Rest { plan, fs });
            }
        }
    }

    /// The archives the job reads from, held open; asks for the password of one that
    /// cannot be listed without.
    async fn pin(&mut self, interrupted: &Interrupted) -> Result<Vfs, Stays> {
        // Open until the job has it too, or it would be read twice.
        let mut _opened = None;
        loop {
            let ticket = WithTheWork::default();
            let _ = self.tell.send(Tell::Opening(ticket.0.clone()));
            let options = ticket.0.for_a_job().unwrap_or_default();
            let pinned = tokio::select! {
                biased;
                _ = &mut self.given_up => return Err(None),
                pinned = interrupted.pin(self.archives.vfs(), options) => pinned,
            };
            let error = match pinned {
                Ok(pinned) => return Ok(pinned),
                Err(error) => error,
            };
            let need = match &error {
                ResumeError::Unopened { error, .. } => PasswordNeed::of(error),
                _ => None,
            };
            let file = need.as_ref().and_then(|need| need.at.mount().parent());
            let (Some(file), Some(need)) = (file.cloned(), need.clone()) else {
                return Err(Some(not_resumed(interrupted.report(), &error)));
            };
            let what = ToUnlock::Open(Destination::Container(file.clone()));
            match self.ask(need, what).await? {
                Ok(unlocked) => _opened = Some(unlocked),
                // (Nothing is said where the user cancelled.)
                Err(e) => return Err(e.message(&shown_path(&file))),
            }
        }
    }

    /// How the question for this password ended.
    async fn ask(
        &mut self,
        need: PasswordNeed,
        what: ToUnlock,
    ) -> Result<Result<Unlocked, OpenError>, Stays> {
        let (answer, answered) = oneshot::channel();
        let _ = self.tell.send(Tell::Password { need, what, answer });
        tokio::select! {
            biased;
            _ = &mut self.given_up => Err(None),
            answered = answered => Ok(answered.unwrap_or(Err(OpenError::Cancelled))),
        }
    }

    /// Whether `plan` is what the user wants: no file is left out for want of a
    /// password, or he goes on without them. If not, he has given one.
    async fn goes_without_locked(&mut self, plan: &Plan, pinned: &Vfs) -> Result<bool, Stays> {
        loop {
            let Some(at) = plan.password_protected_files().next().cloned() else {
                return Ok(true);
            };
            let locked = Locked {
                files: plan.password_protected(),
                nothing_else: !plan.steps.iter().any(makes_a_file),
            };
            let (says, said) = oneshot::channel();
            let _ = self.tell.send(Tell::Locked(locked, says));
            let said = tokio::select! {
                biased;
                _ = &mut self.given_up => return Err(None),
                said = said => said,
            };
            match said {
                Ok(Go::WithoutThem) => return Ok(true),
                Ok(Go::ToThePassword) => {}
                Err(_) => return Err(None),
            }
            let mut pins = pinned.pins().iter();
            let Some(lease) = pins.find(|lease| lease.id() == at.mount()).cloned() else {
                return Ok(true);
            };
            let need = PasswordNeed {
                at: at.clone(),
                why: Why::Missing,
            };
            // Given up, the files are still locked, and the user still has the choice.
            let asked = self.ask(need, ToUnlock::Copy { at, lease }).await?;
            if asked.is_ok() {
                return Ok(false);
            }
        }
    }
}
