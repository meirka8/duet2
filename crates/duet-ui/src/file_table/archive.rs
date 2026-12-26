// SPDX-License-Identifier: MIT
//! A tab and archives: opening one, standing in it, following its changes
//! and leaving it (T-6.1.1, T-6.1.2). `crate::archives` does the reading.
//!
//! **Open first, then go.** The tab keeps showing what it showed, cursor
//! and history untouched, until the archive is open and listed
//! ([`FileTable::travel`]); a failure or Esc leaves it there. Only a tab
//! that has nothing else to show (a new tab, or the history stepping to an
//! archive that is gone) goes to the folder holding the archive instead.
//!
//! **In the archive** the tab holds a lease on it (`FileTable::mount`), and
//! every listing, branch view and viewer reads through that lease: one
//! version of the archive, whatever happens to the file meanwhile.
//!
//! **Following changes.** The panel's watch is on the folder holding the
//! (outermost) archive; what it says about that file, F2, and the tab being
//! shown again all end in [`FileTable::refresh_archive`].

use duet_vfs::MountLease;

use super::*;
use crate::archives::{
    Archives, Arrival, Destination, OpenError, OpenTicket, Opened, PasswordNeed, Refreshed,
    ToUnlock, Unlocked, container_path, enter_opens, list_nearest,
};
use crate::location::escape_for_display;
use crate::password_dialog::Question;
use crate::viewer::ViewPlace;
use crate::workspace::{Asking, PasswordAsker};

/// An opening shorter than this shows nothing.
const SHOW_OPENING_AFTER: Duration = Duration::from_millis(300);
/// How often the progress shown follows.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// What an opening tells whoever started it, once it is over: always, with
/// [`OpenError::Cancelled`] when it was cancelled, another navigation took
/// over or the tab was closed.
pub(crate) type AfterOpening = Box<dyn FnOnce(Result<(), OpenError>, &mut Window, &mut App)>;

/// What to do when an archive cannot be opened.
pub(super) enum OnFailure {
    /// Say why and stay.
    Stay,
    /// Enter on a file on disk with an archive's name: one that is no
    /// archive, or that the user associated with a program, is launched.
    Launch(OpenTarget),
    /// The same, but the Enter came too early to start a program.
    LaunchNothing(OpenTarget),
    /// The same inside an archive, where nothing can be launched.
    RefuseLaunch,
    /// There is nowhere to stay: show the folder holding the archive this
    /// place is in.
    Beside(PanelLocation),
    /// [`Trip::after`] says why.
    Tell,
    /// Say why, and go to the nearest place around the archive this one is
    /// in: a search found something there.
    AsFarAsPossible(VPath),
}

/// A navigation that has to open an archive first.
pub(super) struct Trip {
    pub(super) to: Destination,
    pub(super) history: History,
    pub(super) next_cursor: NextCursor,
    pub(super) on_failure: OnFailure,
    pub(super) after: Option<AfterOpening>,
    /// Even in a locked tab.
    pub(super) in_place: bool,
}

impl Trip {
    /// To a folder in an archive where a search found something. As on the
    /// way to a typed path, no key is meant for the rows shown until then:
    /// that is what `after` stands for here.
    pub(super) fn found(at: VPath, next_cursor: NextCursor, history: History) -> Self {
        Trip {
            to: Destination::Place(at.clone()),
            history,
            next_cursor,
            on_failure: OnFailure::AsFarAsPossible(at),
            after: Some(Box::new(|_, _, _| {})),
            in_place: false,
        }
    }
}

/// An archive being opened for this tab. Dropping it cancels.
pub(super) struct Opening {
    to: Destination,
    history: History,
    ticket: OpenTicket,
    task: tokio::task::AbortHandle,
    /// What the user called it.
    name: String,
    /// The file on disk it is (in), or a typed path that goes on inside it.
    file: Option<PathBuf>,
    /// Asked for with a path (`cd`, the path bar, the hotlist).
    by_path: bool,
    /// It takes long enough to say so.
    shown: bool,
    /// Commands wait for it ([`FileTable::hold_commands`]).
    holds_commands: bool,
    /// What the tab showed when it was asked for is gone
    /// ([`FileTable::keeping_opening`]).
    left_behind: bool,
    /// While its password is asked for: dropped, the question goes too.
    asking: Option<tokio::sync::watch::Sender<()>>,
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.ticket.cancel();
        self.task.abort();
    }
}

/// The last component of a destination, for messages.
fn name_of(to: &Destination) -> String {
    match to {
        Destination::Container(file) => file.inner().file_name().unwrap_or_default().to_string(),
        Destination::Place(at) => {
            let archive = at.mount().parent().and_then(|c| c.inner().file_name());
            archive.unwrap_or_default().to_string()
        }
        Destination::Path(path) => {
            let name = path.file_name().unwrap_or(path.as_os_str());
            name.to_string_lossy().into_owned()
        }
    }
}

impl FileTable {
    /// The archive this tab stands in, kept open.
    pub(crate) fn mount(&self) -> Option<&MountLease> {
        self.mount.as_ref()
    }

