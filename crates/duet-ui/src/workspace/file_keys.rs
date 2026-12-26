// SPDX-License-Identifier: MIT
//! Between a file key (F5, F8, Ctrl+A, ...) and what comes of it.
//!
//! Some dialogs need a read first, and the user goes on meanwhile. What was
//! shown when the key was pressed is remembered ([`ShownThen`]): the dialog
//! opens only if the user is still there, a second file key waits, Esc gives
//! up, and an Enter typed ahead is neither the answer nor for the panel.
//! After it, files on their way out are not deleted again ([`GoingFiles`]).

use crate::delete_dialog::Listed;

use super::*;

/// What a panel showed when a file key was pressed.
#[derive(Clone)]
pub(super) struct ShownThen {
    pub(super) table: gpui::WeakEntity<FileTable>,
    pub(super) listing: file_table::MenuListing,
    pub(super) since: std::time::Instant,
    /// What the user was at: the panel, the keyboard's place, the entry
    /// under the cursor and what the key was for.
    pub(super) side: PanelSide,
    pub(super) focused: Option<FocusHandle>,
    pub(super) cursor: Option<String>,
    pub(super) names: std::collections::HashSet<String>,
    /// Enter came while the dialog was on its way: see
    /// [`Workspace::enter_is_early`].
    pub(super) early_enter: bool,
}

impl ShownThen {
    pub(super) fn of(
        workspace: &Workspace,
        table: &Entity<FileTable>,
        window: &Window,
        cx: &mut App,
    ) -> Self {
        let state = table.read(cx).state().clone();
        let listing = state.update(cx, |state, cx| {
            file_table::MenuListing::of(state.delegate(), cx)
        });
        let (cursor, names) = Self::pointed_at(table, cx);
        Self {
            table: table.downgrade(),
            listing,
            since: cx.background_executor().now(),
            side: workspace.focused_panel_side(window, cx),
            focused: window.focused(cx),
            cursor,
            names,
            early_enter: false,
        }
    }

    fn pointed_at(
        table: &Entity<FileTable>,
        cx: &App,
    ) -> (Option<String>, std::collections::HashSet<String>) {
        let table = table.read(cx);
        (table.cursor_key(cx), table.file_targets(cx).keys())
    }

    /// Whether the user is still where they pressed the key. If not, a
    /// dialog opening now would come in the way of what they do, and take
    /// an Enter meant for something else.
    pub(super) fn is_untouched(&self, workspace: &Workspace, window: &Window, cx: &App) -> bool {
        let Some(table) = self.table.upgrade() else {
            return false;
        };
        // The palette, when the command came from there, has given the
        // keyboard back to the panel by now.
        let same_place =
            window.focused(cx) == self.focused || table.focus_handle(cx).is_focused(window);
        same_place
            && workspace.focused_panel_side(window, cx) == self.side
            && Self::pointed_at(&table, cx) == (self.cursor.clone(), self.names.clone())
    }

    /// Whether the user has had the time to go on to something else.
    pub(super) fn is_late(&self, cx: &App) -> bool {
        cx.background_executor().now() >= self.since + crate::delete_dialog::LATE
    }

    /// Whether a panel of `workspace` shows it still.
    pub(super) fn is_shown(&self, workspace: &Workspace, cx: &App) -> bool {
        let tabs = [&workspace.left_panel, &workspace.right_panel];
        let mut tabs = tabs
            .map(|panel| panel.read(cx).active_table().downgrade())
            .into_iter();
        tabs.any(|table| table == self.table) && self.listing.is_current(cx)
    }
}

/// See `Workspace::preparing_dialog`.
pub(super) struct PreparingDialog {
    pub(super) seq: u64,
    pub(super) shown: ShownThen,
    /// What is being read, for the notice: a name, unless there are several.
    pub(super) what: Option<String>,
    /// When a key was last told to wait for it.
    pub(super) told: Option<std::time::Instant>,
}

