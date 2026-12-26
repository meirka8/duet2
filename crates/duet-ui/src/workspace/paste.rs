// SPDX-License-Identifier: MIT
//! Between Ctrl+V and its job being in the queue: a paste has no dialog that
//! could say that this takes a while and that Esc stops it, so a notice does.
//!
//! Each paste is a job of its own, also while an earlier one is prepared.
//! Refused are the same copy again (a key held down) and files that are cut
//! and on their way elsewhere. Esc gives up all that are not in the queue.
//!
//! The cut files stay cut, and on the clipboard, until their move is queued.
//! If another program has the focus by then, the clipboard is neither ours to
//! change nor known to us: it is emptied once Duet is active again.

use duet_platform::clipboard::FileClipboard;
use tokio::sync::oneshot;

use super::*;
use crate::as_shown::{Act, AsShown, Replaced};
use crate::dialog_job::{
    Gone, Handover, NoPlan, SAID_AFTER, checked, prepare, prepare_and_queue, stop_late,
};

pub(super) struct StartingPaste {
    seq: u64,
    kind: JobKind,
    sources: Vec<VPath>,
    dest: VPath,
    /// It has taken [`SAID_AFTER`].
    said: bool,
    /// The same was pasted again, and the user was told.
    refused: bool,
    /// Esc came when the job had been handed over: how many pastes it gave
    /// up. What became of this one is not known yet.
    given_up: Option<usize>,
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
            // Given up too: its job may be moving them.
            return sources.iter().any(|path| self.sources.contains(path));
        }
        self.given_up.is_none()
            && self.kind == kind
            && self.dest == *dest
            && self.sources == sources
    }
}

/// Marks the notice that a paste is being prepared.
struct PreparingPasteNotice;

/// Marks the notice that the same is being pasted already.
struct PastedAlreadyNotice;

/// What is said about `pastes`, which were given up in time. `all` that Esc
/// gave up at once: otherwise another one may have copied or moved something.
fn cancelled(pastes: &[JobKind], all: bool) -> Option<String> {
    Some(match (pastes, all) {
        ([], _) => return None,
        ([JobKind::Move], true) => "Move cancelled; nothing was moved.".into(),
        ([JobKind::Move], false) => "Move cancelled.".into(),
        ([_], true) => "Copy cancelled; nothing was copied.".into(),
        ([_], false) => "Copy cancelled.".into(),
        (_, true) => format!(
            "{} pastes cancelled; nothing was copied or moved.",
            pastes.len()
        ),
        (_, false) => format!("{} pastes cancelled.", pastes.len()),
    })
}

/// Why nothing is pasted.
struct NotPasted {
    /// Without what could not be done.
    message: String,
    /// Or `message` is all there is to say.
    whole: bool,
    /// The folder it goes to was replaced: the panel may not know yet.
    other_destination: bool,
    /// Files that were cut are not the ones that are there.
    replaced: bool,
}

impl From<String> for NotPasted {
    fn from(message: String) -> Self {
        Self {
            message,
            whole: false,
            other_destination: false,
            replaced: false,
        }
    }
}

impl From<NoPlan> for NotPasted {
    fn from(why: NoPlan) -> Self {
        match why {
            NoPlan::Because(why) => why.into(),
            NoPlan::DestinationGone {
                why, kind, gone, ..
            } => {
                let replaced = !matches!(gone, Gone::Nothing);
                let done = match kind {
                    JobKind::Move => "moved",
                    _ => "copied",
                };
                let mut message = format!("{why}. Nothing was {done}.");
                message.push_str(match gone {
                    Gone::Nothing => "",
                    Gone::OnOwnDisk => {
                        " Connect the drive again, or look at the panel, before you paste again."
                    }
                    _ => " The panel is being read again: look at it, then paste again.",
                });
                Self {
                    message,
                    whole: true,
                    other_destination: replaced,
                    replaced: false,
                }
            }
        }
    }
}

impl From<Replaced> for NotPasted {
    fn from(Replaced(message): Replaced) -> Self {
        Self {
            message,
            whole: false,
            other_destination: false,
            replaced: true,
        }
    }
}