    /// Whether the names at `place`, in an archive, are nobody else's
    /// business: it, or one around it, is encrypted. Also when that is not
    /// known, as this tab does not have it open (any more).
    pub(crate) fn names_are_confidential(&self, place: &PanelLocation) -> bool {
        match (place, &self.mount) {
            (PanelLocation::Local(_), _) => false,
            (PanelLocation::Virtual(at), Some(lease)) if self.holds(at) => {
                lease.fs().content_traits(at).confidential
            }
            _ => true,
        }
    }

    /// `from`, what the cursor was on before it came to where it is now, as
    /// `session.json` has it: only the folder or archive it was in, which is
    /// all that is said of it. The rest may be a name out of an encrypted
    /// archive the tab has left.
    pub(crate) fn for_the_session(from: String) -> String {
        match from.split_once('/') {
            Some((top, _)) => format!("{top}/\u{2026}"),
            None => from,
        }
    }

    /// Whether `at` is in the archive this tab has open.
    pub(super) fn holds(&self, at: &VPath) -> bool {
        self.mount.as_ref().is_some_and(|m| m.id() == at.mount())
    }

    /// The archive whose files this tab shows, to copy them; `None` while it is
    /// still being opened.
    pub(crate) fn copies_from(&self) -> Option<MountLease> {
        match &self.location {
            PanelLocation::Virtual(at) if self.holds(at) => self.mount.clone(),
            _ => None,
        }
    }

    /// Where this tab's files are, for a viewer; `None` while its archive is
    /// still being opened.
    pub(crate) fn view_place(&self) -> Option<ViewPlace> {
        let archive = match (&self.location, &self.mount) {
            (PanelLocation::Local(_), _) => None,
            (PanelLocation::Virtual(_), Some(lease)) => {
                Some((lease.clone(), self.tokio_handle.clone()))
            }
            (PanelLocation::Virtual(_), None) => return None,
        };
        Some(ViewPlace {
            location: self.location.clone(),
            archive,
        })
    }

    /// The archive files on disk this tab keeps busy: the one it is in, and
    /// the one it is opening.
    pub(crate) fn archive_files(&self) -> impl Iterator<Item = PathBuf> {
        let opening = self.opening.as_ref().and_then(|o| o.file.clone());
        self.location.container_on_disk().into_iter().chain(opening)
    }