/// A delete without a confirmation that is not in the queue yet: it is
/// being planned, and may still have to ask about write-protected files.
pub(super) struct StartingDelete {
    pub(super) seq: u64,
    pub(super) targets: Vec<VPath>,
    pub(super) shown: ShownThen,
    pub(super) handover: crate::dialog_job::Handover,
    pub(super) _quit: gpui::Subscription,
}

/// What F8 is about, from the key press to the job.
pub(super) struct DeleteOf {
    pub(super) targets: Vec<VPath>,
    /// What the panel showed of each: that is what the user chose.
    pub(super) listed: Arc<HashMap<VPath, Listed>>,
    pub(super) permanent: bool,
    pub(super) permanent_forced: bool,
    pub(super) flat: Option<crate::flat_source::FlatSource>,
    /// See [`crate::own_removals::started_from`].
    pub(super) panel: Option<gpui::EntityId>,
    /// `confirm_delete = "never"`: a folder with something in it is nothing
    /// to ask about, whatever else is.
    pub(super) full_unsaid: bool,
}

/// Why [`Workspace::ask_after_all`] cannot ask: another dialog is open, the
/// listing has changed, or the user has gone on.
pub(super) const WRITE_PROTECTED: [&str; 3] = [
    "Nothing was deleted: the selection includes write-protected files, and another dialog is open.",
    "Nothing was deleted: the selection includes write-protected files, and the listing has \
     changed.",
    "Nothing was deleted: the selection includes write-protected files, and the cursor, the marks \
     or the active panel changed before the question could open.",
];
pub(super) const NOT_AS_SHOWN: [&str; 3] = [
    "Nothing was deleted: the files are not the ones the panel showed, and another dialog is open.",
    "Nothing was deleted: the files were not the ones the panel showed. Press the key again.",
    "Nothing was deleted: the files are not the ones the panel showed, and the cursor, the marks \
     or the active panel changed before the question could open.",
];

/// That `going` of `all` marked files are left out of a delete.
pub(super) fn some_going(going: usize, all: usize) -> Option<String> {
    match going {
        0 => None,
        1 => Some(format!(
            "1 of {all} marked items is already being deleted or moved."
        )),
        _ => Some(format!(
            "{going} of {all} marked items are already being deleted or moved."
        )),
    }
}

/// Files a job in the queue deletes or moves away: until the panel has read
/// its folder again they are there to be seen, but not to be deleted again.
pub(super) struct GoingFiles {
    pub(super) job: JobId,
    pub(super) paths: std::collections::HashSet<VPath>,
}

/// A read that takes longer than this has a refused key say why.
const PREPARING_IS_SLOW: Duration = Duration::from_millis(300);

/// Esc came in time for a delete that asks nothing.
pub(super) const DELETE_CANCELLED: &str = "Delete cancelled; nothing was deleted.";

/// The user went on before a dialog could open.
pub(super) const PANEL_CHANGED: &str =
    "The panel changed before the dialog opened; nothing was done. Press the key again.";

/// Marks the notice of [`Workspace::file_key_refused`].
struct StillPreparingNotice;

impl Workspace {
    /// A dialog (or the viewer) opens: the one that was being prepared does
    /// not ([`Self::replace_prepared`]).
    pub(super) fn show_dialog<T>(
        &mut self,
        slot: fn(&mut Self) -> &mut Option<T>,
        dialog: T,
        cx: &mut Context<Self>,
    ) {
        self.replace_prepared(cx);
        *slot(self) = Some(dialog);
        cx.notify();
    }

