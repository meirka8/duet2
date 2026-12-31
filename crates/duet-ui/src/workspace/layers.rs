// SPDX-License-Identifier: MIT
//! What can lie over the panels, and that the keyboard stays in it.
//!
//! Tab leaves no dialog: behind it is the command line, where Enter runs what
//! is in it. And the command line takes no keys while anything is open,
//! however the focus got there.
//!
//! Only the dialog's own keys act, of whatever is in the keymap: the root's
//! key context is another one then ([`Workspace::key_context`]), and a key
//! that comes while the focus is behind the dialog brings it back instead
//! ([`keys_go_to_the_layer`]). Of the workspace's own bindings two are for
//! both contexts, Tab and Shift+Tab.
//!
//! More keys go nowhere: those that go on after a password dialog went by
//! itself ([`Workspace::drop_stray_keys`]), and those that a job's question
//! or the list of interrupted jobs came in between of (`takes_no_key` of
//! either dialog). And those that come right after a dialog is gone
//! ([`Workspace::see_what_closed`]). And the repeats of a key that went down
//! before something opened or closed: they are for what was there then.
//!
//! Every dialog is named once, in the list below: what asks whether one is
//! open goes through it, and so does the drawing. A test compares it with
//! [`Workspace`]'s fields and opens every one.

use std::time::Duration;

use gpui::{
    App, Context, DispatchPhase, FocusHandle, InteractiveElement, IntoElement, KeyContext,
    Keystroke, KeystrokeEvent, MouseDownEvent, ParentElement as _, Styled as _, Subscription,
    WeakEntity, Window,
};

use super::Workspace;
use crate::pause::Pause;
use crate::viewer::Move;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dialog,
    /// It may be open under another one: a job's question comes over it.
    Search,
    Viewer,
    List,
}

macro_rules! layers {
    ($($layer:ident: $kind:ident = $field:ident;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Layer { $($layer),+ }

        impl Layer {
            /// In the order they are drawn: the last one is on top.
            pub(super) const ALL: &[Layer] = &[$(Layer::$layer),+];

            /// The field of [`Workspace`] it is in.
            pub(super) const fn field(self) -> &'static str {
                match self { $(Layer::$layer => stringify!($field)),+ }
            }

            const fn kind(self) -> Kind {
                match self { $(Layer::$layer => Kind::$kind),+ }
            }

            pub(super) fn is_open(self, workspace: &Workspace) -> bool {
                match self { $(Layer::$layer => workspace.$field.is_some()),+ }
            }
        }
    };
}

layers! {
    DriveMenu: List = drive_menu;
    Search: Search = search_dialog;
    Viewer: Viewer = viewer;
    CommandPalette: List = command_palette;
    Hotlist: List = hotlist;
    OpenWith: List = open_with;
    CopyMove: Dialog = copy_move_dialog;
    Delete: Dialog = delete_dialog;
    Mkdir: Dialog = mkdir_dialog;
    Password: Dialog = password_dialog;
    Mask: Dialog = mask_dialog;
    Rename: Dialog = rename_dialog;
    Link: Dialog = link_dialog;
    Attributes: Dialog = attributes_dialog;
    OperationManager: List = operation_manager;
    Recovery: Dialog = recovery_dialog;
    // What is left of a delete that was in that list.
    JobReport: Dialog = job_report_dialog;
    Trash: Dialog = trash_dialog;
    Conflict: Dialog = conflict_dialog;
}

/// The palette's answer to a command for the command line then.
pub(super) const COMMAND_LINE_IS_COVERED: &str =
    "The command line is hidden behind what is open. Close that first.";

/// The key context entry that names a layer.
const LAYER: &str = "layer";

/// The root's key context, and what it is while a layer is open.
pub(super) const OPEN: &str = "Workspace";
pub(super) const COVERED: &str = "CoveredWorkspace";
/// The context of a binding for both.
pub(super) const ANY: &str = "Workspace || CoveredWorkspace";

/// A pause this long, and the user is not typing on any more.
const TYPED_ON: Duration = Duration::from_millis(700);

