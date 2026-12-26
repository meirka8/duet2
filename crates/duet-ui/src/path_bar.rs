// SPDX-License-Identifier: MIT
//! T-4.3.4 (FR-NAV-09): the panel header as a breadcrumb path bar that is
//! also an editable path input.
//!
//! Two faces, one header slot (`workspace::panel_chrome`'s first child):
//!
//! - **Breadcrumb** (the default): the panel's current directory as one
//!   clickable segment per component -- `/`, `home`, `meirk`, ... -- each
//!   navigating to that ancestor. Clicking anywhere else on the header, or
//!   `Ctrl+L` (`nav.goto_path`, `docs/commands.md`), switches to editing.
//!   Long paths keep their *tail* visible: leading segments that do not fit
//!   the panel are elided behind a single `…` segment ([`elide_segments`]),
//!   since the deepest directories are what the user is working in.
//! - **Editing**: a [`duet_widgets::input::Input`] pre-filled with the
//!   path, cursor at the end. `Enter` navigates, `Esc` cancels, `Tab`
//!   completes ([`PathBarState::try_complete`]); focus returns to whatever
//!   had it before (the panel's table, normally) either way.
//!
//! # Completion
//!
//! Real filesystem completion, unlike the copy dialog's narrower "only
//! against an already-loaded panel" form (`copy_move_dialog`'s own
//! "Tab-completion" section explains that cut): the parent directory of
//! what has been typed is listed **off the UI thread** (the core Tokio
//! runtime, same shape as every other background query in this crate --
//! ADR-002/§8.2's "the main thread does no I/O", now enforced by
//! T-3.1.6's armed guard) and the directory names starting with the typed
//! prefix come back through a `oneshot`. Exactly one match completes the
//! field with a trailing `/`; several extend the field to their longest
//! common prefix and are listed under the input as a hint; none is a
//! silent no-op. Only directories are offered -- a path bar navigates,
//! it never opens files.
//!
//! While that hint is showing, further `Tab`s cycle through the
//! candidates the way a shell's menu completion does (`Shift+Tab` goes
//! backwards): each press puts the next candidate, with its trailing `/`,
//! into the field and highlights it in the hint. The hint shows at most
//! [`HINT_VISIBLE`] names at a time with `… +N` for the rest; when the
//! selection walks off the visible end the window slides by one, so the
//! leftmost name drops out, `+N` shrinks by one, and a `+M …` on the left
//! counts what has scrolled out. Any real edit ends the cycle and the next
//! `Tab` completes afresh from what is now in the field.
//!
//! # What "navigates" means
//!
//! `~` and `~/...` expand to `$HOME`; a relative path is taken relative to
//! the panel's current directory; `.`/`..` are folded lexically
//! ([`expand_path`]). The result is looked up off the UI thread before the
//! panel is told to navigate: a folder, or a path that leads through an
//! archive (`/home/u/a.zip/docs`), which is opened first
//! (`Workspace::open_typed_path`; Esc stops that). Anything else keeps the
//! bar open with a notice, because `FileTable`'s own directory load only
//! logs a failed listing (it has to tolerate a directory vanishing under a
//! live panel) and would otherwise leave the user staring at an unchanged
//! panel with no explanation.
//!
//! # Acceptance criteria, as reworded after S-6
//!
//! The task's original AC ("IME input works") is carried with the two
//! qualifications the S-6 spike established (`documentation/spikes/
//! S-6.md`, `task.md`'s T-4.3.4 deviation note):
//! - **RTL/BiDi**: `gpui-component` 0.5.1's `Input` lays out Arabic/Hebrew
//!   in logical order with no visual reordering. Paths round-trip
//!   byte-exact (S-6 verified) and navigation works; only the *rendering*
//!   of an RTL segment is wrong. Documented 1.0 limitation, not fixable
//!   from this crate (R-G7: the widget is vendored).
//! - **CJK composition** cannot be exercised headlessly (the test platform
//!   has no text-input protocol); it is a named manual check in the UAT
//!   pass, not something this module's tests can claim.
//!
//! The 4000-character paste case is covered: S-6 proved the widget copes,
//! and the header's own layout truncates rather than wraps.

use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use duet_widgets::compat::cut_with_ellipsis;
use duet_widgets::cut::{self, Keep};
use duet_widgets::input::{
    Escape, IndentInline, InputEvent, InputState, NameField, OutdentInline, SelectAll,
};
use duet_widgets::layout::{h_flex, v_flex};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity,
    Window, div, px,
};

/// How many candidate names the hint line shows at once -- see the
/// module doc comment's "Completion" section for how the window slides.
pub(crate) const HINT_VISIBLE: usize = 8;