    /// Lets go of the archives in `files`, whose drive is to be unmounted:
    /// leaves the one the tab is in, gives up the one it is opening. The
    /// lease is handed over: dropping it closes files, off the UI thread.
    pub(crate) fn let_go_of(
        &mut self,
        files: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> Option<MountLease> {
        let is_in = self.location.container_on_disk();
        if is_in.is_some_and(|file| files.contains(&file)) {
            return self.leave_archive(files, cx);
        }
        let opening = self.opening.as_ref().and_then(|o| o.file.as_ref());
        if opening.is_some_and(|file| files.contains(file)) {
            self.cancel_opening(cx);
        }
        None
    }

    /// Opens an archive and then goes into it. Asked again for the one
    /// being opened (a key held down, or pressed out of impatience), it goes
    /// on with that.
    pub(super) fn travel(&mut self, trip: Trip, window: &mut Window, cx: &mut Context<Self>) {
        if trip.after.is_none()
            && let Some(opening) = &self.opening
            && opening.to == trip.to
            && opening.history == trip.history
        {
            return;
        }
        self.forget_opening(cx);
        let seq = self.opening_seq;
        let archives = Archives::current(&self.tokio_handle, cx);
        let ticket = OpenTicket::default();
        let Trip {
            to,
            history,
            next_cursor,
            on_failure,
            after,
            in_place,
        } = trip;
        let name = name_of(&to);
        let file = match &to {
            Destination::Container(file) => duet_vfs::local::local_path(file)
                .ok()
                .or_else(|| crate::location::container_on_disk(file)),
            Destination::Place(at) => crate::location::container_on_disk(at),
            Destination::Path(path) => Some(path.clone()),
        };
        // `[associations.overrides]` wins over entering.
        let associated = match &on_failure {
            OnFailure::Launch(target) | OnFailure::LaunchNothing(target) => {
                let overrides = LaunchSettings::overrides(cx);
                let source = launcher::TablesSource::current(cx);
                (!overrides.is_empty()).then(|| (source, overrides, target.path.clone()))
            }
            _ => None,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let gate = file.as_deref().map(|file| match &to {
            Destination::Container(at) if duet_vfs::local::local_path(at).is_err() => {
                super::listing_gate::opening(&file.join(&name))
            }
            _ => super::listing_gate::opening(file),
        });
        let task = self.tokio_handle.spawn({
            let (ticket, to) = (ticket.clone(), to.clone());
            async move {
                if let Some((source, overrides, path)) = associated {
                    let launch = tokio::task::spawn_blocking(move || {
                        launcher::is_overridden(source, &overrides, &path)
                    });
                    if launch.await.unwrap_or(false) {
                        let _ = tx.send(Err(OpenError::NotAnArchive));
                        return;
                    }
                }
                let opened = archives.open(to, &ticket).await;
                #[cfg(test)]
                if let Some(gate) = gate {
                    super::listing_gate::pass(&gate).await;
                }
                let _ = tx.send(opened);
            }
        });
        self.opening = Some(Opening {
            to,
            history,
            ticket,
            task: task.abort_handle(),
            name: name.clone(),
            file,
            by_path: after.is_some(),
            shown: false,
            holds_commands: false,
            left_behind: false,
            asking: None,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SHOW_OPENING_AFTER).await;
            loop {
                let running = this.update(cx, |this, cx| {
                    if this.opening_seq != seq {
                        return false;
                    }
                    let Some(opening) = &mut this.opening else {
                        return false;
                    };
                    opening.shown = true;
                    if opening.asking.is_none() {
                        cx.notify();
                    }
                    true
                });
                if !running.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(PROGRESS_EVERY).await;
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            let mut result = rx.await.unwrap_or(Err(OpenError::Cancelled));
            let need = result.as_ref().err().and_then(OpenError::password_need);
            let mut gave_up = false;
            if let Some(need) = need
                && let Some(answer) = Self::ask_password(&this, seq, need, cx).await
            {
                gave_up = matches!(answer, Err(OpenError::Cancelled));
                result = answer;
            }
            let ended = this.update_in(cx, |this, window, cx| {
                if this.opening_seq != seq {
                    // Cancelled, or another navigation took over. What was
                    // opened, if it was, closes here.
                    return Err(OpenError::Cancelled);
                }
                if gave_up {
                    this.cancel_opening(cx);
                    return Err(OpenError::Cancelled);
                }
                let opening = this.opening.take();
                let left_behind = opening.as_ref().is_some_and(|o| o.left_behind)
                    // Gone, and the panel is about to leave.
                    || this.live.relocating.is_some();
                cx.notify();
                match result {
                    Ok(arrival) => {
                        let to = opening.as_ref().map(|o| &o.to);
                        let gone = to.and_then(|to| gone_text(to, &arrival));
                        // Not on what only has the name of an entry of the
                        // folder that is gone.
                        let next_cursor = match gone {
                            Some(_) => NextCursor::Parent,
                            None => next_cursor,
                        };
                        this.arrive(arrival, history, next_cursor, in_place, window, cx);
                        if let Some(message) = gone {
                            this.archive_notice(message, Notice::Info, cx);
                        }
                        Ok(())
                    }
                    Err(err) => {
                        // A file that went with its folder or archive is
                        // not launched, and no key views it.
                        let (err, on_failure) = match (err, on_failure) {
                            (
                                OpenError::NotAnArchive,
                                OnFailure::Launch(_)
                                | OnFailure::LaunchNothing(_)
                                | OnFailure::RefuseLaunch,
                            ) if left_behind => (OpenError::Missing, OnFailure::Stay),
                            other => other,
                        };
                        let place = (history, in_place);
                        this.not_opened(&err, &name, place, on_failure, window, cx);
                        Err(err)
                    }
                }
            });
            if let Some(after) = after {
                let ended = ended.unwrap_or(Err(OpenError::Cancelled));
                let _ = cx.update(|window, cx| after(ended, window, cx));
            }
        })
        .detach();
    }

    /// Asks for the password without which the archive cannot be opened, and
    /// opens it with that: how it ended, or `None` if it cannot be asked for
    /// now ([`Workspace::ask_password`](crate::workspace::Workspace)).
    async fn ask_password(
        this: &WeakEntity<Self>,
        seq: u64,
        need: PasswordNeed,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Option<Result<Arrival, OpenError>> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let (asking, wanted) = tokio::sync::watch::channel(());
        let what = this.update(cx, |this, cx| {
            let opening = this.opening.as_mut().filter(|_| this.opening_seq == seq)?;
            // What it was in is gone: nobody looks at it any more.
            if opening.left_behind || this.live.relocating.is_some() {
                return None;
            }
            opening.asking = Some(asking);
            cx.notify();
            Some((ToUnlock::Open(opening.to.clone()), opening.by_path))
        });
        let (what, by_path) = what.ok()??;
        let question = Question {
            need,
            what,
            answer,
            wanted,
        };
        let (table, asker) = (this.upgrade()?, PasswordAsker::current(cx)?);
        let asked = asker.update_in(cx, |workspace, window, cx| {
            let table = &table;
            workspace.ask_password(question, Asking::Panel { table, by_path }, window, cx)
        });
        drop(table);
        let answer = match asked {
            Ok(true) => Some(match answered.await {
                Ok(Ok(Unlocked::Open(arrival))) => Ok(arrival),
                Ok(Err(err)) => Err(err),
                Ok(Ok(Unlocked::Read)) | Err(_) => Err(OpenError::Cancelled),
            }),
            _ => None,
        };
        let _ = this.update(cx, |this, _| {
            if let Some(opening) = this.opening.as_mut().filter(|_| this.opening_seq == seq) {
                opening.asking = None;
            }
        });
        answer
    }

    fn arrive(
        &mut self,
        arrival: Arrival,
        history: History,
        next_cursor: NextCursor,
        in_place: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !in_place && let Some(handler) = self.locked_navigation.clone() {
            // The new tab opens the archive for itself, from the index this
            // lease leaves in the cache.
            let location = match arrival {
                Arrival::Folder(dir) => PanelLocation::Local(dir),
                Arrival::Archive(opened) => PanelLocation::Virtual(opened.at),
            };
            handler(location, window, cx);
            return;
        }
        match arrival {
            Arrival::Folder(dir) => self.navigate_in_place(dir.into(), history, next_cursor, cx),
            Arrival::Archive(opened) => self.show_opened(opened, history, next_cursor, cx),
        }
    }

    /// Shows a freshly opened archive.
    fn show_opened(
        &mut self,
        opened: Opened,
        history: History,
        next_cursor: NextCursor,
        cx: &mut Context<Self>,
    ) {
        let Opened {
            lease,
            at,
            stamp,
            entries,
        } = opened;
        // Within the archive it was said on the way in.
        if !self.holds(&at) {
            self.tell_hidden(&lease, cx);
        }
        let old = self.mount.replace(lease);
        let (generation, sort) =
            self.begin_navigation(PanelLocation::Virtual(at), history, next_cursor, cx);
        // Not before the new one is in: for the same archive the two may
        // share it.
        drop(old);
        self.archive_stale = false;
        self.archive_stamp = stamp;
        let has_parent = self.location.up().is_some();
        show_listing(
            &self.state.clone(),
            entries,
            has_parent,
            sort,
            generation,
            cx,
        );
        self.tell_missed(cx);
    }

    /// Says that the archive has entries the panel does not show.
    fn tell_hidden(&mut self, lease: &MountLease, cx: &mut Context<Self>) {
        let hidden = lease.hidden_members();
        if hidden > 0 {
            self.archive_notice(hidden_text(hidden), Notice::Warning, cx);
        }
    }

    /// Lists `location`, a folder of the archive this tab has open.
    pub(super) fn load_from_archive(
        &mut self,
        sort: (SortColumn, bool),
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let (Some(lease), PanelLocation::Virtual(at)) = (self.mount.clone(), &self.location) else {
            return;
        };
        let at = at.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let wanted = at.clone();
        #[cfg(test)]
        let gate = PathBuf::from(self.location.path_text());
        self.tokio_handle.spawn(async move {
            #[cfg(test)]
            if super::listing_gate::pass(&gate).await == super::listing_gate::Pass::Lost {
                return;
            }
            let _ = tx.send(list_nearest(&lease, wanted).await);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.state.read(cx).delegate().nav_generation() != generation {
                    return;
                }
                match result {
                    Ok(Ok((found, entries))) => {
                        this.unlisted = None;
                        if at != found {
                            this.moved_up(&at, found, cx);
                        }
                        let has_parent = this.location.up().is_some();
                        show_listing(
                            &this.state.clone(),
                            entries,
                            has_parent,
                            sort,
                            generation,
                            cx,
                        );
                        this.tell_missed(cx);
                    }
                    failed => {
                        this.clear_unlisted(this.location.up().is_some(), cx);
                        let name = this.location.label();
                        let message = match failed {
                            Ok(Err(err)) => OpenError::from(err).message(&name),
                            // Its task ended without an answer.
                            _ => Some(format!(
                                "\u{201c}{name}\u{201d} cannot be read: listing this folder \
                                 failed."
                            )),
                        };
                        if let Some(message) = message {
                            this.archive_notice(message, Notice::Error, cx);
                        }
                    }
                }
                if let Some(seq) = this.live.pending_ready.take() {
                    this.ready_check(seq, cx);
                }
            });
        })
        .detach();
    }