/// The keyboard went on to `layer`, or to the panels, as something is gone:
/// no key is for it before [`Workspace::pause`] is over.
pub(super) struct CameBack {
    layer: Option<Layer>,
    /// Only Enter waits: what the user types on is for it.
    only_enter: bool,
}

/// More fields than any window has.
const FIELDS: usize = 1000;

impl Layer {
    /// Whether the focus is in it.
    pub(super) fn has_the_keyboard(self, window: &Window) -> bool {
        let is_it = |context: &KeyContext| context.get(LAYER).is_some_and(|l| l == self.field());
        window.context_stack().iter().any(is_it)
    }

    /// `element` with its key context; its place and size stay its own.
    pub(super) fn mark<E: InteractiveElement>(self, element: E) -> E {
        let mut context = KeyContext::default();
        context.set(LAYER, self.field());
        element.key_context(context)
    }

    /// `content` as this layer, over the whole window.
    pub(super) fn over_all(self, content: impl IntoElement) -> gpui::Div {
        self.mark(gpui::div()).absolute().size_full().child(content)
    }
}

/// Takes the clicks that are not for what is there now
/// ([`Workspace::is_click_for_what_closed`]) before anything else gets them.
pub(super) fn clicks_go_to_what_is_seen(workspace: WeakEntity<Workspace>) -> impl IntoElement {
    let paint = move |_, (), window: &mut Window, _: &mut App| {
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let is_late = workspace.update(cx, |workspace, _| {
                workspace.is_click_for_what_closed(event.click_count, window)
            });
            if is_late.unwrap_or(false) {
                cx.stop_propagation();
            }
        });
    };
    gpui::canvas(|_, _, _| (), paint).absolute().size_0()
}

/// No key goes to what is behind an open layer: the focus is not in it (it
/// went with something that closed, say, or a command took it), so the key is
/// for nobody and the focus goes back.
pub(super) fn keys_go_to_the_layer(window: &Window, cx: &mut Context<Workspace>) -> Subscription {
    let (workspace, ours) = (cx.weak_entity(), window.window_handle());
    cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle() != ours {
            return;
        }
        let Some(workspace) = workspace.upgrade() else {
            return;
        };
        let is_early = workspace.update(cx, |workspace, cx| {
            workspace.see_what_closed(cx);
            workspace.is_stray_key(cx)
                || workspace.repeats_one_from_before(event, window)
                || workspace.is_for_what_closed(&event.keystroke, window, cx)
        });
        if is_early {
            cx.stop_propagation();
            return;
        }
        if workspace.update(cx, |ws, cx| ws.moves_the_viewer(event, window, cx)) {
            cx.stop_propagation();
            return;
        }
        let workspace = workspace.read(cx);
        let Some(layer) = workspace.layer_in_use(window) else {
            return;
        };
        if layer.has_the_keyboard(window) {
            let too_early = match layer {
                Layer::Conflict => {
                    let question = workspace.conflict_dialog.as_ref();
                    question.is_some_and(|q| q.read(cx).takes_no_key(cx))
                }
                Layer::Recovery => {
                    let list = workspace.recovery_dialog.as_ref();
                    list.is_some_and(|list| list.read(cx).takes_no_key(cx))
                }
                _ => false,
            };
            if too_early {
                cx.stop_propagation();
            }
            return;
        }
        if let Some(back) = workspace.focus_in(layer).cloned() {
            window.focus(&back);
        }
        cx.stop_propagation();
    })
}