/// The candidate index the next `Tab` (or `Shift+Tab`, `backwards`)
/// selects: the first one when nothing is selected yet, wrapping at
/// either end. Pure so the cycle order is unit-testable.
pub(crate) fn cycle_index(selected: Option<usize>, len: usize, backwards: bool) -> usize {
    debug_assert!(len > 0);
    match (selected, backwards) {
        (None, false) => 0,
        (None, true) => len - 1,
        (Some(ix), false) => (ix + 1) % len,
        (Some(ix), true) => (ix + len - 1) % len,
    }
}

/// Where the hint window must start so that `selected` is visible: the
/// window slides by the minimum needed (one step per `Tab` at the edge,
/// which is what makes the rightmost name give way to the next one and
/// `+N` shrink by one) and never jumps further than that. Pure.
pub(crate) fn scroll_hint_window(window_start: usize, selected: usize, visible: usize) -> usize {
    if selected < window_start {
        selected
    } else if selected >= window_start + visible {
        selected + 1 - visible
    } else {
        window_start
    }
}

use crate::archives::OpenError;
use crate::dialog_job::focus_at_end;
use crate::location::{PanelLocation, escape_for_display};
use crate::workspace::{NoticeLevel, PanelSide, Workspace, not_a_folder};

/// Breadcrumb click handler: called with the clicked segment's target.
pub(crate) type SegmentHandler = Rc<dyn Fn(&PanelLocation, &mut Window, &mut App)>;
/// "Start editing" handler: the header's empty area or its pencil.
pub(crate) type EditHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// One breadcrumb segment: what it shows and where clicking it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    pub label: String,
    pub target: PanelLocation,
}

/// Splits `location` into breadcrumb segments: a leading `/` segment for
/// the root, then one per component, each carrying the ancestor it stands
/// for -- through an archive too ([`PanelLocation::segments`]).
pub(crate) fn breadcrumb_segments(location: impl Into<PanelLocation>) -> Vec<Segment> {
    location
        .into()
        .segments()
        .into_iter()
        .map(|(label, target)| Segment { label, target })
        .collect()
}

/// Keeps the *tail* of `segments` that fits `available`, dropping leading
/// segments behind one `…` placeholder (`ellipsis` wide). `widths` are those
/// of the segments as drawn, their separator included. The last segment
/// always survives; the second value is the width there is for it when it
/// does not fit either.
pub(crate) fn elide_segments(
    segments: &[Segment],
    widths: &[f32],
    ellipsis: f32,
    available: f32,
) -> (Vec<Segment>, Option<f32>) {
    let Some(&last) = widths.last() else {
        return (Vec::new(), None);
    };
    if widths.iter().sum::<f32>() <= available {
        return (segments.to_vec(), None);
    }
    if segments.len() == 1 {
        return (segments.to_vec(), Some(available));
    }
    let available = available - ellipsis;
    let mut used = last;
    let mut keep_from = segments.len() - 1;
    // Not the first: with that one all of them would be there.
    while keep_from > 1 && used + widths[keep_from - 1] <= available {
        keep_from -= 1;
        used += widths[keep_from];
    }
    let mut out = Vec::with_capacity(segments.len() - keep_from + 1);
    out.push(Segment {
        label: "…".to_string(),
        target: segments[keep_from - 1].target.clone(),
    });
    out.extend_from_slice(&segments[keep_from..]);
    (out, (last > available).then_some(available))
}

/// Turns what the user typed into the directory to navigate to: `~` /
/// `~/...` against `home`, a relative path against `current`, and `.` /
/// `..` folded lexically (no filesystem access -- symlinks are resolved by
/// the kernel when the panel lists the result, exactly as for any other
/// navigation). Returns `None` for an empty entry.
pub(crate) fn expand_path(typed: &str, current: &Path, home: Option<&Path>) -> Option<PathBuf> {
    // Not a line break, which can be the end of a name.
    let typed = typed.trim_matches([' ', '\t']);
    if typed.is_empty() {
        return None;
    }
    let raw: PathBuf = if typed == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = typed.strip_prefix("~/") {
        home?.join(rest)
    } else if typed.starts_with('/') {
        PathBuf::from(typed)
    } else {
        current.join(typed)
    };
    let mut out = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    Some(out)
}

/// The longest prefix shared by every name in `names` (the whole name when
/// there is exactly one), on `char` boundaries.
pub(crate) fn common_prefix(names: &[String]) -> String {
    let Some(first) = names.first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for name in &names[1..] {
        let shared = prefix
            .iter()
            .zip(name.chars())
            .take_while(|(a, b)| *a == b)
            .count();
        prefix.truncate(shared);
    }
    prefix.into_iter().collect()
}

