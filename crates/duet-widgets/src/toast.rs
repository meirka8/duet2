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
//! enough to leave the names in the panel readable; a line counts the others. A
//! click takes one down, and Esc in a panel those that are drawn, the others coming
//! next (`WindowExt::dismiss_notifications`); one with commands only its x or
//! Shift+Esc, which takes down all (`WindowExt::clear_notifications`;
//! [`with_commands`]). An error stays until then; the others go by themselves after
//! five seconds. A text too long for the window scrolls.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Context, DismissEvent, Div, Entity, EntityId, Global,
    MouseButton, Pixels, Point, ScrollHandle, SharedString, Window, WindowId, canvas, deferred,
    div, point, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component::notification::{Notification as Upstream, NotificationType};
use gpui_component::{Icon, IconName};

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

/// The space to the right of them.
const RIGHT: Pixels = px(20.);

/// The space between two.
const GAP: Pixels = px(8.);

/// What there is below them in a window, as long as none was drawn there: the
/// footer, the command line and the keys.
const BELOW: Pixels = px(120.);

/// Less than this above the commands of a notice, and they scroll with its text.
const TEXT_ABOVE_COMMANDS: Pixels = px(40.);

/// The room they share in a window ([`layer`]).
#[derive(Clone)]
struct Room {
    /// The newest [`MOST_SHOWN`], to be drawn: the room is shared between them.
    /// One that does not fit after all waits ([`placed`]), and its share is not
    /// handed on to the others.
    shown: Vec<EntityId>,
    /// How high the content of each would be with room enough, once drawn.
    needed: HashMap<EntityId, Pixels>,
    /// From where the lowest one is to end ([`ABOVE_FOOTER`] above the bottom of
    /// the place they are drawn in) to the end of the window, as last laid out. Not
    /// from where it was drawn: that is lower when it had to begin at the top.
    below: Pixels,
    /// From the top of the window to that of the place they are drawn in: a title
    /// bar of Duet's own, if there is one.
    top: Pixels,
    /// What the line that counts those not drawn takes above them, if there is one.
    above: Pixels,
}

#[derive(Default)]
struct Rooms(HashMap<WindowId, Room>);

impl Global for Rooms {}

/// The most height the content of one may have, for all of them to be inside the
/// window with their first line. What the short ones leave is for the long ones.
fn most_height(window: &Window, cx: &App) -> Pixels {
    let id = window.window_handle().window_id();
    let rooms = cx.try_global::<Rooms>();
    let room = rooms.and_then(|rooms| rooms.0.get(&id));
    let below = room.map_or(BELOW, |room| room.below);
    // (One not drawn yet can be of any height.)
    let needed = room.map_or(vec![Pixels::MAX], |room| {
        let needed = |note| room.needed.get(note).copied().unwrap_or(Pixels::MAX);
        room.shown.iter().map(needed).collect()
    });
    let count = needed.len().max(1) as f32;
    let above = room.map_or(px(0.), |room| room.above);
    let top = room.map_or(px(0.), |room| room.top);
    let all =
        window.viewport_size().height - below - (top + BELOW_TOP) - above - GAP * (count - 1.);
    // Its padding and border (the frame is upstream's).
    let frame = window.rem_size() * 1.75 + px(2.);
    share(all - frame * count, needed).max(px(20.))
}

/// The most each may take of `all`, so that together they fit: those that need
/// less leave the rest to the others.
fn share(all: Pixels, mut needed: Vec<Pixels>) -> Pixels {
    needed.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let (mut left, count) = (all, needed.len());
    for (ix, needed) in needed.into_iter().enumerate() {
        let most = left / ((count - ix) as f32);
        if needed > most {
            return most;
        }
        left -= needed;
    }
    all
}

/// Of one notice, as last drawn.
#[derive(Clone, Default)]
struct Drawn {
    scroll: ScrollHandle,
    /// The height of its commands.
    commands: Rc<Cell<Pixels>>,
    /// That of all of it, but for the line that says that it scrolls: that line
    /// alone is no reason for itself.
    needed: Rc<Cell<Pixels>>,
}