impl Workspace {
    /// Of the root. While a layer is open it is another one, so that no
    /// binding for the workspace is found.
    pub(super) fn key_context(&self) -> &'static str {
        if self.is_covered() { COVERED } else { OPEN }
    }

    fn one_is_open(&self, is: impl Fn(Kind) -> bool) -> bool {
        let mut all = Layer::ALL.iter();
        all.any(|layer| is(layer.kind()) && layer.is_open(self))
    }

    /// Whether a dialog that takes the keyboard is open.
    pub(super) fn a_dialog_is_open(&self) -> bool {
        self.one_is_open(|kind| matches!(kind, Kind::Dialog | Kind::Search))
    }

    /// The same, but for the search dialog: a job's question, say, that came
    /// up over it.
    pub(super) fn another_dialog_is_open(&self) -> bool {
        self.one_is_open(|kind| kind == Kind::Dialog)
    }

    /// Whether something else than a dialog covers the panels and has the
    /// keyboard.
    pub(super) fn an_overlay_is_open(&self) -> bool {
        self.one_is_open(|kind| matches!(kind, Kind::Viewer | Kind::List))
    }

    /// The same, but for the viewer.
    pub(super) fn a_list_is_open(&self) -> bool {
        self.one_is_open(|kind| kind == Kind::List)
    }

    /// Whether anything lies over the panels: the command line takes no keys.
    pub(crate) fn is_covered(&self) -> bool {
        self.one_is_open(|_| true)
    }

    /// Whether anything else than `layer` does.
    pub(super) fn is_covered_by_more_than(&self, layer: Layer) -> bool {
        let mut all = Layer::ALL.iter();
        all.any(|other| *other != layer && other.is_open(self))
    }

    /// A field the user typed something secret into is gone, and nobody told
    /// him. What he types on goes nowhere, up to the first pause.
    pub(super) fn drop_stray_keys(&mut self, cx: &mut Context<Self>) {
        self.stray_keys_until = Some(cx.background_executor().now() + TYPED_ON);
    }

    fn is_stray_key(&mut self, cx: &mut Context<Self>) -> bool {
        let now = cx.background_executor().now();
        let stray = self.stray_keys_until.is_some_and(|until| now < until);
        self.stray_keys_until = stray.then(|| now + TYPED_ON);
        stray
    }

    /// Every frame, and before every key: a layer that lay over another one is
    /// gone, by itself or with a key that may come twice. What comes next was
    /// not meant for the one below, whose Enter can go on deleting, before the
    /// user has had the time to see it again ([`Pause`]).
    ///
    /// The delete dialog, the attributes and the list of interrupted jobs have
    /// such a pause of their own, for clicks too, which begins again. The other
    /// dialogs get one here. So does a list, the viewer or the search, but only
    /// after a job's question, which comes by itself: from a dialog of theirs,
    /// the password of the file in the viewer, say, the user goes back to them.
    ///
    /// The panels get it as well, with the command line, where Enter runs what
    /// is in it: for every key after a job's question (in a text field for
    /// Enter and Esc: a text without its beginning is another one), and for Enter after
    /// whatever else closed with one, or after a dialog. And so does, for Enter, a dialog opened from
    /// the command palette, by an Enter that may come twice, and the list of
    /// programs, whatever opened it.
    fn see_what_closed(&mut self, cx: &mut Context<Self>) {
        // (No allocation while none is open.)
        let open = Layer::ALL.iter().copied().filter(|l| l.is_open(self));
        let open: Vec<Layer> = open.collect();
        if self.layers_seen == open {
            return;
        }
        let before = std::mem::replace(&mut self.layers_seen, open);
        self.repeats_are_from_before = true;
        let is_gone = |l: &&Layer| !self.layers_seen.contains(l);
        let now = cx.background_executor().now();
        if before
            .iter()
            .filter(is_gone)
            .any(|l| *l == Layer::CommandPalette)
        {
            self.palette_closed = Some(now);
        }
        let Some(&below) = self.layers_seen.last() else {
            let mut closed = before.iter().filter(|l| **l != Layer::Viewer).peekable();
            if closed.peek().is_some() {
                let only_enter = !closed.clone().any(|l| *l == Layer::Conflict);
                // Another key is no half of a double Enter, but an Enter right
                // after the Esc that left a dialog may still be for that.
                if self.enter_was_last || closed.any(|l| l.kind() == Kind::Dialog) {
                    self.wait_for_the_user(None, only_enter, cx);
                }
            }
            return;
        };
        if !before.contains(&below) {
            let by_the_palette = self
                .palette_closed
                .is_some_and(|at| now < at + crate::pause::ENTER_HELD);
            // (The list of programs comes up a while after its key, and starts one.)
            if below == Layer::OpenWith || (by_the_palette && below.kind() == Kind::Dialog) {
                self.wait_for_the_user(Some(below), true, cx);
            }
            return;
        }
        let place = |layer: Layer| Layer::ALL.iter().position(|l| *l == layer);
        let mut closed = before
            .iter()
            .filter(|l| !self.layers_seen.contains(l) && place(**l) > place(below));
        let is_dialog = below.kind() == Kind::Dialog;
        if !closed.any(|l| is_dialog || *l == Layer::Conflict) {
            return;
        }
        self.wait_for_the_user(Some(below), false, cx);
    }

    /// Whether a click or Enter in the list of programs can be for it.
    pub(crate) fn saw_open_with(&self, cx: &App) -> bool {
        let waits = self.came_back.as_ref();
        let waits = waits.is_some_and(|back| back.layer == Some(Layer::OpenWith));
        !waits || self.pause.is_over(cx)
    }

    /// Whether this is one more click of a double click whose first one closed
    /// what it was on, a question or a menu: it is not for the file below.
    fn is_click_for_what_closed(&mut self, count: usize, window: &Window) -> bool {
        let top = Layer::ALL.iter().rev().find(|layer| layer.is_open(self));
        let is_menu = |c: &KeyContext| c.contains("PopupMenu");
        let menu = window.context_stack().iter().any(is_menu);
        if count < 2 {
            self.clicked_on = (top.copied(), menu);
            return false;
        }
        let (layer, on_a_menu) = self.clicked_on;
        (on_a_menu && !menu) || layer.is_some_and(|layer| !layer.is_open(self))
    }

    /// `layer`, or the panels, has the keyboard now, and the user is to see
    /// that first.
    pub(super) fn wait_for_the_user(
        &mut self,
        layer: Option<Layer>,
        only_enter: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(layer) = layer {
            self.hold_answers(layer, cx);
        }
        self.came_back = Some(CameBack { layer, only_enter });
        self.pause = Pause::begun();
        cx.notify();
    }

    /// Whether this is a key held down since before something opened or
    /// closed, to which it belongs, however long it is held.
    fn repeats_one_from_before(&mut self, event: &KeystrokeEvent, window: &Window) -> bool {
        self.repeats_are_from_before &= event.is_held;
        self.enter_was_last = event.keystroke.key == "enter";
        let says_why = matches!(
            self.layer_in_use(window),
            Some(Layer::Delete | Layer::Attributes)
        );
        self.repeats_are_from_before && !says_why
    }

    /// Whether this is Home or End pressed right after the password of the file
    /// in the viewer, which is still being tried. The field takes nothing then,
    /// and the user takes the file for open: it is for that.
    fn moves_the_viewer(
        &self,
        event: &KeystrokeEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(dialog), Some(viewer)) = (&self.password_dialog, &self.viewer) else {
            return false;
        };
        let modifiers = event.keystroke.modifiers;
        let to = match event.keystroke.key.as_str() {
            "home" => Move::Start,
            "end" => Move::End,
            _ => return false,
        };
        if modifiers.shift || modifiers.alt || modifiers.platform {
            return false;
        }
        if !dialog.read(cx).is_trying() || self.layer_in_use(window) != Some(Layer::Password) {
            return false;
        }
        viewer.update(cx, |viewer, cx| viewer.go(to, cx));
        true
    }

    /// The pause of the dialogs that have one of their own.
    fn hold_answers(&self, layer: Layer, cx: &mut Context<Self>) {
        match layer {
            Layer::Recovery => {
                if let Some(list) = &self.recovery_dialog {
                    list.update(cx, |list, cx| list.came_back(cx));
                }
            }
            Layer::Delete => {
                if let Some(dialog) = &self.delete_dialog {
                    dialog.update(cx, |dialog, cx| dialog.hold_enter(cx));
                }
            }
            Layer::Attributes => {
                if let Some(dialog) = &self.attributes_dialog {
                    dialog.update(cx, |dialog, cx| dialog.hold_enter(cx));
                }
            }
            _ => {}
        }
    }

    /// Whether this key was meant for what lay over the layer that has the
    /// keyboard now ([`Self::see_what_closed`]). One that goes on from before
    /// is, however long it is held.
    fn is_for_what_closed(
        &mut self,
        keystroke: &Keystroke,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(back) = &self.came_back else {
            return false;
        };
        if self.pause.takes_a_press(cx) {
            self.came_back = None;
            return false;
        }
        let key = keystroke.key.as_str();
        if back.only_enter && key != "enter" {
            return false;
        }
        // Half a command would be another one, which the next Enter runs, and
        // so would half a name. (Esc empties the command line, and leaves a
        // dialog.)
        let types = keystroke.key_char.is_some()
            && !(keystroke.modifiers.control
                || keystroke.modifiers.alt
                || keystroke.modifiers.platform);
        let goes_on = match back.layer {
            None => self.command_line.read(cx).has_focus(window, cx),
            Some(_) => types && window.context_stack().iter().any(|c| c.contains("Input")),
        };
        if goes_on && key != "enter" && key != "escape" {
            return false;
        }
        // These two say why nothing happens.
        let layer = back.layer;
        !matches!(layer, Some(Layer::Delete | Layer::Attributes))
            && self.layer_in_use(window) == layer
    }

    /// Whether what was typed last was for `layer`: the keyboard was in no
    /// other one when the window was last drawn.
    pub(super) fn has_drawn_the_keyboard_in(&self, layer: Layer) -> bool {
        self.layer_focus.as_ref().is_none_or(|last| last.0 == layer)
    }

    /// Whether the keyboard is in another open layer than `layer`.
    pub(super) fn another_has_the_keyboard(&self, layer: Layer, window: &Window) -> bool {
        let mut others = Layer::ALL.iter().filter(|other| **other != layer);
        others.any(|other| other.is_open(self) && other.has_the_keyboard(window))
    }

    /// The layer that has the keyboard, or else the one on top.
    fn layer_in_use(&self, window: &Window) -> Option<Layer> {
        let open = || Layer::ALL.iter().rev().filter(|layer| layer.is_open(self));
        open()
            .find(|layer| layer.has_the_keyboard(window))
            .or_else(|| open().next())
            .copied()
    }

    /// Tab, Shift+Tab: to the next field of the open dialog. What has no
    /// other field keeps the focus where it is.
    pub(super) fn tab_within_the_layer(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(layer) = self.layer_in_use(window) else {
            // A context menu has no fields either.
            if !window
                .context_stack()
                .iter()
                .any(|c| c.contains("PopupMenu"))
            {
                cx.propagate();
            }
            return;
        };
        let start = window.focused(cx);
        let mut first = None;
        for _ in 0..FIELDS {
            if forward {
                window.focus_next();
            } else {
                window.focus_prev();
            }
            if layer.has_the_keyboard(window) {
                return;
            }
            let now = window.focused(cx);
            if now == start || (first.is_some() && now == first) {
                break;
            }
            first = first.or(now);
        }
        if let Some(back) = self.focus_in(layer).cloned().or(start) {
            window.focus(&back);
        }
    }

    fn focus_in(&self, layer: Layer) -> Option<&FocusHandle> {
        let last = self.layer_focus.as_ref().filter(|last| last.0 == layer);
        last.map(|(_, handle)| handle)
    }

    /// Every frame: remembers which field of the open layer has the focus,
    /// gives it back when the command line got it, and tells that whether it
    /// takes keys.
    pub(super) fn keep_the_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.see_what_closed(cx);
        Pause::drawn(self, |this| &mut this.pause, cx);
        Pause::drawn(self, |this| &mut this.paste_pause, cx);
        Pause::drawn(self, |this| &mut this.hotlist_pause, cx);
        // Before the first frame nothing has a key context, and no key came.
        if !std::mem::replace(&mut self.was_drawn, true) {
            let covered = self.is_covered();
            self.command_line
                .update(cx, |line, cx| line.set_covered(covered, cx));
            return;
        }
        let layer = self.layer_in_use(window);
        if let Some(layer) = layer
            && layer.has_the_keyboard(window)
        {
            self.layer_focus = window.focused(cx).map(|handle| (layer, handle));
        } else if let Some(layer) = layer
            && self.command_line.read(cx).has_focus(window, cx)
            && let Some(back) = self.focus_in(layer)
        {
            window.focus(back);
        } else if layer.is_none() {
            self.layer_focus = None;
        }
        let covered = self.is_covered();
        self.command_line
            .update(cx, |line, cx| line.set_covered(covered, cx));
    }
}