/// What a Tab found: the completed field value to set (if anything) and
/// the candidate names to show (empty unless the match was ambiguous).
/// Pure so it can be unit-tested against a plain name list.
pub(crate) fn completion_for(
    parent: &Path,
    prefix: &str,
    dir_names: &[String],
) -> (Option<String>, Vec<String>) {
    let mut matches: Vec<String> = dir_names
        .iter()
        .filter(|name| name.starts_with(prefix))
        .cloned()
        .collect();
    matches.sort();
    match matches.len() {
        0 => (None, Vec::new()),
        1 => {
            let mut value = parent.join(&matches[0]).to_string_lossy().into_owned();
            if !value.ends_with('/') {
                value.push('/');
            }
            (Some(value), Vec::new())
        }
        _ => {
            let shared = common_prefix(&matches);
            let value = if shared.chars().count() > prefix.chars().count() {
                Some(parent.join(&shared).to_string_lossy().into_owned())
            } else {
                None
            };
            (value, matches)
        }
    }
}

/// Splits the field's current text into a candidate parent directory and
/// the partial last segment to complete. A trailing `/` means the user
/// has started the next segment but typed nothing of it yet.
pub(crate) fn split_parent_prefix(text: &str) -> Option<(PathBuf, String)> {
    let path = Path::new(text);
    if text.ends_with('/') {
        return Some((path.to_path_buf(), String::new()));
    }
    let parent = path.parent()?;
    let prefix = path.file_name()?.to_str()?;
    Some((parent.to_path_buf(), prefix.to_string()))
}

/// A path bar in its *editing* face, owned by `Workspace` while open
/// (`Workspace::path_bar`), one at a time -- opening it on the other panel
/// closes this one first.
pub(crate) struct PathBarState {
    side: PanelSide,
    /// Where the panel was when the bar opened: what relative entries
    /// resolve against, and what `Esc` leaves untouched.
    current: PanelLocation,
    input: NameField,
    /// Ambiguous-Tab hint: the directory names the last completion attempt
    /// found. Cleared on every edit.
    candidates: Vec<String>,
    /// The directory `candidates` live in, so cycling can build each
    /// candidate's full path without re-listing.
    candidate_parent: Option<PathBuf>,
    /// Which candidate the last `Tab` put into the field, if the user has
    /// started cycling (see the module doc comment).
    selected: Option<usize>,
    /// Index of the first candidate the hint line shows.
    window_start: usize,
    /// Why the last `Enter` was refused ("Not a directory: ..."), shown
    /// under the input until the next edit. Inline rather than a toast:
    /// the user is looking at the field they need to fix.
    error: Option<String>,
    /// The value this bar last wrote into its own input (a completion).
    /// `NameField::set_value` emits `Change` like a keystroke would, and
    /// that event arrives *after* the completion has stored its candidate
    /// hint -- so a `Change` matching this value is ours and must not
    /// clear the hint the way a real edit does.
    programmatic_value: Option<String>,
    /// `Enter` was pressed and the panel is on its way: Esc stops it, which
    /// matters for an archive that takes long to open.
    awaiting: Option<PathBuf>,
    workspace: WeakEntity<Workspace>,
    tokio_handle: tokio::runtime::Handle,
    _subscription: Subscription,
}

impl PathBarState {
    pub(crate) fn new(
        side: PanelSide,
        current: PanelLocation,
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = current.path_text();
        let input = NameField::new(&initial, "Type a directory path", window, cx);
        input
            .state()
            .update(cx, |state, cx| focus_at_end(state, window, cx));
        let subscription = cx.subscribe_in(input.state(), window, Self::on_input_event);
        Self {
            side,
            current,
            input,
            candidates: Vec::new(),
            candidate_parent: None,
            selected: None,
            window_start: 0,
            error: None,
            programmatic_value: None,
            awaiting: None,
            workspace,
            tokio_handle,
            _subscription: subscription,
        }
    }

    pub(crate) fn side(&self) -> PanelSide {
        self.side
    }

    /// Where the panel was when the bar opened.
    pub(crate) fn opened_at(&self) -> &PanelLocation {
        &self.current
    }

    /// The path entered is being looked at, or the panel is on its way.
    pub(crate) fn is_awaiting(&self) -> bool {
        self.awaiting.is_some()
    }

    /// Ctrl+L on an open bar: the keyboard, and the text selected so that
    /// typing replaces it.
    pub(crate) fn focus_and_select(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .state()
            .update(cx, |state, cx| state.focus(window, cx));
        // The widget selects by its action only.
        window.dispatch_action(Box::new(SelectAll), cx);
    }

