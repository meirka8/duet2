// SPDX-License-Identifier: MIT
//! Between Ctrl+V and its job being in the queue: a paste has no dialog that
//! could say that this takes a while and that Esc stops it, so a notice does.
//!
//! Each paste is a job of its own, also while an earlier one is prepared.
//! Refused are the same copy again (a key held down) and files that are cut
//! and on their way elsewhere. Esc gives up all that are not in the queue.
//!
//! The cut files stay cut, and on the clipboard, until their move is queued.

use duet_platform::clipboard::FileClipboard;
use tokio::sync::oneshot;

use super::*;
use crate::dialog_job::{Handover, SAID_AFTER, prepare, prepare_and_queue, stop_late};

pub(super) struct StartingPaste {
    seq: u64,
    kind: JobKind,
    sources: Vec<VPath>,
    dest: VPath,
    /// It has taken [`SAID_AFTER`].
    said: bool,
    /// The same was pasted again, and the user was told.
    refused: bool,
    handover: Handover,
    /// The work stops once this is gone, if it is waiting for something.
    _wanted: oneshot::Sender<()>,
    _timer: gpui::Task<()>,
    _quit: gpui::Subscription,
}

impl StartingPaste {
    /// Whether a paste of `sources` into `dest` cannot go on beside this one.
    fn is_in_the_way_of(&self, kind: JobKind, sources: &[VPath], dest: &VPath) -> bool {
        if self.kind == JobKind::Move {
            return sources.iter().any(|path| self.sources.contains(path));
        }
        self.kind == kind && self.dest == *dest && self.sources == sources
    }
}

/// Marks the notice that a paste is being prepared.
struct PreparingPasteNotice;

/// Marks the notice that the same is being pasted already.
struct PastedAlreadyNotice;

/// What is said about `pastes`, which Esc gave up in time.
fn cancelled(pastes: &[JobKind]) -> Option<String> {
    Some(match pastes {
        [] => return None,
        [JobKind::Move] => "Move cancelled; nothing was moved.".into(),
        [_] => "Copy cancelled; nothing was copied.".into(),
        _ => format!(
            "{} pastes cancelled; nothing was copied or moved.",
            pastes.len()
        ),
    })
}