    /// Whether a file key does nothing now: a dialog is open, something
    /// covers the panels, or a dialog is on its way for what the panel in use
    /// still shows. Dialogs do not stack. The
    /// other panel is free, and when the read takes long the key says so.
    pub(super) fn file_key_refused(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.a_dialog_is_open() || self.an_overlay_is_open() {
            return true;
        }
        let table = self.table_on(self.focused_panel_side(window, cx), cx);
        if table.read(cx).is_leaving() {
            return table.update(cx, |table, cx| table.tell_still_reading(window, cx));
        }
        let Some(preparing) = &mut self.preparing_dialog else {
            return false;
        };
        if preparing.shown.table != table.downgrade() || !preparing.shown.listing.is_current(cx) {
            return false;
        }
        let now = cx.background_executor().now();
        let slow = now.saturating_duration_since(preparing.shown.since) >= PREPARING_IS_SLOW;
        let last = preparing.told;
        if slow {
            preparing.told = Some(now);
        }
        // Once per key held down.
        if slow
            && last.is_none_or(|last| {
                now.saturating_duration_since(last) > crate::file_table::KEY_HELD
            })
        {
            let message = match &preparing.what {
                Some(name) => format!(
                    "Still reading \u{201c}{}\u{201d}; nothing was done. Esc gives up.",
                    crate::location::escape_for_display(name)
                ),
                None => {
                    "Still reading the selected items; nothing was done. Esc gives up.".to_string()
                }
            };
            #[cfg(test)]
            self.told.push(message.clone());
            window.push_notification(toast::info(message).id::<StillPreparingNotice>(), cx);
        }
        true
    }

    /// Enter in the panel while a dialog for it is on its way: typed ahead,
    /// it was meant for the dialog, not to open the file under the cursor.
    /// The dialog asks for another one.
    pub(super) fn enter_is_early(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.a_dialog_is_open() {
            return false;
        }
        if self
            .enter_held_until
            .is_some_and(|until| cx.background_executor().now() < until)
        {
            return true;
        }
        if !self.file_key_refused(window, cx) {
            return false;
        }
        if let Some(preparing) = &mut self.preparing_dialog {
            preparing.shown.early_enter = true;
        }
        true
    }

    /// A dialog (or the viewer) opens now, or is about to be prepared: it
    /// takes the place of one still being prepared, for the other panel or
    /// for a listing that is gone, so that two are never open together. The
    /// user is told: they may take that one for done.
    pub(super) fn replace_prepared(&mut self, cx: &mut Context<Self>) {
        let Some(preparing) = self.preparing_dialog.take() else {
            return;
        };
        self.nothing_goes(cx);
        let message = match preparing.what {
            Some(name) => format!(
                "Cancelled the dialog for \u{201c}{}\u{201d}; nothing was done.",
                crate::location::escape_for_display(&name)
            ),
            None => "Cancelled the dialog for the selected items; nothing was done.".into(),
        };
        self.push_pending_notice(NoticeLevel::Warning, message, cx);
    }

    /// Esc: the dialog being prepared does not open, or the deletes about
    /// to start do not. Whether there was one for what a panel still
    /// shows; any other opens nothing anyway, and the key is not for it.
    pub(super) fn give_up_preparing(&mut self, cx: &mut Context<Self>) -> bool {
        let shown = self
            .preparing_dialog
            .as_ref()
            .is_some_and(|preparing| preparing.shown.is_shown(self, cx));
        if shown {
            self.preparing_dialog = None;
            self.nothing_goes(cx);
            return true;
        }
        let starting = std::mem::take(&mut self.starting_deletes);
        let (stop, go_on): (Vec<_>, Vec<_>) = starting
            .into_iter()
            .partition(|delete| delete.shown.is_shown(self, cx));
        self.starting_deletes = go_on;
        let mut cancelled = false;
        for delete in &stop {
            cancelled |= delete.handover.give_up();
        }
        // The rest had been handed over: what becomes of those is said once
        // it is known.
        if cancelled {
            self.push_pending_notice(NoticeLevel::Warning, DELETE_CANCELLED, cx);
        }
        if !stop.is_empty() {
            self.nothing_goes(cx);
        }
        !stop.is_empty()
    }