impl Workspace {
    /// Copies or moves `sources`, those of the clipboard's `files` that are
    /// not there yet, into `dest`, the folder the panel shows: prepared off the
    /// UI thread and then put in the queue, as the copy/move dialog does.
    pub(super) fn start_paste(
        &mut self,
        kind: JobKind,
        files: FileClipboard,
        sources: Vec<VPath>,
        (dest, dest_shown): (VPath, Option<ShownFolder>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut starting = self.starting_pastes.iter_mut();
        if let Some(paste) = starting.find(|p| p.is_in_the_way_of(kind, &sources, &dest)) {
            // Once for a key held down.
            if !std::mem::replace(&mut paste.refused, true) {
                let message = if paste.given_up.is_some() {
                    "Duet may be moving these files already; nothing more was done."
                } else if paste.kind == JobKind::Move {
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
        // As with F6, what goes is a surprise in every other panel.
        let panel = files.cut.then(|| CutMarks::panel_of(cx, &sources));
        let handover = Handover::new().of_panel(panel.flatten());
        // Another file of the name, put there since, was not cut.
        let shown = files.cut.then(|| {
            let listed = CutMarks::listed(cx);
            let cut = sources
                .iter()
                .filter_map(|path| Some((path.clone(), *listed.get(path)?)));
            AsShown::new(Arc::new(cut.collect()), Act::PasteCut)
        });
        let resolver: Arc<dyn ConflictResolver> = self.conflict_resolver.clone();
        let work = {
            let cancel = handover.token().clone();
            let (sources, dest) = (sources.clone(), dest.clone());
            let work = prepare(kind, state_dir, resolver, None, move |fs| async move {
                let to = Target::from(&dest).starting_from(&dest, dest_shown);
                match kind {
                    JobKind::Move => plan_move(fs.as_ref(), &sources, to, options, &cancel).await,
                    _ => plan_copy(fs.as_ref(), &sources, to, options, &cancel).await,
                }
            });
            checked::<NotPasted, _>(shown, work, handover.token().clone())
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
            given_up: None,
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
                // Those given up in time are gone already.
                let mut starting = this.starting_pastes.iter();
                let Some(at) = starting.position(|paste| paste.seq == seq) else {
                    return;
                };
                let given_up = this.starting_pastes.remove(at).given_up;
                this.show_paste_notice(window, cx);
                let job = match outcome {
                    Ok(Ok(job)) => job,
                    Ok(Err(why)) => {
                        let message = if why.whole {
                            why.message
                        } else {
                            format!("Couldn't paste: {}", why.message)
                        };
                        this.push_pending_notice(NoticeLevel::Error, message, cx);
                        if why.other_destination {
                            this.paste_refused_until =
                                Some(cx.background_executor().now() + ENTER_HELD);
                            this.request_panel_refresh(cx);
                        }
                        if why.replaced {
                            // Nor compared with a later cut of the same path,
                            // which another program may make. The panel may
                            // not know of the new file, for that cut.
                            this.cut_is_over(files, marks, window, cx);
                            this.request_panel_refresh(cx);
                        }
                        return;
                    }
                    Err(_) => {
                        let message = crate::dialog_job::NOT_STARTED;
                        this.push_pending_notice(NoticeLevel::Error, message, cx);
                        return;
                    }
                };
                // Esc came after the job was handed over.
                if let Some(pastes) = given_up {
                    let Some((level, message)) = stop_late(&this.queue, job) else {
                        // It never ran.
                        if let Some(message) = cancelled(&[kind], pastes == 1) {
                            this.push_pending_notice(NoticeLevel::Warning, message, cx);
                        }
                        return;
                    };
                    this.push_pending_notice(level, message, cx);
                }
                if files.cut {
                    this.cut_is_over(files, marks, window, cx);
                }
            });
        })
        .detach();
    }

    /// The move of the cut `files` is queued, or refused as others have their
    /// place: they are not cut any more, and off the clipboard, unless the
    /// user has put something else there since the marks were `marks`.
    fn cut_is_over(
        &mut self,
        files: FileClipboard,
        marks: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if CutMarks::generation(cx) == marks {
            CutMarks::clear(cx);
        }
        self.pasted_cuts.push(files);
        self.take_pasted_cuts_off_the_clipboard(window, cx);
        cx.notify();
    }

    /// Only while the window is active: without the focus, Wayland ignores
    /// what we put on the clipboard and doesn't tell us what others do, and
    /// asking them for it holds up the UI thread. Called again when the
    /// window becomes active.
    pub(super) fn take_pasted_cuts_off_the_clipboard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pasted_cuts.is_empty() || !window.is_window_active() {
            return;
        }
        let pasted = std::mem::take(&mut self.pasted_cuts);
        if clipboard::read_files(cx).is_some_and(|files| pasted.contains(&files)) {
            clipboard::clear(cx);
            cx.notify();
        }
    }

    /// Esc with nothing else to do: no paste that is still being prepared
    /// goes into the queue. Whether there was one.
    pub(crate) fn give_up_pastes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let going_on = |paste: &&StartingPaste| paste.given_up.is_none();
        let pastes = self.starting_pastes.iter().filter(going_on).count();
        if pastes == 0 {
            return false;
        }
        let mut in_time = Vec::new();
        self.starting_pastes.retain_mut(|paste| {
            if paste.given_up.is_some() {
                return true;
            }
            if paste.handover.give_up() {
                in_time.push(paste.kind);
                return false;
            }
            // What becomes of it is said once that is known.
            paste.given_up = Some(pastes);
            paste.refused = false;
            true
        });
        if let Some(message) = cancelled(&in_time, in_time.len() == pastes) {
            self.push_pending_notice(NoticeLevel::Warning, message, cx);
        }
        self.show_paste_notice(window, cx);
        true
    }

    /// Says that a paste is being prepared, if that has taken a while, or
    /// takes the notice down.
    fn show_paste_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pastes = self.starting_pastes.iter();
        let pastes: Vec<_> = pastes.filter(|paste| paste.given_up.is_none()).collect();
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