    pub(crate) fn value(&self, cx: &App) -> String {
        self.input.value(cx)
    }

    /// Writes `value` into the field, the cursor after it. Where the field
    /// can't take it, it says so under itself, instead of an older error.
    fn write(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let taken = self.input.set_value(value, window, cx);
        if taken {
            self.input
                .state()
                .update(cx, |state, cx| focus_at_end(state, window, cx));
        } else {
            self.error = None;
        }
        taken
    }

    /// [`Self::write`] for a completion.
    fn write_completion(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let taken = self.write(&value, window, cx);
        self.programmatic_value = taken.then_some(value);
    }

    #[cfg(test)]
    pub(crate) fn refusal(&self) -> Option<SharedString> {
        self.input.refusal()
    }

    #[cfg(test)]
    pub(crate) fn candidates(&self) -> &[String] {
        &self.candidates
    }

    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> Option<usize> {
        self.selected
    }

    #[cfg(test)]
    pub(crate) fn hint_window_start(&self) -> usize {
        self.window_start
    }

    /// Whether keyboard focus is currently inside the bar's own input.
    pub(crate) fn is_focused(&self, window: &Window, cx: &App) -> bool {
        use gpui::Focusable as _;
        self.input
            .state()
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// Test seam: replaces the field's text as if typed.
    #[cfg(test)]
    pub(crate) fn set_value_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.write(value, window, cx);
    }

