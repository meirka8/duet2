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
//! ([`layer`]), at most [`MOST_SHOWN`] and no more than there is room for, narrow
//! enough to leave the names in the panel readable. A click takes one down. An
//! error stays until then (or until `WindowExt::clear_drawn_notifications`); the
//! others go by themselves after five seconds.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, DismissEvent, Div, Entity, Global, MouseButton,
    Pixels, Point, SharedString, Window, WindowId, canvas, deferred, div, point, px, size,
};
use gpui_component::ActiveTheme as _;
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

/// The space to the right of them, and between two.
const RIGHT: Pixels = px(20.);
const GAP: Pixels = px(8.);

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

/// A notification, and where it is.
type Drawn = (Entity<Notification>, Bounds<Pixels>);

/// The notifications of each window that were last drawn, and where.
#[derive(Default)]
struct Areas(HashMap<WindowId, Vec<Drawn>>);

impl Global for Areas {}

fn drawn<'a>(window: &Window, cx: &'a App) -> &'a [Drawn] {
    let id = window.window_handle().window_id();
    cx.try_global::<Areas>()
        .and_then(|areas| areas.0.get(&id))
        .map_or(&[], Vec::as_slice)
}

/// Whether a notification is drawn at `position`.
pub(crate) fn is_at(position: Point<Pixels>, window: &Window, cx: &App) -> bool {
    drawn(window, cx)
        .iter()
        .any(|(_, area)| area.contains(&position))
}

/// Takes down those that are drawn. The others had no room yet, so nobody has
/// read them: they come next.
pub(crate) fn clear_drawn(window: &mut Window, cx: &mut App) {
    for (note, _) in drawn(window, cx).to_vec() {
        note.update(cx, |_, cx| cx.emit(DismissEvent));
    }
    window.refresh();
}

/// The newest notifications of `window`, for the bottom right corner of the
/// (`relative`) element this is a child of, over everything else: as many as it
/// has room for from top to bottom, and how many more there are.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<impl IntoElement + use<>> {
    let all = window.notifications(cx);
    if all.is_empty() {
        if cx.has_global::<Areas>() {
            let id = window.window_handle().window_id();
            cx.global_mut::<Areas>().0.remove(&id);
        }
        return None;
    }
    let list = canvas(
        move |bounds, window, cx| {
            let (elements, areas) = placed(&all, bounds, window, cx);
            let id = window.window_handle().window_id();
            cx.default_global::<Areas>().0.insert(id, areas);
            elements
        },
        |_, elements, window, cx| {
            for mut element in elements {
                element.paint(window, cx);
            }
        },
    );
    Some(deferred(list.absolute().inset_0()).with_priority(1000))
}

/// Swallows the mouse: it is not for what is under a notification, and the
/// keyboard stays where it is.
fn over_all() -> Div {
    div()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

/// Says that `count` are not drawn.
fn more(count: usize, cx: &App) -> AnyElement {
    let text = match count {
        1 => "1 more notice".to_string(),
        n => format!("{n} more notices"),
    };
    let theme = cx.theme();
    let border = cx
        .try_global::<TokenPalette>()
        .map_or(theme.border, |tokens| tokens.color.panel_fg_inactive);
    over_all()
        .debug_selector(|| "more-notices".to_string())
        .px_3()
        .py_1()
        .text_sm()
        .whitespace_nowrap()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .child(text)
        .into_any_element()
}

/// The elements in their places in `bounds`, the newest lowest. That one is drawn
/// however little room there is, from its beginning.
fn placed(
    all: &[Entity<Notification>],
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> (Vec<AnyElement>, Vec<Drawn>) {
    let width = WIDTH.min(bounds.size.width);
    let left_of = |width: Pixels| (bounds.right() - RIGHT - width).max(bounds.left());
    let of_note = size(AvailableSpace::Definite(width), AvailableSpace::MinContent);
    let of_line = size(AvailableSpace::MaxContent, AvailableSpace::MinContent);
    let line_height = more(all.len(), cx)
        .layout_as_root(of_line, window, cx)
        .height;
    let (mut elements, mut areas) = (Vec::new(), Vec::new());
    let mut bottom = bounds.bottom() - ABOVE_FOOTER;
    for (ix, note) in all.iter().enumerate().rev().take(MOST_SHOWN) {
        let mut element = over_all().w(width).child(note.clone()).into_any_element();
        let size = element.layout_as_root(of_note, window, cx);
        // Those before it take a line, if none of them has room.
        let line = if ix > 0 { line_height + GAP } else { px(0.) };
        if !areas.is_empty() && bottom - size.height - line < bounds.top() {
            break;
        }
        let top = (bottom - size.height).max(bounds.top());
        let origin = point(left_of(size.width), top);
        element.prepaint_at(origin, window, cx);
        elements.push(element);
        areas.push((note.clone(), Bounds { origin, size }));
        bottom = top - GAP;
    }
    let left = all.len() - areas.len();
    if left > 0 {
        let mut line = more(left, cx);
        let size = line.layout_as_root(of_line, window, cx);
        let top = (bottom - size.height).max(bounds.top());
        line.prepaint_at(point(left_of(size.width), top), window, cx);
        elements.push(line);
    }
    (elements, areas)
}