    /// The folder `wanted` is not in the archive (any more) and `found`,
    /// above it, is shown instead: says so. The rows of `wanted` go at once,
    /// and the cursor will be on `..`, not on a file that only has the name
    /// of one in `wanted`.
    fn moved_up(&mut self, wanted: &VPath, found: VPath, cx: &mut Context<Self>) {
        // A filter was for the rows of `wanted`.
        self.exit_quick_search(cx);
        self.state.update(cx, |state, _| {
            state.delegate_mut().leave_listing(NextCursor::Parent);
        });
        let message = moved_up_text(wanted, &found);
        self.location = PanelLocation::Virtual(found);
        self.archive_notice(message, Notice::Info, cx);
        cx.emit(FileTableEvent::DirectoryChanged);
    }

    fn not_opened(
        &mut self,
        err: &OpenError,
        name: &str,
        (history, in_place): (History, bool),
        on_failure: OnFailure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let on_failure = match (on_failure, err) {
            (OnFailure::Launch(target), OpenError::NotAnArchive) => {
                self.open_files(vec![target], window, cx);
                return;
            }
            (OnFailure::LaunchNothing(_), OpenError::NotAnArchive) => return,
            (OnFailure::RefuseLaunch, OpenError::NotAnArchive) => {
                let name = escape_for_display(name);
                let message = format!(
                    "\u{201c}{name}\u{201d} isn\u{2019}t an archive Duet can open. F3 views it."
                );
                self.archive_notice(message, Notice::Info, cx);
                return;
            }
            (other, _) => other,
        };
        match on_failure {
            OnFailure::Tell => return,
            OnFailure::Beside(place) => {
                // Not on the archive: nobody asked for its folder, and a
                // file of its name may be another one by now.
                let (dir, _) = place.session_place(None);
                match self.locked_navigation.clone() {
                    // A locked tab stays; the folder opens in a new one, as
                    // for any other step of its history.
                    Some(handler) if !in_place => handler(dir.into(), window, cx),
                    _ => self.navigate_in_place(dir.into(), history, NextCursor::Parent, cx),
                }
            }
            OnFailure::AsFarAsPossible(at) => {
                let gone = matches!(err, OpenError::Missing);
                self.go_around(&at, gone, history, window, cx);
            }
            OnFailure::Stay
            | OnFailure::Launch(_)
            | OnFailure::LaunchNothing(_)
            | OnFailure::RefuseLaunch => {}
        }
        if let Some(message) = err.message(name) {
            tracing::info!(target: "duet_ui::file_table", err = ?err.log_text(), "not opened");
            self.archive_notice(message, Notice::Error, cx);
        }
    }

