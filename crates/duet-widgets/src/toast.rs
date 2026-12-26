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
//! the panel readable. A click takes one down (one with a command only its x,
//! [`with_commands`]). An error stays until then
//! (or until `WindowExt::clear_notifications`); the others go by themselves
//! after five seconds. A text too long for the window scrolls.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Global, MouseButton, Pixels, Point, SharedString, Window, WindowId,
    deferred, div, px,
};
use gpui_component::notification::{Notification as Upstream, NotificationType};

use crate::layout::WindowExt as _;
use crate::theme::TokenPalette;

/// What `WindowExt::push_notification` takes, made by the functions below.
pub type Notification = Upstream;

/// How many are drawn at once: the newest. Older ones come back as these go.
pub const MOST_SHOWN: usize = 3;

const WIDTH: Pixels = px(320.);

/// The space left below them: the footer of a panel stays visible.
const ABOVE_FOOTER: Pixels = px(40.);

/// The space left above them.
const BELOW_TOP: Pixels = px(8.);

/// The space between two.
const GAP: Pixels = px(8.);

/// What there is below them in a window, as long as none was drawn there: the
/// footer, the command line and the keys.
const BELOW: Pixels = px(120.);

/// The room they share in a window ([`layer`]).
#[derive(Clone, Copy)]
struct Room {
    /// How many are drawn.
    count: usize,
    /// From the lowest one to the end of the window, as last drawn.
    below: Pixels,
}

#[derive(Default)]
struct Rooms(HashMap<WindowId, Room>);

impl Global for Rooms {}

/// The most height the text of one may have, for all of them to be inside the
/// window with their first line.
fn most_height(window: &Window, cx: &App) -> Pixels {
    let id = window.window_handle().window_id();
    let rooms = cx.try_global::<Rooms>();
    let room = rooms.and_then(|rooms| rooms.0.get(&id)).copied();
    let (count, below) = room.map_or((1, BELOW), |room| (room.count.max(1), room.below));
    let count = count as f32;
    let room = window.viewport_size().height - below - BELOW_TOP - GAP * (count - 1.);
    // Its padding and border (the frame is upstream's).
    let frame = window.rem_size() * 1.75 + px(2.);
    (room / count - frame).max(px(20.))
}

/// What a notice says, for the space there is.
fn told(message: SharedString, below: Option<AnyElement>, window: &Window, cx: &App) -> AnyElement {
    div()
        .id("notice-text")
        .text_sm()
        .max_h(most_height(window, cx))
        .overflow_y_scroll()
        .child(message)
        .children(below)
        .into_any_element()
}

fn made(kind: NotificationType, message: impl Into<SharedString>) -> Notification {
    let message = message.into();
    let note = Upstream::new().with_type(kind);
    note.content(move |_, window, cx| told(message.clone(), None, window, cx))
}

fn dismissed_by_click(note: Notification) -> Notification {
    note.on_click(|_, _, _| {})
}

/// Something the user may want to know.
pub fn info(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(made(NotificationType::Info, message))
}

/// [`info`] about something that is going on: stays until it is removed
/// (`WindowExt::remove_notification`) or dismissed.
pub fn going_on(message: impl Into<SharedString>) -> Notification {
    info(message).autohide(false)
}

/// Something done that shows nowhere else.
pub fn success(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(made(NotificationType::Success, message))
}

/// Something that needs a look.
pub fn warning(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(made(NotificationType::Warning, message))
}

/// [`warning`], but not to be missed: stays until dismissed.
pub fn warning_that_stays(message: impl Into<SharedString>) -> Notification {
    warning(message).autohide(false)
}

/// Something that failed. Stays until dismissed.
pub fn error(message: impl Into<SharedString>) -> Notification {
    dismissed_by_click(made(NotificationType::Error, message)).autohide(false)
}

/// An [`error`], or else a [`warning`], with `commands` to type somewhere else
/// below it, each on a line of its own. A click on them calls `copy` with all of
/// them. It stays until its x is clicked: no other click takes it down.
pub fn with_commands(
    is_error: bool,
    message: impl Into<SharedString>,
    commands: &[String],
    copy: impl Fn(String, &mut App) + 'static,
) -> Notification {
    let kind = match is_error {
        true => NotificationType::Error,
        false => NotificationType::Warning,
    };
    let (message, commands) = (message.into(), SharedString::from(commands.join("\n")));
    let copy = Rc::new(copy);
    let note = Upstream::new().with_type(kind).autohide(false);
    note.content(move |_, window, cx| {
        let (copy, copied) = (copy.clone(), commands.clone());
        let lines = div()
            .id("notice-commands")
            .debug_selector(|| "notice-commands".to_string())
            .mt_2()
            .cursor_pointer()
            .on_click(move |_, _, cx| copy(copied.to_string(), cx))
            .child(div().font_family("monospace").child(commands.clone()))
            .child(div().text_xs().child("Click to copy"));
        told(message.clone(), Some(lines.into_any_element()), window, cx)
    })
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
    let id = window.window_handle().window_id();
    let count = all.len().min(MOST_SHOWN);
    let rooms = &mut cx.default_global::<Rooms>().0;
    let below = rooms.get(&id).map_or(BELOW, |room| room.below);
    rooms.insert(id, Room { count, below });
    let shown = all.iter().skip(all.len() - count);
    let shown = shown.cloned().map(|note| {
        div()
            .debug_selector(|| "notice".to_string())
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
        .gap(GAP)
        .on_children_prepainted(|areas, window, cx| {
            let id = window.window_handle().window_id();
            if let Some(lowest) = areas.last() {
                let below = window.viewport_size().height - lowest.bottom();
                let room = cx.default_global::<Rooms>().0.get_mut(&id);
                if let Some(room) = room.filter(|room| room.below != below) {
                    room.below = below;
                    window.on_next_frame(|window, _| window.refresh());
                }
            }
            cx.default_global::<Areas>().0.insert(id, areas);
        })
        .children(shown);
    Some(deferred(list).with_priority(1000))
}