    fn on_input_event(
        &mut self,
        _input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.confirm(window, cx),
            InputEvent::Change => {
                let current = self.value(cx);
                if self
                    .programmatic_value
                    .take()
                    .is_some_and(|ours| ours == current)
                {
                    return;
                }
                if !self.candidates.is_empty() || self.error.is_some() {
                    self.clear_candidates();
                    self.error = None;
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn clear_candidates(&mut self) {
        self.candidates.clear();
        self.candidate_parent = None;
        self.selected = None;
        self.window_start = 0;
    }

    /// `Tab`/`Shift+Tab` while the candidate hint is showing: put the
    /// next (previous) candidate into the field and keep it visible in
    /// the hint -- see the module doc comment's "Completion" section.
    fn cycle(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(parent), false) = (self.candidate_parent.as_ref(), self.candidates.is_empty())
        else {
            return;
        };
        let ix = cycle_index(self.selected, self.candidates.len(), backwards);
        self.selected = Some(ix);
        self.window_start = scroll_hint_window(self.window_start, ix, HINT_VISIBLE);
        let mut value = parent
            .join(&self.candidates[ix])
            .to_string_lossy()
            .into_owned();
        if !value.ends_with('/') {
            value.push('/');
        }
        self.write_completion(value, window, cx);
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let (side, opening) = (self.side, self.awaiting.is_some());
        let _ = workspace.update(cx, |workspace, cx| {
            if opening {
                workspace.cancel_opening(side, cx);
            }
            workspace.close_path_bar(window, cx);
        });
    }

    /// Where what is typed leads.
    fn target(&self, cx: &App) -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let base = self.current.typed_base();
        let target = expand_path(&self.value(cx), &base, home.as_deref())?;
        Some(self.current.as_meant(target))
    }

    /// Whether the keyboard is here with nothing typed since Enter, whose
    /// path is still on its way.
    pub(crate) fn only_waits(&self, window: &Window, cx: &App) -> bool {
        self.awaiting.is_some() && self.awaiting == self.target(cx) && self.is_focused(window, cx)
    }

    /// `Enter`: resolve what was typed ([`expand_path`]), check off the UI
    /// thread that it is a directory, then navigate the panel and close --
    /// or keep the bar open with a notice saying why not.
    pub(crate) fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target(cx) else {
            self.cancel(window, cx);
            return;
        };

        if self.awaiting.as_ref() == Some(&target) {
            return;
        }
        self.awaiting = Some(target.clone());

        let side = self.side;
        let workspace = self.workspace.clone();
        let this = cx.entity().downgrade();
        let after = {
            let (workspace, target) = (workspace.clone(), target.clone());
            Box::new(
                move |result: Result<(), OpenError>, window: &mut Window, cx: &mut App| {
                    let bar = this.upgrade().filter(|bar| {
                        let shown = workspace.read_with(cx, |ws, _| ws.shows_path_bar(bar));
                        shown.unwrap_or(false)
                    });
                    // A bar closed or opened anew since is left alone; that
                    // the path led nowhere is said without it.
                    let Some(bar) = bar else {
                        if let Err(err) = result
                            && let Some(message) = not_a_folder(&err, &target)
                        {
                            let _ = workspace.update(cx, |ws, cx| {
                                ws.push_pending_notice(NoticeLevel::Error, message, cx);
                            });
                        }
                        return;
                    };
                    match result {
                        Ok(()) => {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.close_path_bar(window, cx);
                            });
                        }
                        Err(err) => bar.update(cx, |bar, cx| {
                            // Another path was asked for since.
                            if bar.awaiting.as_ref() != Some(&target) {
                                return;
                            }
                            bar.awaiting = None;
                            bar.error = not_a_folder(&err, &target);
                            cx.notify();
                        }),
                    }
                },
            )
        };
        cx.defer_in(window, move |_, window, cx| {
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.open_typed_path(side, target, after, window, cx);
            });
        });
    }

    /// `Tab`: see the module doc comment's "Completion" section. With a
    /// candidate hint already showing this cycles instead of re-listing.
    pub(crate) fn try_complete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.candidates.is_empty() {
            self.cycle(false, window, cx);
            return;
        }
        let typed = self.value(cx);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // Complete against the expanded form, so `~/Doc<Tab>` works, but
        // keep `~` in what the user sees only if nothing was completed.
        let base = self.current.typed_base();
        let Some(expanded) = expand_path(&typed, &base, home.as_deref()) else {
            return;
        };
        let expanded_text = if typed.ends_with('/') && expanded.as_os_str() != "/" {
            format!("{}/", expanded.display())
        } else {
            expanded.display().to_string()
        };
        let Some((parent, prefix)) = split_parent_prefix(&expanded_text) else {
            return;
        };
        let parent = self.current.as_meant(parent);

        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
        let list_dir = parent.clone();
        self.tokio_handle.spawn(async move {
            let mut names = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&list_dir) {
                for entry in entries.flatten() {
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                        || std::fs::metadata(entry.path())
                            .map(|m| m.is_dir())
                            .unwrap_or(false);
                    if is_dir && let Ok(name) = entry.file_name().into_string() {
                        names.push(name);
                    }
                }
            }
            let _ = tx.send(names);
        });
        let this = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let names = rx.await.unwrap_or_default();
            let _ = this.update_in(cx, |this, window, cx| {
                let (completed, candidates) = completion_for(&parent, &prefix, &names);
                if let Some(value) = completed {
                    this.write_completion(value, window, cx);
                }
                this.clear_candidates();
                if !candidates.is_empty() {
                    this.candidate_parent = Some(parent);
                    this.candidates = candidates;
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for PathBarState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let error: Option<SharedString> = self.error.clone().map(SharedString::from);
        let hint = (!self.candidates.is_empty()).then(|| {
            let start = self.window_start.min(self.candidates.len());
            let end = (start + HINT_VISIBLE).min(self.candidates.len());
            let before = start;
            let after = self.candidates.len() - end;
            let mut row = h_flex()
                .px_1()
                .gap_2()
                .text_size(px(10.))
                .text_color(tokens.color.statusbar_fg)
                .overflow_hidden();
            if before > 0 {
                row = row.child(SharedString::from(format!("+{before} …")));
            }
            for (ix, name) in self.candidates[start..end].iter().enumerate() {
                let mut item = div().child(SharedString::new(escape_for_display(name)));
                if Some(start + ix) == self.selected {
                    item = item
                        .font_weight(FontWeight::BOLD)
                        .text_color(tokens.color.panel_fg_active);
                }
                row = row.child(item);
            }
            if after > 0 {
                row = row.child(SharedString::from(format!("… +{after}")));
            }
            row
        });
        v_flex()
            .w_full()
            .key_context("PathBar")
            // A click beside the field (on what is wrong with the path, on
            // a completion) leaves the keyboard in it.
            .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.input
                    .state()
                    .update(cx, |state, cx| state.focus(window, cx));
            }))
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &IndentInline, window, cx| {
                this.try_complete(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                this.cycle(true, window, cx);
            }))
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(self.input.element(cx)),
            )
            .when_some(hint, |this, hint| this.child(hint))
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .px_1()
                        .text_size(px(10.))
                        .text_color(tokens.color.error)
                        .whitespace_normal()
                        .child(error),
                )
            })
    }
}

/// The header's text size (`workspace::panel_chrome`).
pub(crate) const HEADER_TEXT_SIZE: f32 = 11.;

/// What is left and right of the text of a segment, the badge or the pencil
/// (`px_1` on both sides), and between the segments and the badge (`ml_2`).
const CRUMB_PADDING: f32 = 8.;
const PENCIL: &str = "✎";
const BADGE_GAP: f32 = 8.;