    /// Goes to the folder around the archive `at` is in, onto the archive
    /// that could not be opened, or onto `..` when it is `gone`.
    fn go_around(
        &mut self,
        at: &VPath,
        gone: bool,
        history: History,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(archive) = at.mount().parent() else {
            return;
        };
        let Some(folder) = archive.parent() else {
            return;
        };
        let cursor = match archive.inner().file_name() {
            Some(name) if !gone => {
                // `a.zip/docs`: from the folder on.
                let text = |at: &VPath| PanelLocation::Virtual(at.clone()).path_text();
                let whole = text(at);
                let inside = whole.strip_prefix(&text(&folder)).unwrap_or(&whole);
                let inside = inside.trim_start_matches('/').to_string();
                NextCursor::Named(vec![name.to_string()], Unchosen::default().above(inside))
            }
            _ => NextCursor::Parent,
        };
        match duet_vfs::local::local_path(&folder) {
            Err(_) if !self.holds(&folder) => {
                self.travel(Trip::found(folder, cursor, history), window, cx);
            }
            Err(_) => self.navigate_to(PanelLocation::Virtual(folder), history, cursor, window, cx),
            Ok(dir) => self.navigate_to(dir.into(), history, cursor, window, cx),
        }
    }

    /// How many openings were started or dropped.
    #[cfg(test)]
    pub(crate) fn openings(&self) -> u64 {
        self.opening_seq
    }

    /// Whether an archive is being opened for this tab.
    pub(crate) fn is_opening(&self) -> bool {
        self.opening.is_some()
    }

    /// A path was entered and is being looked up, and nothing on the screen
    /// says so yet. For the user the panel is already on its way there: the
    /// rows are still the old folder's, but no key is meant for them, and
    /// Esc is not meant to stop it. Once the footer says what is being
    /// opened, the panel is again where it says it is, and Esc cancels.
    pub(crate) fn is_leaving(&self) -> bool {
        self.opening.as_ref().is_some_and(|o| o.by_path && !o.shown)
    }

    /// Whether Esc in the panel lets the opening go on.
    pub(super) fn goes_on_after_esc(&self) -> bool {
        self.is_leaving() && self.opening.as_ref().is_some_and(|o| !o.holds_commands)
    }

    /// Commands were entered to run where the opening leads. Esc gives them
    /// up, and it with them, from the start.
    pub(crate) fn hold_commands(&mut self) {
        if let Some(opening) = &mut self.opening {
            opening.holds_commands = true;
        }
    }

    /// Drops whatever is being opened, silently: a navigation takes over.
    pub(super) fn forget_opening(&mut self, cx: &mut Context<Self>) {
        self.opening_seq += 1;
        if self.opening.take().is_some() {
            cx.notify();
        }
    }

    /// The tab leaves a place that is gone, on its own: what the user asked
    /// to open from there is opened all the same, or they hear why not.
    pub(super) fn keeping_opening(
        &mut self,
        cx: &mut Context<Self>,
        leave: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        let (opening, seq) = (self.opening.take(), self.opening_seq);
        leave(self, cx);
        if let Some(mut opening) = opening {
            opening.left_behind = true;
            self.opening = Some(opening);
            // The one its task goes by.
            self.opening_seq = seq;
        }
    }