/// What a notice says, for the space there is: a text that scrolls, with a line
/// that says so, `commands` below it, always in sight, and an x beside it.
fn told(
    drawn: &Drawn,
    message: SharedString,
    commands: Option<AnyElement>,
    window: &Window,
    cx: &mut Context<Upstream>,
) -> AnyElement {
    let note = cx.entity_id();
    let height = most_height(window, cx);
    let has_commands = commands.is_some();
    let apart = height >= drawn.commands.get() + TEXT_ABOVE_COMMANDS;
    let (inside, pinned) = if apart {
        (None, commands)
    } else {
        (commands, None)
    };
    let scrolls = drawn.needed.get() > height + px(0.5);
    let is_at_end = drawn.scroll.offset().y <= px(1.) - drawn.scroll.max_offset().height;
    let cue = (scrolls && height >= px(60.)).then(|| {
        div()
            .flex_none()
            .debug_selector(|| "notice-scrolls".to_string())
            .text_xs()
            .child(match is_at_end {
                false => "\u{25be} Scroll down for the rest",
                true => "\u{25b4} Scroll up for the beginning",
            })
    });
    let (drawn, drawn_scroll) = (drawn.clone(), drawn.scroll.clone());
    let told = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .max_h(height)
        .on_children_prepainted(move |areas, window, cx| {
            let text = drawn.scroll.bounds().size.height + drawn.scroll.max_offset().height;
            let mut needed = text;
            if has_commands && apart {
                let commands = areas.last().map_or(px(0.), |area| area.size.height);
                drawn.commands.set(commands);
                needed += commands;
            }
            let id = window.window_handle().window_id();
            let room = cx.default_global::<Rooms>().0.get_mut(&id);
            drawn.needed.set(needed);
            let is_new = room.is_some_and(|room| {
                let before = room.needed.insert(note, needed);
                before.is_none_or(|before| (before - needed).abs() > px(0.5))
            });
            if is_new {
                window.on_next_frame(|window, _| window.refresh());
            }
        })
        .child(
            div()
                .id("notice-text")
                .debug_selector(|| "notice-text".to_string())
                .min_h(px(0.))
                .text_sm()
                .overflow_y_scroll()
                .track_scroll(&drawn_scroll)
                .child(message)
                .children(inside),
        )
        .children(cue)
        .children(pinned);
    // Upstream's own is drawn only under the mouse, and there exactly on top of
    // this one.
    let close = div()
        .id("notice-close")
        .debug_selector(|| "notice-close".to_string())
        .flex_none()
        .w_4()
        .h_5()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_click(cx.listener(|note, _, window, cx| note.dismiss(window, cx)))
        .child(Icon::new(IconName::Close).size_3());
    div()
        .flex()
        .items_start()
        .gap_1()
        .child(told)
        .child(close)
        .into_any_element()
}

