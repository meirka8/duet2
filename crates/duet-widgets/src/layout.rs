// SPDX-License-Identifier: MIT
//! Flex-layout helper façade over `gpui_component::styled` (R-G7).
//! `h_flex`/`v_flex` are `gpui-component` conveniences (a `Div` pre
//! -configured as a horizontal/vertical flex container), not part of
//! T-4.1.2's AC widget list, but `duet-ui`'s root view already builds its
//! layout with them, so -- same reasoning as `theme.rs` -- they must be
//! re-exported here for `duet-ui` to stop importing `gpui_component`
//! directly.
//!
//! [`Root`] is `gpui-component`'s required window-root wrapper: several
//! widgets (`Input` among them, per T-4.1.2/T-4.1.4's `S-6` spike finding)
//! call `gpui_component::Root::read`/`Root::update` internally and panic
//! (`unwrap()` on `window.root::<Root>()`) if the window's actual root
//! view isn't one. Every `duet-ui` window-open callback must wrap its real
//! root view in `Root::new(view, window, cx)` rather than returning that
//! view directly -- see `duet-ui::workspace::run`.
//!
//! [`WindowExt`] is the notifications of a window, which `Root` keeps: its
//! methods require exactly the `Root`-wrapped window this module's own doc
//! comment describes, and panic without it. `Root` does not draw them: the
//! window's own view must, with [`crate::toast::layer`]. Without it
//! `push_notification` shows nothing.
//!
//! [`ClickOutside`] closes a dialog on a click beside it, and not on one on
//! a notification that happens to be over it.
//!
//! [`TitleBar`] is the other half of `Root`'s window-chrome story: `Root::
//! render` already wraps its content in `gpui_component::window_border()`
//! (resize-edge hit-testing and the drop shadow on a client-decorated
//! window), but draws no titlebar of its own -- that's left entirely to
//! the consuming app. On Linux, GPUI asks for *server* decorations, and a
//! window the compositor declines to decorate (GNOME's Mutter offers no
//! xdg-decoration) stays *client*-decorated: without `TitleBar` it then
//! has no drag-to-move, no minimize/maximize, and no visible window
//! controls at all -- `Root`'s own resize handling still works (it's
//! decoration-aware), but there is nothing to grab. Where the compositor
//! does decorate (COSMIC, KDE), drawing `TitleBar` as well gives two
//! title bars, so `duet-ui` draws it only while
//! `compat::is_client_decorated` holds. `duet-ui::workspace::run` pairs
//! this with `TitleBar::title_bar_options()` for the window's own
//! `WindowOptions::titlebar` field.

use std::rc::Rc;

use gpui::{
    App, Entity, InteractiveElement, MouseDownEvent, ParentElement, Styled as _, Window, canvas,
};
use gpui_component::WindowExt as Upstream;

use gpui_component::notification::Notification as Shown;

use crate::toast::{self, Notification};

pub use gpui_component::{Root, TitleBar, h_flex, v_flex};

/// The notifications of a window whose root is a [`Root`].
pub trait WindowExt {
    /// Shows `note`, in place of one with the same id.
    fn push_notification(&mut self, note: Notification, cx: &mut App);
    /// Shows `note`, which its x takes down and Shift+Esc, but not
    /// [`dismiss_notifications`](Self::dismiss_notifications).
    fn push_notification_to_keep(&mut self, note: Notification, cx: &mut App);
    /// All there are, oldest first, shown or not.
    fn notifications(&mut self, cx: &mut App) -> Rc<Vec<Entity<Shown>>>;
    /// Whether there is the one pushed with `Notification::id::<T>()`, shown or
    /// not.
    fn has_notification<T: 'static>(&mut self, cx: &mut App) -> bool;
    /// Takes down the one pushed with `Notification::id::<T>()`.
    fn remove_notification<T: 'static>(&mut self, cx: &mut App);
    /// Takes down those that are drawn, but for those to keep: what Esc does. The
    /// ones there was no room for come next.
    fn dismiss_notifications(&mut self, cx: &mut App);
    /// Takes all of them down, drawn or not: what Shift+Esc does.
    fn clear_notifications(&mut self, cx: &mut App);
}

impl WindowExt for Window {
    fn push_notification(&mut self, note: Notification, cx: &mut App) {
        toast::push(note, self, cx);
    }

    fn push_notification_to_keep(&mut self, note: Notification, cx: &mut App) {
        WindowExt::push_notification(self, note, cx);
        let all = WindowExt::notifications(self, cx);
        if let Some(note) = all.last() {
            toast::keep(note.entity_id(), cx);
        }
    }

    fn notifications(&mut self, cx: &mut App) -> Rc<Vec<Entity<Shown>>> {
        Upstream::notifications(self, cx)
    }

    fn has_notification<T: 'static>(&mut self, cx: &mut App) -> bool {
        toast::has::<T>(self, cx)
    }

    fn remove_notification<T: 'static>(&mut self, cx: &mut App) {
        Upstream::remove_notification::<T>(self, cx);
    }

    fn dismiss_notifications(&mut self, cx: &mut App) {
        toast::dismiss_drawn(self, cx);
    }

    fn clear_notifications(&mut self, cx: &mut App) {
        Upstream::clear_notifications(self, cx);
    }
}

/// What notifications are never drawn over.
pub trait ClearOfNotices: ParentElement + Sized {
    /// Keeps this element, the card of a dialog, clear of them.
    fn clear_of_notices(self) -> Self {
        let here = canvas(
            |bounds, window, cx| toast::note_dialog(bounds, window, cx),
            |_, (), _, _| {},
        );
        self.child(here.absolute().inset_0())
    }
}

impl<E: ParentElement> ClearOfNotices for E {}

/// What a dialog closes on.
pub trait ClickOutside: InteractiveElement {
    /// Calls `listener` when a mouse button goes down outside this element,
    /// unless on a notification: that is about the notification.
    fn on_click_outside(
        self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_mouse_down_out(move |event, window, cx| {
            if !toast::is_at(event.position, window, cx) {
                listener(event, window, cx);
            }
        })
    }
}

impl<E: InteractiveElement> ClickOutside for E {}