    /// Esc: stops opening an archive; `false` when none is being opened.
    /// The tab stays where it is -- or, a new tab that has shown nothing
    /// yet, goes to the folder holding the archive.
    pub(crate) fn cancel_opening(&mut self, cx: &mut Context<Self>) -> bool {
        if self.opening.is_none() {
            return false;
        }
        self.forget_opening(cx);
        if self.location.is_virtual() && self.mount.is_none() {
            self.go_beside(cx);
        }
        true
    }

    /// Shows the folder on disk holding the archive this tab is in, with
    /// the cursor on it, whatever the tab's lock says.
    fn go_beside(&mut self, cx: &mut Context<Self>) {
        let (dir, archive) = self.location.clone().session_place(None);
        let cursor = match (archive, self.location.inside_archive(None)) {
            (Some(archive), Some(inside)) => {
                NextCursor::Named(vec![archive], Unchosen::default().above(inside))
            }
            (archive, _) => NextCursor::named(archive),
        };
        self.navigate_in_place(dir.into(), History::Keep, cursor, cx);
    }

    /// Leaves the archive so that its drive can be unmounted, and goes on
    /// opening another one if that isn't among `files` too. The lease is
    /// handed over: dropping it closes files, off the UI thread.
    fn leave_archive(&mut self, files: &[PathBuf], cx: &mut Context<Self>) -> Option<MountLease> {
        let opening = self.opening.as_ref().and_then(|o| o.file.as_ref());
        if opening.is_none_or(|file| files.contains(file)) {
            self.forget_opening(cx);
        }
        let lease = self.mount.take();
        // Not on the archive: a key meant for a file in it must not reach
        // the archive itself.
        let (dir, _) = self.location.clone().session_place(None);
        self.keeping_opening(cx, |this, cx| {
            this.navigate_in_place(dir.into(), History::Keep, NextCursor::Parent, cx);
        });
        lease
    }

    /// The footer's word on the archive: being opened, or that this is one.
    /// One whole message per case, ready to become Fluent messages
    /// (T-9.1.14).
    pub(crate) fn archive_status_text(&self) -> Option<String> {
        if let Some(opening) = self.opening.as_ref().filter(|o| o.shown) {
            let name = escape_for_display(&opening.name);
            if opening.asking.is_some() {
                return Some(format!("\u{201c}{name}\u{201d} waits for its password"));
            }
            return Some(match opening.ticket.percent() {
                Some(percent) => {
                    format!("Opening \u{201c}{name}\u{201d}\u{2026} {percent}% (Esc cancels)")
                }
                None => format!("Opening \u{201c}{name}\u{201d}\u{2026} (Esc cancels)"),
            });
        }
        if !self.location.is_virtual() {
            return None;
        }
        let hidden = self.mount.as_ref().map_or(0, MountLease::hidden_members);
        Some(match (self.archive_stale, hidden) {
            (true, 0) => "Archive, out of date (F2 retries)".to_string(),
            (true, 1) => "Archive, out of date (F2 retries), 1 entry hidden".to_string(),
            (true, n) => format!("Archive, out of date (F2 retries), {n} entries hidden"),
            (false, 0) => "Archive, read-only".to_string(),
            (false, 1) => "Archive, read-only, 1 entry hidden".to_string(),
            (false, n) => format!("Archive, read-only, {n} entries hidden"),
        })
    }