    /// The files a delete or a move was asked for stay: no panel expects the
    /// cursor on the next one ([`FileTable::expect_next`]).
    pub(super) fn nothing_goes(&mut self, cx: &mut Context<Self>) {
        for panel in [self.left_panel.clone(), self.right_panel.clone()] {
            let table = panel.read(cx).active_table().clone();
            table.update(cx, |table, cx| table.expect_nothing(cx));
        }
    }

    /// What a dialog for `shown` needs is about to be read off the UI
    /// thread, from `what`; [`Self::prepared_dialog_may_open`] takes the
    /// number.
    pub(super) fn prepare_dialog(
        &mut self,
        shown: ShownThen,
        what: Option<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.replace_prepared(cx);
        self.dialogs_prepared += 1;
        let seq = self.dialogs_prepared;
        self.preparing_dialog = Some(PreparingDialog {
            seq,
            shown,
            what,
            told: None,
        });
        seq
    }

    /// What dialog `seq` needs is there: what it was asked for, if that is
    /// still wanted and shown, and no other dialog is open.
    pub(super) fn take_prepared(&mut self, seq: u64, cx: &mut Context<Self>) -> Option<ShownThen> {
        // Given up, or another took its place.
        let preparing = self.preparing_dialog.take_if(|p| p.seq == seq)?;
        if !preparing.shown.is_shown(self, cx) {
            self.nothing_goes(cx);
            self.push_pending_notice(NoticeLevel::Warning, PANEL_CHANGED, cx);
            return None;
        }
        if self.a_dialog_is_open() {
            // One that no key asked for: a conflict, a job's report.
            self.nothing_goes(cx);
            self.push_pending_notice(
                NoticeLevel::Warning,
                "Another dialog opened first; nothing was done.",
                cx,
            );
            return None;
        }
        Some(preparing.shown)
    }

    /// Whether a dialog for `shown` may open now: not when the user has
    /// gone on to something else, which is said.
    pub(super) fn dialog_still_fits(
        &mut self,
        shown: &ShownThen,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let fits = shown.is_untouched(self, window, cx);
        if !fits {
            self.nothing_goes(cx);
            self.push_pending_notice(NoticeLevel::Warning, PANEL_CHANGED, cx);
        }
        fits
    }

    /// The user confirmed that `targets` go, and `job` was queued for it: see
    /// [`FileTable::accept_cursor_on`] and [`Self::going_files`].
    pub(crate) fn files_go(&mut self, targets: &[VPath], job: JobId, cx: &mut Context<Self>) {
        for panel in [self.left_panel.clone(), self.right_panel.clone()] {
            let table = panel.read(cx).active_table().clone();
            table.update(cx, |table, cx| table.accept_cursor_on(targets, cx));
        }
        self.files_going.push(GoingFiles {
            job,
            paths: targets.iter().cloned().collect(),
        });
    }

    /// F8 leaves some marked files out and opens no dialog that says so.
    pub(super) fn tell_some_going(&mut self, some_going: Option<String>, cx: &mut Context<Self>) {
        if let Some(message) = some_going {
            self.push_pending_notice(NoticeLevel::Warning, message, cx);
        }
    }

    /// The files on their way out, for a panel whose listing was read at
    /// `since`: a job deletes or moves them, or did after that.
    pub(super) fn going_files(
        &mut self,
        since: duet_types::Timestamp,
    ) -> std::collections::HashSet<VPath> {
        let queue = self.queue.clone();
        self.files_going.retain(|files| {
            let goes = |job: &duet_ops::Job| match &job.state {
                duet_ops::JobState::Terminal { outcome, report } => {
                    matches!(
                        outcome,
                        JobOutcome::Completed | JobOutcome::CompletedWithSkips
                    ) && report.finished_at.is_some_and(|at| at >= since)
                }
                _ => true,
            };
            queue.with_job(files.job, goes).unwrap_or(false)
        });
        let going = self.files_going.iter().flat_map(|files| &files.paths);
        let starting = self.starting_deletes.iter().flat_map(|d| &d.targets);
        going.chain(starting).cloned().collect()
    }
}
