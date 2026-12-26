// SPDX-License-Identifier: MIT
//! Toast/notification façade over `gpui_component::notification` (R-G7).
//!
//! Named `toast` here rather than `notification` (the upstream module
//! name) deliberately: the AC for this façade (`documentation/task.md`
//! T-4.1.2) enumerates "toast" as the widget category, and keeping our
//! own naming independent of upstream's means a future fork or
//! replacement doesn't have to match `gpui-component`'s vocabulary, only
//! this module's.

//!
//! The look and place are Duet's: at the bottom right of the panels
//! ([`layer`]), at most [`MOST_SHOWN`], narrow enough to leave the names in
//! the panel readable. A click takes one down. An error stays until then
//! (or until `WindowExt::clear_notifications`); the others go by themselves
//! after five seconds.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Global, MouseButton, Pixels, Point, SharedString, Window, WindowId, deferred, div,
    px,
};
use gpui_component::notification::Notification as Upstream;

use crate::layout::WindowExt as _;
use crate::theme::TokenPalette;

/// What `WindowExt::push_notification` takes, made by the functions below.
pub type Notification = Upstream;

/// How many are drawn at once: the newest. Older ones come back as these go.
pub const MOST_SHOWN: usize = 3;

const WIDTH: Pixels = px(320.);

/// The space left below them: the footer of a panel stays visible.
const ABOVE_FOOTER: Pixels = px(40.);

fn dismissed_by_click(note: Notification) -> Notification {
    note.on_click(|_, _, _| {})
}

/// Something the user may want to know.
pub fn info(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(Upstream::info(message))
}

/// [`info`] about something that is going on: stays until it is removed
/// (`WindowExt::remove_notification`) or dismissed.
pub fn going_on(message: impl Into<SharedString>) -> Notification {
    info(message).autohide(false)
}

/// Something done that shows nowhere else.
pub fn success(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(Upstream::success(message))
}

/// Something that needs a look.
pub fn warning(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(Upstream::warning(message))
}

/// [`warning`], but not to be missed: stays until dismissed.
pub fn warning_that_stays(message: impl Into<SharedString>) -> Notification {
    warning(message).autohide(false)
}

/// Something that failed. Stays until dismissed.
pub fn error(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(Upstream::error(message)).autohide(false)
}

/// `note` in Duet's looks.
pub(crate) fn styled(note: Notification, cx: &App) -> Notification {
    let note = note.w(WIDTH).max_w_full();
    match cx.try_global::<TokenPalette>() {
        Some(tokens) => note.border_color(tokens.color.panel_fg_inactive),
        None => note,
    }
}

/// Where the notifications of each window were last drawn.
#[derive(Default)]
struct Areas(HashMap<WindowId, Vec<Bounds<Pixels>>>);

impl Global for Areas {}

/// Whether a notification is drawn at `position`.
pub(crate) fn is_at(position: Point<Pixels>, window: &Window, cx: &App) -> bool {
    let id = window.window_handle().window_id();
    cx.try_global::<Areas>()
        .and_then(|areas| areas.0.get(&id))
        .is_some_and(|areas| areas.iter().any(|area| area.contains(&position)))
}

/// The newest notifications of `window`, for the bottom right corner of the
/// (`relative`) element this is a child of, over everything else.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<impl IntoElement + use<>> {
    let all = window.notifications(cx);
    if all.is_empty() {
        if cx.has_global::<Areas>() {
            let id = window.window_handle().window_id();
            cx.global_mut::<Areas>().0.remove(&id);
        }
        return None;
    }
    let shown = all.iter().skip(all.len().saturating_sub(MOST_SHOWN));
    let shown = shown.cloned().map(|note| {
        div()
            .max_w_full()
            // Not for what is under it, and the keyboard stays where it is.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .child(note)
    });
    let list = div()
        .absolute()
        .bottom(ABOVE_FOOTER)
        .right(px(20.))
        .max_w_full()
        .flex()
        .flex_col()
        .items_end()
        .gap_2()
        .on_children_prepainted(|areas, window, cx| {
            let id = window.window_handle().window_id();
            cx.default_global::<Areas>().0.insert(id, areas);
        })
        .children(shown);
    Some(deferred(list).with_priority(1000))
}