    /// Ctrl+PgDn (`archive.enter`): like Enter on a folder or `..`; on a
    /// file, enters it as an archive whatever its name says.
    pub(crate) fn enter_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tell_lossy_names(true, window, cx) {
            return;
        }
        let entry = self.state.read(cx).delegate().cursor_entry_info();
        match entry {
            Some((name, kind, _))
                if kind != EntryKind::Directory && self.view_mode != ViewMode::Tree =>
            {
                self.enter_file(&name, OnFailure::Stay, window, cx);
            }
            _ => self.enter_cursor_directory(window, cx),
        }
    }

    /// Enter on the file `name`: `true` if its name says archive, and it is
    /// being opened as a folder.
    pub(super) fn enter_named_archive(
        &mut self,
        name: &str,
        mode: Option<u32>,
        may_start: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !enter_opens(name) {
            return false;
        }
        let on_failure = match self.local_dir() {
            Some(dir) => {
                let target = OpenTarget {
                    path: dir.join(name),
                    executable: mode.is_some_and(|m| m & 0o111 != 0),
                };
                if may_start {
                    OnFailure::Launch(target)
                } else {
                    OnFailure::LaunchNothing(target)
                }
            }
            None => OnFailure::RefuseLaunch,
        };
        self.enter_file(name, on_failure, window, cx);
        true
    }

    fn enter_file(
        &mut self,
        name: &str,
        on_failure: OnFailure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file = match self.location.join(name) {
            Some(PanelLocation::Local(path)) => container_path(&path),
            Some(PanelLocation::Virtual(at)) => Ok(at),
            None => return,
        };
        match file {
            Ok(file) => self.travel(
                Trip {
                    to: Destination::Container(file),
                    history: History::Push,
                    next_cursor: NextCursor::First,
                    on_failure,
                    after: None,
                    in_place: false,
                },
                window,
                cx,
            ),
            Err(err) => {
                let place = (History::Keep, false);
                self.not_opened(&err, name, place, on_failure, window, cx);
            }
        }
    }

    /// Goes where a typed or bookmarked path leads: a folder, an archive or
    /// a folder in one. Looked up off the UI thread; `after` hears how it
    /// went.
    pub(crate) fn go_to_typed_path(
        &mut self,
        path: PathBuf,
        after: AfterOpening,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.travel(
            Trip {
                to: Destination::Path(path),
                history: History::Push,
                next_cursor: NextCursor::First,
                on_failure: OnFailure::Tell,
                after: Some(after),
                in_place: false,
            },
            window,
            cx,
        );
    }

    /// Looks at the archive again: `asked` by F2 (or a finished job), or
    /// because its file changed. Unchanged, nothing happens; changed, the
    /// new version is listed with the cursor kept -- and the selection, if
    /// only the file's mode or owner changed.
    pub(super) fn refresh_archive(
        &mut self,
        keep_selection: bool,
        asked: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(lease), PanelLocation::Virtual(at)) = (self.mount.clone(), &self.location) else {
            return;
        };
        let at = at.clone();
        // Not a new generation: a listing still on its way stays wanted.
        let generation = self.state.read(cx).delegate().nav_generation();
        self.live.in_flight = Some(generation);
        let archives = Archives::current(&self.tokio_handle, cx);
        let device = self.archive_stamp.device;
        let (tx, rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let gate =
            super::listing_gate::opening(&self.location.container_on_disk().unwrap_or_default());
        self.tokio_handle.spawn(async move {
            #[cfg(test)]
            super::listing_gate::pass(&gate).await;
            let started = std::time::Instant::now();
            let result = archives.refresh(&lease, &at, device, asked).await;
            let _ = tx.send((result, started.elapsed()));
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.live_reread_done(generation, None);
                if this.state.read(cx).delegate().nav_generation() != generation {
                    return;
                }
                // An archive still being written is not read over and over.
                let (result, elapsed) = match result {
                    Ok((result, elapsed)) => (Ok(result), elapsed),
                    Err(err) => (Err(err), Duration::ZERO),
                };
                this.live.throttle.record_archive(elapsed);
                match result {
                    Ok(Refreshed::Same) => {
                        this.archive_stale = false;
                        if asked && this.unlisted.is_some() {
                            let sort = this.state.read(cx).delegate().model().sort_options();
                            let sort = (sort.column, sort.ascending);
                            this.load_from_archive(sort, generation, cx);
                        }
                        // A branch view stopped early lists again.
                        if asked && this.is_branch_view() {
                            this.reread_branch_view(keep_selection, cx);
                        }
                    }
                    Ok(Refreshed::Reopened(opened)) => {
                        this.show_reopened(opened, keep_selection, cx);
                    }
                    Ok(Refreshed::Gone { to, with_its_drive }) => {
                        this.archive_gone(to, with_its_drive, cx);
                    }
                    Ok(Refreshed::Unreadable(err)) => {
                        // Once until it can be read again, not per change.
                        if (asked || !this.archive_stale)
                            && let Some(name) = this.archive_name()
                        {
                            tracing::info!(target: "duet_ui::file_table", err = ?err.log_text(), "archive not read again");
                            let message = match err.password_need() {
                                Some(_) => format!(
                                    "\u{201c}{name}\u{201d} changed and needs another password \
                                     now; the panel shows it as it was. Leave it and enter it \
                                     again to type the password."
                                ),
                                None => format!(
                                    "\u{201c}{name}\u{201d} changed and can\u{2019}t be read \
                                     now; the panel shows it as it was. F2 tries again."
                                ),
                            };
                            this.archive_notice(message, Notice::Warning, cx);
                        }
                        this.archive_stale = true;
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The archive's own file name, ready to show.
    fn archive_name(&self) -> Option<String> {
        let PanelLocation::Virtual(at) = &self.location else {
            return None;
        };
        let name = at.mount().parent()?.inner().file_name()?;
        Some(escape_for_display(name).into_owned())
    }

    /// The archive changed and was opened again.
    fn show_reopened(&mut self, opened: Opened, keep_selection: bool, cx: &mut Context<Self>) {
        let PanelLocation::Virtual(was) = self.location.clone() else {
            return;
        };
        let Opened {
            lease,
            at,
            stamp,
            entries,
        } = opened;
        // Files marked in one archive are not the ones of those names in
        // another.
        let replaced = !stamp.same_contents(&self.archive_stamp);
        self.archive_stamp = stamp;
        let moved = at != was;
        if self.mount.as_ref().map(MountLease::hidden_members) != Some(lease.hidden_members()) {
            self.tell_hidden(&lease, cx);
        }
        self.mount = Some(lease);
        self.archive_stale = false;
        self.unlisted = None;
        let marks = self
            .state
            .read(cx)
            .delegate()
            .model()
            .selection_stats()
            .count;
        if replaced
            && !moved
            && keep_selection
            && marks > 0
            && let Some(name) = self.archive_name()
        {
            let message = format!("\u{201c}{name}\u{201d} was replaced; marks cleared.");
            self.archive_notice(message, Notice::Info, cx);
        }
        // A listing of the old version still on its way is of no use.
        let generation = self
            .state
            .update(cx, |state, _| state.delegate_mut().bump_nav_generation());
        if moved {
            self.moved_up(&was, at, cx);
        }
        if self.is_branch_view() {
            if moved {
                // Nothing of the old folder's walk is restored in this one.
                self.start_branch_view(branch::Restore::default(), cx);
            } else {
                self.reread_branch_view(keep_selection && !replaced, cx);
            }
            return;
        }
        let state = self.state.clone();
        let has_parent = self.location.up().is_some();
        if moved {
            let sort = state.read(cx).delegate().model().sort_options();
            let sort = (sort.column, sort.ascending);
            show_listing(&state, entries, has_parent, sort, generation, cx);
        } else {
            let reread = RereadKind {
                dir: PathBuf::new(),
                changed: None,
                keep_selection,
                live: false,
            };
            let replaced = if replaced {
                Replaced::Archive
            } else {
                Replaced::No
            };
            // No job changes an archive.
            let own = crate::own_removals::OwnRemovals::default();
            swap_listing(
                &state, entries, &own, &reread, replaced, has_parent, generation, cx,
            );
        }
        if let Some(seq) = self.live.pending_ready.take() {
            self.ready_check(seq, cx);
        }
    }

    /// The archive was deleted, renamed or replaced by something else, or
    /// went `with_its_drive`.
    fn archive_gone(&mut self, arrival: Arrival, with_its_drive: bool, cx: &mut Context<Self>) {
        let was = self.location.clone();
        let name = self.archive_name().unwrap_or_default();
        let landed = match &arrival {
            Arrival::Folder(dir) => PanelLocation::Local(dir.clone()),
            Arrival::Archive(opened) => PanelLocation::Virtual(opened.at.clone()),
        };
        // FR-NAV-03, as for a folder that vanished ([`Self::directory_gone`]):
        // a tab locked in the archive is locked where it lands.
        let in_it = |root: &PanelLocation| match (root, &was) {
            (PanelLocation::Virtual(root), PanelLocation::Virtual(was)) => {
                root.mount() == was.mount()
            }
            _ => false,
        };
        let base_moved = self.lock_root.as_ref().is_some_and(in_it);
        let shown = landed.label();
        let message = match (with_its_drive, base_moved) {
            (false, false) => {
                format!("\u{201c}{name}\u{201d} no longer exists; showing \u{201c}{shown}\u{201d}.")
            }
            (false, true) => format!(
                "\u{201c}{name}\u{201d} no longer exists; showing \u{201c}{shown}\u{201d}, which \
                 is now this tab\u{2019}s locked folder."
            ),
            (true, false) => format!(
                "\u{201c}{name}\u{201d} can\u{2019}t be reached: its drive or folder is gone. \
                 Showing \u{201c}{shown}\u{201d}."
            ),
            (true, true) => format!(
                "\u{201c}{name}\u{201d} can\u{2019}t be reached: its drive or folder is gone. \
                 Showing \u{201c}{shown}\u{201d}, which is now this tab\u{2019}s locked folder."
            ),
        };
        if base_moved {
            self.lock_root = Some(landed);
            cx.emit(FileTableEvent::LockRootMoved);
        }
        self.keeping_opening(cx, |this, cx| match arrival {
            Arrival::Folder(dir) => {
                this.navigate_in_place(dir.into(), History::Keep, NextCursor::Parent, cx);
            }
            Arrival::Archive(opened) => {
                this.show_opened(opened, History::Keep, NextCursor::Parent, cx);
            }
        });
        self.archive_notice(message, Notice::Info, cx);
    }
}

/// What to say when `arrival` is not the folder of an archive that was to be
/// opened, but one above it.
fn gone_text(to: &Destination, arrival: &Arrival) -> Option<String> {
    let (Destination::Place(wanted), Arrival::Archive(opened)) = (to, arrival) else {
        return None;
    };
    let wanted = duet_vfs::mount::canonical_path(wanted).ok()?;
    (wanted != opened.at).then(|| moved_up_text(&wanted, &opened.at))
}

fn moved_up_text(wanted: &VPath, found: &VPath) -> String {
    format!(
        "Folder \u{201c}{}\u{201d} is no longer in the archive; showing \u{201c}{}\u{201d}.",
        PanelLocation::Virtual(wanted.clone()).label(),
        PanelLocation::Virtual(found.clone()).label()
    )
}

/// Entries an archive has and the panel leaves out.
fn hidden_text(hidden: u64) -> String {
    if hidden == 1 {
        "1 entry not shown (unsafe or duplicate name).".to_string()
    } else {
        format!("{hidden} entries not shown (unsafe or duplicate names).")
    }
}