fn made(kind: NotificationType, message: impl Into<SharedString>) -> Notification {
    let message = message.into();
    let (note, drawn) = (Upstream::new().with_type(kind), Drawn::default());
    note.content(move |_, window, cx| told(&drawn, message.clone(), None, window, cx))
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
/// them, without an end of line after the last. No other click takes it down than
/// one on its x, nor does Esc alone if it is shown with
/// `WindowExt::push_notification_to_keep`.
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
    let several = commands.len() > 1;
    let (message, commands) = (message.into(), SharedString::from(commands.join("\n")));
    let (copy, was_copied) = (Rc::new(copy), Rc::new(Cell::new(false)));
    let drawn = Drawn::default();
    let note = Upstream::new().with_type(kind).autohide(false);
    note.content(move |_, window, cx| {
        let (copy, copied) = (copy.clone(), commands.clone());
        let done = was_copied.clone();
        let selector = match was_copied.get() {
            false => "notice-copy",
            true => "notice-copied",
        };
        let copy_hint = match (was_copied.get(), several) {
            (false, false) => "Click to copy.",
            (false, true) => "Click to copy all lines.",
            (true, _) => "Copied.",
        };
        let hint = format!(
            "{copy_hint} The \u{d7} closes this; in a panel, Shift+Esc closes all notices."
        );
        let lines = div()
            .id("notice-commands")
            .debug_selector(|| "notice-commands".to_string())
            .flex_none()
            .pt_2()
            .text_sm()
            .cursor_pointer()
            .on_click(move |_, window, cx| {
                copy(copied.to_string(), cx);
                done.set(true);
                window.refresh();
            })
            .child(div().font_family("monospace").child(commands.clone()))
            .child(
                div()
                    .debug_selector(move || selector.to_string())
                    .text_xs()
                    .child(hint),
            );
        let lines = Some(lines.into_any_element());
        told(&drawn, message.clone(), lines, window, cx)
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

/// Those that a click or Esc alone does not take down.
#[derive(Default)]
struct Kept(HashSet<EntityId>);

impl Global for Kept {}

pub(crate) fn keep(note: EntityId, cx: &mut App) {
    cx.default_global::<Kept>().0.insert(note);
}

pub(crate) fn is_kept(note: EntityId, cx: &App) -> bool {
    cx.try_global::<Kept>()
        .is_some_and(|kept| kept.0.contains(&note))
}

/// Forgets the windows that were closed.
fn forget_closed(cx: &mut App) {
    let open: HashSet<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    cx.default_global::<Rooms>()
        .0
        .retain(|id, _| open.contains(id));
    cx.default_global::<Areas>()
        .0
        .retain(|id, _| open.contains(id));
}

/// A notification, and where it is.
type Area = (Entity<Notification>, Bounds<Pixels>);

/// The notifications of each window that were last drawn, and where.
#[derive(Default)]
struct Areas(HashMap<WindowId, Vec<Area>>);

impl Global for Areas {}

fn drawn<'a>(window: &Window, cx: &'a App) -> &'a [Area] {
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

/// Takes down those that are drawn, but for those to keep (`keep`). The others
/// had no room yet, so nobody has read them: they come next.
pub(crate) fn dismiss_drawn(window: &mut Window, cx: &mut App) {
    for (note, _) in drawn(window, cx).to_vec() {
        if !is_kept(note.entity_id(), cx) {
            note.update(cx, |_, cx| cx.emit(DismissEvent));
        }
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
        if cx.has_global::<Rooms>() {
            let id = window.window_handle().window_id();
            cx.global_mut::<Rooms>().0.remove(&id);
        }
        return None;
    }
    let id = window.window_handle().window_id();
    let shown = all.iter().skip(all.len().saturating_sub(MOST_SHOWN));
    let notes: Vec<EntityId> = shown.clone().map(|note| note.entity_id()).collect();
    if !cx.default_global::<Rooms>().0.contains_key(&id) {
        forget_closed(cx);
    }
    let room = cx.default_global::<Rooms>().0.entry(id).or_insert(Room {
        shown: Vec::new(),
        needed: HashMap::new(),
        below: BELOW,
        top: px(0.),
        above: px(0.),
    });
    room.needed.retain(|note, _| notes.contains(note));
    room.shown = notes;
    let list = canvas(
        move |bounds, window, cx| {
            let (elements, areas, line) = placed(&all, bounds, window, cx);
            let id = window.window_handle().window_id();
            // Of the place, not of the lowest one: that is lower when it had to
            // begin at the top, and would leave it ever more room.
            let below = window.viewport_size().height - (bounds.bottom() - ABOVE_FOOTER);
            let top = bounds.top();
            let above = match all.len() > MOST_SHOWN {
                true => line + GAP,
                false => px(0.),
            };
            let room = cx.default_global::<Rooms>().0.get_mut(&id);
            let changed =
                |room: &&mut Room| room.below != below || room.top != top || room.above != above;
            if let Some(room) = room.filter(changed) {
                (room.below, room.top, room.above) = (below, top, above);
                window.on_next_frame(|window, _| window.refresh());
            }
            cx.default_global::<Areas>().0.insert(id, areas);
            elements
        },
        |_, elements, window, cx| {
            // The oldest first: top to bottom, and the newest last, on top (tests find
            // it by "notice").
            for mut element in elements.into_iter().rev() {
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

/// The elements in their places in `bounds`, the newest lowest and first. That one
/// is drawn however little room there is, from its beginning. With them, the
/// height of the line that counts those not drawn.
fn placed(
    all: &[Entity<Notification>],
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> (Vec<AnyElement>, Vec<Area>, Pixels) {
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
        let element = over_all().debug_selector(|| "notice".to_string()).w(width);
        let mut element = element.child(note.clone()).into_any_element();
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
    (elements, areas, line_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two short ones leave their room to the long one, and all of them together
    /// take no more than there is.
    #[test]
    fn the_room_short_notices_do_not_need_is_for_the_long_one() {
        let of = |all: f32, needed: &[f32]| {
            f32::from(share(px(all), needed.iter().map(|n| px(*n)).collect()))
        };
        assert_eq!(of(300., &[900., 20., 40.]), 240.);
        assert_eq!(of(300., &[900., 20., 700.]), 140.);
        assert_eq!(of(300., &[900., 900., 900.]), 100.);
        assert_eq!(of(300., &[20., 40.]), 300.);
        assert_eq!(of(300., &[f32::MAX]), 300.);
        assert_eq!(of(300., &[]), 300.);
    }

    #[gpui::test]
    fn a_closed_window_is_forgotten(cx: &mut gpui::TestAppContext) {
        let [closed, open] = [(), ()].map(|()| cx.add_window(|_, _| gpui::Empty));
        cx.update(|cx| {
            for window in [closed, open] {
                let room = Room {
                    shown: Vec::new(),
                    needed: HashMap::new(),
                    below: BELOW,
                    top: px(0.),
                    above: px(0.),
                };
                let id = window.window_id();
                cx.default_global::<Rooms>().0.insert(id, room);
                cx.default_global::<Areas>().0.insert(id, Vec::new());
            }
        });
        closed
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.update(|cx| {
            forget_closed(cx);
            let rooms: Vec<_> = cx.global::<Rooms>().0.keys().copied().collect();
            let areas: Vec<_> = cx.global::<Areas>().0.keys().copied().collect();
            assert_eq!(rooms, [open.window_id()]);
            assert_eq!(areas, [open.window_id()]);
        });
    }
}