/// Whether `/` is drawn after a segment that is not the last: not after the
/// root, which is one.
fn has_separator(segment: &Segment) -> bool {
    segment.target != *Path::new("/")
}

/// A segment as it is drawn.
struct Crumb {
    label: SharedString,
    target: PanelLocation,
    separator: bool,
}

/// The segments of a header, cut to its width: made once for a location and
/// a width, not on every frame.
pub(crate) struct Crumbs {
    location: PanelLocation,
    badge: Option<SharedString>,
    available: f32,
    font: gpui::Font,
    /// How many segments before the first of `shown` are left out.
    elided: usize,
    shown: Vec<Crumb>,
}

impl Crumbs {
    /// The last segment as drawn, and where it leads.
    #[cfg(test)]
    pub(crate) fn last(&self) -> (&str, &PanelLocation) {
        let last = self.shown.last().expect("there is always one");
        (last.label.as_ref(), &last.target)
    }

    /// `kept`, if it is for the same, or else new ones, which are kept.
    /// `available` is the header's width inside: leading segments that do not
    /// fit are dropped, and a last one too long is cut in the middle.
    pub(crate) fn of(
        kept: &mut Option<Rc<Self>>,
        location: PanelLocation,
        badge: Option<SharedString>,
        available: f32,
        window: &Window,
    ) -> Rc<Self> {
        let font = window.text_style().font();
        if let Some(kept) = kept
            && kept.available == available
            && kept.location == location
            && kept.badge == badge
            && kept.font == font
        {
            return kept.clone();
        }
        let new = Rc::new(Self::new(location, badge, available, font, window));
        *kept = Some(new.clone());
        new
    }

    fn new(
        location: PanelLocation,
        badge: Option<SharedString>,
        available: f32,
        font: gpui::Font,
        window: &Window,
    ) -> Self {
        let size = px(HEADER_TEXT_SIZE);
        let width_of = |text: &SharedString| f32::from(cut::width(text, &font, size, window));
        let slash = width_of(&"/".into());
        // A badge may take half of it.
        let room = available - width_of(&PENCIL.into()) - CRUMB_PADDING - 1.;
        let badge_width = badge
            .as_ref()
            .map_or(0., |badge| width_of(badge) + CRUMB_PADDING + BADGE_GAP);
        let room = room - badge_width.min(room / 2.);
        let all = breadcrumb_segments(location.clone());
        let widths: Vec<f32> = all
            .iter()
            .enumerate()
            .map(|(i, segment)| {
                let separator = i + 1 < all.len() && has_separator(segment);
                width_of(&segment.label.clone().into())
                    + CRUMB_PADDING
                    + if separator { slash } else { 0. }
            })
            .collect();
        let ellipsis = width_of(&"…".into()) + CRUMB_PADDING + slash;
        let (mut segments, last_room) = elide_segments(&all, &widths, ellipsis, room);
        if let (Some(last_room), Some(last)) = (last_room, segments.last_mut()) {
            let label = SharedString::from(last.label.clone());
            let last_room = px(last_room - CRUMB_PADDING);
            let cut = cut::fit(&label, Keep::Ends, last_room, font.clone(), size, window);
            if let Some(cut) = cut {
                last.label = cut.text.to_string();
            }
        }
        let count = segments.len();
        let shown = segments
            .into_iter()
            .enumerate()
            .map(|(i, segment)| Crumb {
                separator: i + 1 < count && has_separator(&segment),
                label: segment.label.into(),
                target: segment.target,
            })
            .collect();
        Self {
            location,
            badge,
            available,
            font,
            elided: all.len() - count,
            shown,
        }
    }
}