impl Workspace {
    /// Copies or moves `sources`, those of the clipboard's `files` that are
    /// not there yet, into `dest`: prepared off the UI thread and then put in
    /// the queue, as the copy/move dialog does.
    pub(super) fn start_paste(
        &mut self,
        kind: JobKind,
        files: FileClipboard,
        sources: Vec<VPath>,
        dest: VPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut starting = self.starting_pastes.iter_mut();
        if let Some(paste) = starting.find(|p| p.is_in_the_way_of(kind, &sources, &dest)) {
            // Once for a key held down.
            if !std::mem::replace(&mut paste.refused, true) {
                let message = if paste.kind == JobKind::Move {
                    "The move of these files is still being prepared; nothing more was done. Esc \
                     cancels it."
                } else {
                    "This copy is still being prepared; nothing more was done. Esc cancels it."
                };
                #[cfg(test)]
                self.told.push(message.to_string());
                window.push_notification(toast::info(message).id::<PastedAlreadyNotice>(), cx);
            }
            return;
        }
        let Some(state_dir) = self.state_dir.clone() else {
            self.push_pending_notice(NoticeLevel::Error, crate::dialog_job::NO_STATE_DIR, cx);
            return;
        };
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Skip,
            ..PlanOptions::default()
        };
        let handover = Handover::new();
        let resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let work = {
            let cancel = handover.token().clone();
            let (sources, dest) = (sources.clone(), dest.clone());
            prepare(kind, state_dir, resolver, None, move |fs| async move {
                match kind {
                    JobKind::Move => {
                        plan_move(fs.as_ref(), &sources, &dest, options, &cancel).await
                    }
                    _ => plan_copy(fs.as_ref(), &sources, &dest, options, &cancel).await,
                }
            })
        };
        let (wanted, given_up) = oneshot::channel();
        self.dialogs_prepared += 1;
        let seq = self.dialogs_prepared;
        let timer = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SAID_AFTER).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(paste) = this.starting_pastes.iter_mut().find(|p| p.seq == seq) {
                    paste.said = true;
                    this.show_paste_notice(window, cx);
                }
            });
        });
        self.starting_pastes.push(StartingPaste {
            seq,
            kind,
            sources,
            dest,
            said: false,
            refused: false,
            _wanted: wanted,
            _timer: timer,
            _quit: handover.given_up_at_quit(cx),
            handover: handover.clone(),
        });
        self.show_paste_notice(window, cx);
        let queue = self.queue.clone();
        let rx = prepare_and_queue(&self.tokio_handle, queue, handover, given_up, work);
        let marks = CutMarks::generation(cx);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let before = this.starting_pastes.len();
                this.starting_pastes.retain(|paste| paste.seq != seq);
                let given_up = this.starting_pastes.len() == before;
                this.show_paste_notice(window, cx);
                let job = match outcome {
                    Ok(Ok(job)) => job,
                    _ if given_up => return,
                    Ok(Err(message)) => {
                        let message = format!("Couldn't paste: {message}");
                        this.push_pending_notice(NoticeLevel::Error, message, cx);
                        return;
                    }
                    Err(_) => {
                        let message = crate::dialog_job::NOT_STARTED;
                        this.push_pending_notice(NoticeLevel::Error, message, cx);
                        return;
                    }
                };
                // Esc came after the job was handed over.
                if given_up {
                    let Some((level, message)) = stop_late(&this.queue, job) else {
                        // It never ran.
                        if let Some(message) = cancelled(&[kind]) {
                            this.push_pending_notice(NoticeLevel::Warning, message, cx);
                        }
                        return;
                    };
                    this.push_pending_notice(level, message, cx);
                }
                if files.cut {
                    this.cut_is_pasted(&files, marks, cx);
                }
            });
        })
        .detach();
    }

    /// The move of the cut `files` is queued: they are not cut any more, and
    /// off the clipboard, unless the user has put something else there since
    /// the marks were `marks`.
    fn cut_is_pasted(&mut self, files: &FileClipboard, marks: u64, cx: &mut Context<Self>) {
        if clipboard::read_files(cx).as_ref() == Some(files) {
            clipboard::clear(cx);
        } else if CutMarks::generation(cx) == marks {
            CutMarks::clear(cx);
        }
        cx.notify();
    }

    /// Esc with nothing else to do: no paste that is still being prepared
    /// goes into the queue. Whether there was one.
    pub(crate) fn give_up_pastes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let pastes = std::mem::take(&mut self.starting_pastes);
        if pastes.is_empty() {
            return false;
        }
        let in_time = pastes.iter().filter(|paste| paste.handover.give_up());
        let in_time: Vec<JobKind> = in_time.map(|paste| paste.kind).collect();
        // What becomes of the others is said once it is known.
        if let Some(message) = cancelled(&in_time) {
            self.push_pending_notice(NoticeLevel::Warning, message, cx);
        }
        self.show_paste_notice(window, cx);
        true
    }

    /// Says that a paste is being prepared, if that has taken a while, or
    /// takes the notice down.
    fn show_paste_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pastes = &self.starting_pastes;
        let text = pastes
            .iter()
            .any(|paste| paste.said)
            .then(|| match pastes.as_slice() {
                [paste] if paste.kind == JobKind::Move => {
                    "Preparing the move\u{2026} (Esc cancels)".to_string()
                }
                [_] => "Preparing the copy\u{2026} (Esc cancels)".to_string(),
                _ => format!(
                    "Preparing {} pastes\u{2026} (Esc cancels them all)",
                    pastes.len()
                ),
            });
        if text == self.paste_notice {
            return;
        }
        match &text {
            Some(text) => {
                let notice = toast::going_on(text.clone()).id::<PreparingPasteNotice>();
                window.push_notification(notice, cx);
            }
            None => window.remove_notification::<PreparingPasteNotice>(cx),
        }
        self.paste_notice = text;
    }
}