/// The breadcrumb face of the header. `on_segment` is invoked with the
/// clicked segment's target; `on_edit` when the header is clicked anywhere
/// else (or the pencil at its end). A badge follows the segments in the
/// accent colour -- a tab showing fed search results (T-5.3.7) says so there,
/// and its last segment (the search root) leads back to the root's own
/// listing.
pub(crate) fn breadcrumb_header(
    side: PanelSide,
    crumbs: Rc<Crumbs>,
    tokens: &TokenPalette,
    on_segment: SegmentHandler,
    on_edit: EditHandler,
) -> impl IntoElement {
    let (side_tag, crumb_id, bar_id, edit_id) = match side {
        PanelSide::Left => ("left", "crumb-left", "path-bar-left", "path-bar-edit-left"),
        PanelSide::Right => (
            "right",
            "crumb-right",
            "path-bar-right",
            "path-bar-edit-right",
        ),
    };
    let accent = tokens.color.accent;
    let muted = tokens.color.statusbar_fg;
    let hover_bg = tokens.color.tab_active_bg;
    // `accent` and `header_fg` are too faint on it.
    let hover_fg = tokens.color.panel_fg_active;
    let count = crumbs.shown.len();
    let elided = crumbs.elided;
    let on_edit_for_bar = on_edit.clone();
    h_flex()
        .id(bar_id)
        .debug_selector(move || format!("path-bar-{side_tag}"))
        .w_full()
        .items_center()
        .gap_0()
        .overflow_hidden()
        .cursor_text()
        .on_click(move |_, window, cx| on_edit_for_bar(window, cx))
        .children(crumbs.shown.iter().enumerate().map(|(i, crumb)| {
            let (all, on_segment) = (crumbs.clone(), on_segment.clone());
            let is_last = i + 1 == count;
            // Its place in the whole path.
            let nth = elided + i;
            h_flex()
                .when(is_last, |this| {
                    this.debug_selector(move || format!("crumb-{side_tag}-last"))
                })
                .flex_none()
                .items_center()
                .child(
                    div()
                        .id((crumb_id, i))
                        .debug_selector(move || format!("crumb-{side_tag}-{nth}"))
                        .px_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_last, |this| this.text_color(accent))
                        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_segment(&all.shown[i].target, window, cx);
                        })
                        .child(crumb.label.clone()),
                )
                .when(crumb.separator, |this| {
                    this.child(div().text_color(muted).child("/"))
                })
        }))
        .when_some(crumbs.badge.clone(), |this, badge| {
            this.child(
                cut_with_ellipsis(div().min_w_0())
                    .px_1()
                    .ml_2()
                    .rounded_sm()
                    .bg(hover_bg)
                    .text_color(hover_fg)
                    .child(badge),
            )
        })
        .child(div().flex_1())
        .child(
            div()
                .id(edit_id)
                .debug_selector(move || format!("path-bar-edit-{side_tag}"))
                .flex_none()
                .px_1()
                .text_color(muted)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_edit(window, cx);
                })
                .child(PENCIL),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn the_breadcrumb_is_made_once_for_a_place_and_a_width(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let mut kept = None;
            let mut of = |path: &str, badge: Option<&'static str>, width| {
                let location = PanelLocation::Local(path.into());
                Crumbs::of(&mut kept, location, badge.map(Into::into), width, window)
            };
            let first = of("/u/a", None, 300.);
            assert!(Rc::ptr_eq(&first, &of("/u/a", None, 300.)));
            assert!(!Rc::ptr_eq(&first, &of("/u/a", None, 299.)));
            let other = of("/u/b", None, 299.);
            assert_eq!(other.shown.last().unwrap().label, "b");
            assert!(!Rc::ptr_eq(&other, &of("/u/b", Some("found"), 299.)));
        });
    }

    fn seg(label: &str, target: &str) -> Segment {
        Segment {
            label: label.to_string(),
            target: PathBuf::from(target).into(),
        }
    }

    #[test]
    fn breadcrumb_segments_walk_every_component_with_cumulative_targets() {
        assert_eq!(
            breadcrumb_segments(Path::new("/home/meirk/projects")),
            vec![
                seg("/", "/"),
                seg("home", "/home"),
                seg("meirk", "/home/meirk"),
                seg("projects", "/home/meirk/projects"),
            ]
        );
        assert_eq!(breadcrumb_segments(Path::new("/")), vec![seg("/", "/")]);
    }

    #[test]
    fn a_name_is_written_out_once() {
        let at: duet_types::VPath = "zip:file:///u/a.zip!/x".parse().unwrap();
        for location in [
            PanelLocation::Virtual(at.join("b\nc").unwrap()),
            PanelLocation::Local("/u/b\nc".into()),
        ] {
            let last = breadcrumb_segments(location).pop().unwrap();
            assert_eq!(last.label, "b[U+000A]c");
        }
    }

    #[test]
    fn elide_keeps_the_tail_and_always_the_last_segment() {
        let segments = breadcrumb_segments(Path::new("/a/bb/ccc/dddd/eeeee"));
        // One a character, one more for the separator.
        let widths = [1., 2., 3., 4., 5., 5.];
        let elide = |available| {
            let (elided, last) = elide_segments(&segments, &widths, 2., available);
            let labels: Vec<_> = elided.iter().map(|s| s.label.clone()).collect();
            (labels.join(" "), last, elided)
        };
        let (labels, last, elided) = elide(12.);
        assert_eq!((labels.as_str(), last), ("… dddd eeeee", None));
        assert_eq!(
            elided[0].target,
            PathBuf::from("/a/bb/ccc"),
            "the ellipsis navigates to the last hidden ancestor"
        );
        assert_eq!(elide(11.9).0, "… eeeee");
        assert_eq!(elide(7.).1, None);
        assert_eq!(elide(6.).0, "… eeeee");
        assert_eq!(elide(6.).1, Some(4.), "too long by itself");
        assert_eq!(elide(20.).2, segments);
        assert_eq!(elide(19.9).0, "… bb ccc dddd eeeee");
        assert!(elide_segments(&[], &[], 2., 10.).0.is_empty());
        let root = [seg("/", "/")];
        assert_eq!(
            elide_segments(&root, &[9.], 2., 5.),
            (root.to_vec(), Some(5.))
        );
    }

    #[test]
    fn expand_path_handles_home_relative_and_dot_segments() {
        let home = Path::new("/home/meirk");
        let cur = Path::new("/home/meirk/projects");
        assert_eq!(expand_path("~", cur, Some(home)), Some(home.to_path_buf()));
        assert_eq!(
            expand_path("~/docs", cur, Some(home)),
            Some(PathBuf::from("/home/meirk/docs"))
        );
        assert_eq!(
            expand_path("../", cur, Some(home)),
            Some(home.to_path_buf())
        );
        assert_eq!(
            expand_path("./duet2/./crates", cur, Some(home)),
            Some(PathBuf::from("/home/meirk/projects/duet2/crates"))
        );
        assert_eq!(
            expand_path("/../..", cur, Some(home)),
            Some(PathBuf::from("/"))
        );
        assert_eq!(expand_path("   ", cur, Some(home)), None);
        assert_eq!(expand_path("~", cur, None), None, "no $HOME, no expansion");
    }

    #[test]
    fn completion_for_covers_unique_ambiguous_and_none() {
        let names: Vec<String> = ["alpha", "alphabet", "beta"]
            .into_iter()
            .map(String::from)
            .collect();
        let parent = Path::new("/tmp/x");
        assert_eq!(
            completion_for(parent, "b", &names),
            (Some("/tmp/x/beta/".to_string()), Vec::new())
        );
        let (value, candidates) = completion_for(parent, "al", &names);
        assert_eq!(value, Some("/tmp/x/alpha".to_string()));
        assert_eq!(
            candidates,
            vec!["alpha".to_string(), "alphabet".to_string()]
        );
        let (value, candidates) = completion_for(parent, "alpha", &names);
        assert_eq!(value, None, "already at the common prefix: nothing to add");
        assert_eq!(candidates.len(), 2);
        assert_eq!(completion_for(parent, "zzz", &names), (None, Vec::new()));
        let (value, _) = completion_for(parent, "", &names);
        assert_eq!(value, None, "three names share no prefix");
    }

    #[test]
    fn cycle_index_walks_forward_and_backward_with_wraparound() {
        assert_eq!(cycle_index(None, 3, false), 0);
        assert_eq!(cycle_index(None, 3, true), 2);
        assert_eq!(cycle_index(Some(0), 3, false), 1);
        assert_eq!(cycle_index(Some(2), 3, false), 0);
        assert_eq!(cycle_index(Some(0), 3, true), 2);
        assert_eq!(cycle_index(Some(1), 3, true), 0);
        assert_eq!(cycle_index(Some(0), 1, false), 0);
    }

    #[test]
    fn hint_window_slides_one_step_at_the_edges_and_snaps_back_on_wrap() {
        // Within the window: unchanged.
        assert_eq!(scroll_hint_window(0, 0, 8), 0);
        assert_eq!(scroll_hint_window(0, 7, 8), 0);
        // Walking off the right edge drops exactly one name on the left.
        assert_eq!(scroll_hint_window(0, 8, 8), 1);
        assert_eq!(scroll_hint_window(1, 9, 8), 2);
        // Wrapping to the first candidate brings the window back to it.
        assert_eq!(scroll_hint_window(2, 0, 8), 0);
        // Backwards off the left edge slides by one too.
        assert_eq!(scroll_hint_window(2, 1, 8), 1);
    }

    #[test]
    fn split_parent_prefix_matches_the_copy_dialog_convention() {
        assert_eq!(
            split_parent_prefix("/usr/sh"),
            Some((PathBuf::from("/usr"), "sh".to_string()))
        );
        assert_eq!(
            split_parent_prefix("/usr/share/"),
            Some((PathBuf::from("/usr/share/"), String::new()))
        );
        assert_eq!(
            split_parent_prefix("/"),
            Some((PathBuf::from("/"), String::new()))
        );
    }
}
