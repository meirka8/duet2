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
//! they were there to be read for [`LASTS`]. One that waits for room keeps its
//! time. A text too long for the window scrolls. None is ever over a dialog
//! ([`note_dialog`]).

use std::any::TypeId;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, Context, DismissEvent, Div, Entity,
    EntityId, Global, MouseButton, Pixels, Point, ScrollHandle, SharedString, Task, WeakEntity,
    Window, WindowId, canvas, deferred, div, point, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component::notification::{Notification as Upstream, NotificationType};
use gpui_component::{Icon, IconName};

use crate::compat;
use crate::layout::WindowExt as _;
use crate::theme::TokenPalette;

/// How long one that goes by itself is drawn, in one go.
pub const LASTS: Duration = Duration::from_secs(5);

/// What `WindowExt::push_notification` takes, made by the functions below.
pub struct Notification {
    note: Upstream,
    id: Option<TypeId>,
    /// Until it is dismissed or removed.
    stays: bool,
    /// What a click on it does besides taking it down, if one does. Given to
    /// upstream when it is pushed ([`push`]), so that it is no longer drawn from
    /// then on ([`close`]).
    on_click: Option<OnClick>,
}

type OnClick = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

impl Notification {
    /// `note`, which a click on it takes down.
    fn new(note: Upstream) -> Self {
        Self::not_by_click(note).on_click(|_, _, _| {})
    }

    /// `note`, which no click on it takes down but one on its x.
    fn not_by_click(note: Upstream) -> Self {
        Self {
            note,
            id: None,
            stays: false,
            on_click: None,
        }
    }

    /// Only one with the id `T` is there at a time: the last one pushed.
    pub fn id<T: 'static>(mut self) -> Self {
        self.note = self.note.id::<T>();
        self.id = Some(TypeId::of::<T>());
        self
    }

    /// Whether it goes by itself.
    pub fn autohide(mut self, autohide: bool) -> Self {
        self.stays = !autohide;
        self
    }

    /// What a click does besides taking it down.
    pub fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(on_click));
        self
    }

    /// Something else to show than a text.
    pub fn content(
        mut self,
        content: impl Fn(&mut Upstream, &mut Window, &mut Context<Upstream>) -> AnyElement + 'static,
    ) -> Self {
        self.note = self.note.content(content);
        self
    }
}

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
    /// From the bottom of the place they are drawn in, less [`ABOVE_FOOTER`], to
    /// the end of the window, as last laid out. Not from where the lowest one was
    /// drawn: that is lower when it had to begin at the top.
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

/// Of the content of one notice, as last drawn.
#[derive(Clone, Default)]
struct Content {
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
    drawn: &Content,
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
        .on_click(cx.listener(|note, _, window, cx| dismiss(note, window, cx)))
        .child(Icon::new(IconName::Close).size_3());
    div()
        .flex()
        .items_start()
        .gap_1()
        .child(told)
        .child(close)
        .into_any_element()
}

fn made(kind: NotificationType, message: impl Into<SharedString>) -> Upstream {
    let message = message.into();
    let (note, drawn) = (Upstream::new().with_type(kind), Content::default());
    note.content(move |_, window, cx| told(&drawn, message.clone(), None, window, cx))
}

/// Something the user may want to know.
pub fn info(message: impl Into<SharedString>) -> Notification {
    Notification::new(made(NotificationType::Info, message))
}

/// [`info`] about something that is going on: stays until it is removed
/// (`WindowExt::remove_notification`) or dismissed.
pub fn going_on(message: impl Into<SharedString>) -> Notification {
    info(message).autohide(false)
}

/// Something done that shows nowhere else.
pub fn success(message: impl Into<SharedString>) -> Notification {
    Notification::new(made(NotificationType::Success, message))
}

/// Something that needs a look.
pub fn warning(message: impl Into<SharedString>) -> Notification {
    Notification::new(made(NotificationType::Warning, message))
}

/// [`warning`], but not to be missed: stays until dismissed.
pub fn warning_that_stays(message: impl Into<SharedString>) -> Notification {
    warning(message).autohide(false)
}

/// Something that failed. Stays until dismissed.
pub fn error(message: impl Into<SharedString>) -> Notification {
    Notification::new(made(NotificationType::Error, message)).autohide(false)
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
    let drawn = Content::default();
    let note = Upstream::new().with_type(kind);
    let note = note.content(move |_, window, cx| {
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
    });
    Notification::not_by_click(note).autohide(false)
}

/// Shows `note` in `window`, in Duet's looks and for as long as Duet wants.
pub(crate) fn push(note: Notification, window: &mut Window, cx: &mut App) {
    let Notification {
        note,
        id,
        stays,
        on_click,
    } = note;
    // Which one it is, known once it is pushed: upstream takes it down on a click,
    // before this is called.
    let this = Rc::new(Cell::new(None::<EntityId>));
    let note = match on_click {
        Some(on_click) => {
            let this = this.clone();
            note.on_click(move |event, window, cx| {
                if let Some(note) = this.get() {
                    close(note, window, cx);
                }
                on_click(event, window, cx);
            })
        }
        None => note,
    };
    // Upstream's five seconds would run from now, drawn or not.
    let note = note.autohide(false).w(WIDTH).max_w_full();
    let note = match cx.try_global::<TokenPalette>() {
        Some(tokens) => note.border_color(tokens.color.panel_fg_inactive),
        None => note,
    };
    gpui_component::WindowExt::push_notification(window, note, cx);
    let Some(pushed) = window.notifications(cx).last().cloned() else {
        return;
    };
    let time = match stays {
        true => Time::Stays,
        false => Time::NotDrawn,
    };
    let entity = pushed.entity_id();
    this.set(Some(entity));
    let pushed_ones = &mut cx.default_global::<Notices>().pushed;
    let (kept, closing) = (false, false);
    let pushed_one = Pushed {
        id,
        time,
        kept,
        closing,
    };
    pushed_ones.insert(entity, pushed_one);
    cx.observe_release(&pushed, move |_, cx| {
        cx.default_global::<Notices>().pushed.remove(&entity);
    })
    .detach();
}

/// Whether `window` has the one with the id `T`, drawn or not.
pub(crate) fn has<T: 'static>(window: &mut Window, cx: &mut App) -> bool {
    let all = window.notifications(cx);
    let id = Some(TypeId::of::<T>());
    cx.try_global::<Notices>().is_some_and(|notices| {
        all.iter()
            .filter_map(|note| notices.pushed.get(&note.entity_id()))
            .any(|pushed| pushed.id == id)
    })
}

/// Has Esc alone not take down `note`, one that was pushed: only its x or
/// Shift+Esc.
pub(crate) fn keep(note: EntityId, cx: &mut App) {
    if let Some(pushed) = cx.default_global::<Notices>().pushed.get_mut(&note) {
        pushed.kept = true;
    }
}

/// Whether Esc alone does not take down `note` ([`keep`]).
pub(crate) fn is_kept(note: EntityId, cx: &App) -> bool {
    let notices = cx.try_global::<Notices>();
    let pushed = notices.and_then(|notices| notices.pushed.get(&note));
    pushed.is_some_and(|pushed| pushed.kept)
}

/// Has `note` no longer be drawn, from the next frame on: upstream takes it down
/// 0.15 s after it is dismissed, and meanwhile it would be invisible (its fade at
/// its end, `compat::with_finished_animations`) but still take the clicks meant
/// for what is under it.
fn close(note: EntityId, window: &mut Window, cx: &mut App) {
    if let Some(pushed) = cx.default_global::<Notices>().pushed.get_mut(&note) {
        pushed.closing = true;
    }
    window.refresh();
}

/// Whether `note` is being taken down ([`close`]).
fn is_closing(note: EntityId, cx: &App) -> bool {
    let notices = cx.try_global::<Notices>();
    let pushed = notices.and_then(|notices| notices.pushed.get(&note));
    pushed.is_some_and(|pushed| pushed.closing)
}

/// Takes `note` down, as upstream does, and no longer draws it ([`close`]).
fn dismiss(note: &mut Upstream, window: &mut Window, cx: &mut Context<Upstream>) {
    close(cx.entity_id(), window, cx);
    note.dismiss(window, cx);
}

/// How much longer one is there.
enum Time {
    Stays,
    /// It goes by itself, [`LASTS`] after it is drawn.
    NotDrawn,
    /// It is drawn, and goes at the end of this.
    Runs {
        _until: Task<()>,
    },
}

struct Pushed {
    id: Option<TypeId>,
    time: Time,
    /// That Esc alone does not take it down ([`keep`]).
    kept: bool,
    /// That it is being taken down ([`close`]).
    closing: bool,
}

/// What a window drew last, and where.
#[derive(Default)]
struct Drawn {
    notes: Vec<(WeakEntity<Upstream>, Bounds<Pixels>)>,
    /// That there are more.
    line: Option<Bounds<Pixels>>,
}

/// The notifications there are, and what of them each window shows.
#[derive(Default)]
struct Notices {
    pushed: HashMap<EntityId, Pushed>,
    drawn: HashMap<WindowId, Drawn>,
    /// Where each has its dialogs, in the frame that is being made.
    dialogs: HashMap<WindowId, Vec<Bounds<Pixels>>>,
}

impl Global for Notices {}

/// Has nothing be kept of a window that was closed.
pub(crate) fn forget_closed_windows(cx: &mut App) {
    cx.on_window_closed(forget_closed).detach();
}

/// Forgets the windows that were closed.
fn forget_closed(cx: &mut App) {
    let open: HashSet<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    if cx.has_global::<Rooms>() {
        let rooms = &mut cx.global_mut::<Rooms>().0;
        rooms.retain(|id, _| open.contains(id));
    }
    if cx.has_global::<Notices>() {
        let notices = cx.global_mut::<Notices>();
        notices.drawn.retain(|id, _| open.contains(id));
        notices.dialogs.retain(|id, _| open.contains(id));
    }
}

fn drawn<'a>(window: &Window, cx: &'a App) -> Option<&'a Drawn> {
    let id = window.window_handle().window_id();
    cx.try_global::<Notices>()?.drawn.get(&id)
}

/// For tests: where they are drawn in `window`, and the line about others.
pub fn areas(window: &Window, cx: &App) -> (Vec<Bounds<Pixels>>, Option<Bounds<Pixels>>) {
    drawn(window, cx).map_or((Vec::new(), None), |drawn| {
        let notes = drawn.notes.iter().map(|(_, area)| *area);
        (notes.collect(), drawn.line)
    })
}

/// For tests: the dialogs they are kept off.
pub fn dialogs(window: &Window, cx: &App) -> Vec<Bounds<Pixels>> {
    let id = window.window_handle().window_id();
    let notices = cx.try_global::<Notices>();
    let dialogs = notices.and_then(|notices| notices.dialogs.get(&id).cloned());
    dialogs.unwrap_or_default()
}

/// Whether a notification is drawn at `position`, or that there are more.
pub(crate) fn is_at(position: Point<Pixels>, window: &Window, cx: &App) -> bool {
    drawn(window, cx).is_some_and(|drawn| {
        let mut areas = drawn.notes.iter().map(|(_, area)| area).chain(&drawn.line);
        areas.any(|area| area.contains(&position))
    })
}

/// The time of those of `all` that are drawn runs, and that of no other: one that
/// newer ones took the place of has all of it again when it comes back.
fn keep_time(all: &[Entity<Upstream>], drawn: &Drawn, window: &mut Window, cx: &mut App) {
    for note in all {
        let is_drawn = drawn.notes.iter().any(|(drawn, _)| drawn == note);
        let id = note.entity_id();
        let pushed = &cx.default_global::<Notices>().pushed;
        let time = match pushed.get(&id).map(|pushed| &pushed.time) {
            Some(Time::NotDrawn) if is_drawn => {
                let note = note.downgrade();
                let _until = window.spawn(cx, async move |cx| {
                    cx.background_executor().timer(LASTS).await;
                    // (It can be gone, and the window.)
                    let _ = note.update_in(cx, |note, window, cx| dismiss(note, window, cx));
                });
                Time::Runs { _until }
            }
            Some(Time::Runs { .. }) if !is_drawn => Time::NotDrawn,
            _ => continue,
        };
        if let Some(pushed) = cx.default_global::<Notices>().pushed.get_mut(&id) {
            pushed.time = time;
        }
    }
}

/// Takes down those that are drawn, but for those to keep ([`keep`]). The others
/// had no room yet, so nobody has read them: they come next.
pub(crate) fn dismiss_drawn(window: &mut Window, cx: &mut App) {
    let notes = drawn(window, cx).map(|drawn| drawn.notes.clone());
    for (note, _) in notes.into_iter().flatten() {
        if is_kept(note.entity_id(), cx) {
            continue;
        }
        // (One that is gone already needs nothing.)
        let _ = note.update(cx, |_, cx| cx.emit(DismissEvent));
    }
    window.refresh();
}

/// The newest notifications of `window`, for the bottom right corner of the
/// (`relative`) element this is a child of, over everything else: as many as it
/// has room for from top to bottom, and how many more there are.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<impl IntoElement + use<>> {
    // Without those being taken down: they are as good as gone.
    let all = window.notifications(cx);
    let is_drawn = |note: &&Entity<Upstream>| !is_closing(note.entity_id(), cx);
    let all: Vec<Entity<Upstream>> = all.iter().filter(is_drawn).cloned().collect();
    let id = window.window_handle().window_id();
    if cx.has_global::<Notices>() {
        // They are drawn after this, and before the list below has its place.
        cx.global_mut::<Notices>().dialogs.remove(&id);
    }
    if all.is_empty() {
        if cx.has_global::<Notices>() {
            cx.global_mut::<Notices>().drawn.remove(&id);
        }
        if cx.has_global::<Rooms>() {
            cx.global_mut::<Rooms>().0.remove(&id);
        }
        return None;
    }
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
            let (elements, drawn, line) = placed(&all, bounds, window, cx);
            keep_time(&all, &drawn, window, cx);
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
            cx.default_global::<Notices>().drawn.insert(id, drawn);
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

/// There is a dialog in `area`, in this frame.
pub(crate) fn note_dialog(area: Bounds<Pixels>, window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let dialogs = &mut cx.default_global::<Notices>().dialogs;
    dialogs.entry(id).or_default().push(area);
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

/// The line that says there are some that are not drawn.
fn line(text: String, selector: &'static str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let border = cx
        .try_global::<TokenPalette>()
        .map_or(theme.border, |tokens| tokens.color.panel_fg_inactive);
    over_all()
        .debug_selector(move || selector.to_string())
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

/// Says that `count` are not drawn.
fn more(count: usize, cx: &App) -> AnyElement {
    let text = match count {
        1 => "1 more notice".to_string(),
        n => format!("{n} more notices"),
    };
    line(text, "more-notices", cx)
}

/// Says that there are `count`, none of which is drawn.
fn folded(count: usize, cx: &App) -> AnyElement {
    let text = match count {
        1 => "1 notice".to_string(),
        n => format!("{n} notices"),
    };
    line(text, "folded-notices", cx)
}

/// The elements in their places in `bounds`, the newest lowest and first. That one
/// is drawn however little room there is, from its beginning, and nothing over it.
/// If one would be over a dialog, a line at the edge of the window says how many
/// there are, and they come back when there is room again. With them, the height
/// of the line that counts those not drawn.
fn placed(
    all: &[Entity<Upstream>],
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> (Vec<AnyElement>, Drawn, Pixels) {
    let dialogs = dialogs(window, cx);
    let is_free = |area: &Bounds<Pixels>| !dialogs.iter().any(|dialog| dialog.intersects(area));
    let width = WIDTH.min(bounds.size.width);
    let left_of = |width: Pixels| (bounds.right() - RIGHT - width).max(bounds.left());
    let of_note = size(AvailableSpace::Definite(width), AvailableSpace::MinContent);
    let of_line = size(AvailableSpace::MaxContent, AvailableSpace::MinContent);
    let line_height = more(all.len(), cx)
        .layout_as_root(of_line, window, cx)
        .height;
    let (mut elements, mut drawn) = (Vec::new(), Drawn::default());
    let mut bottom = bounds.bottom() - ABOVE_FOOTER;
    for (ix, note) in all.iter().enumerate().rev().take(MOST_SHOWN) {
        let element = over_all().debug_selector(|| "notice".to_string()).w(width);
        let mut element = element.child(note.clone()).into_any_element();
        // Upstream slides each one down into its place and fades it in, by the
        // clock, and again when it comes back: from above the window when it
        // begins at the top. Here it is in its place at once, the x in sight.
        let size = compat::with_finished_animations(window, |window| {
            element.layout_as_root(of_note, window, cx)
        });
        // Those before it take a line, if none of them has room.
        let line = if ix > 0 { line_height + GAP } else { px(0.) };
        if !drawn.notes.is_empty() && bottom - size.height - line < bounds.top() {
            break;
        }
        let top = (bottom - size.height).max(bounds.top());
        let origin = point(left_of(size.width), top);
        let area = Bounds { origin, size };
        elements.push((element, origin));
        drawn.notes.push((note.downgrade(), area));
        bottom = top - GAP;
    }
    let left = all.len() - drawn.notes.len();
    if left > 0 {
        let mut line = more(left, cx);
        let size = line.layout_as_root(of_line, window, cx);
        let origin = point(left_of(size.width), bottom - size.height);
        if origin.y >= bounds.top() {
            elements.push((line, origin));
            drawn.line = Some(Bounds { origin, size });
        }
    }
    let notes = drawn.notes.iter().map(|(_, area)| area);
    if !notes.chain(&drawn.line).all(is_free) {
        (elements, drawn) = (Vec::new(), Drawn::default());
        let mut line = folded(all.len(), cx);
        let size = line.layout_as_root(of_line, window, cx);
        let (right, left) = (left_of(size.width), bounds.left() + GAP);
        let low = bounds.bottom() - ABOVE_FOOTER - size.height;
        // Dialogs leave a stripe free above them.
        let places = [
            (right, low),
            (right, bounds.top()),
            (right, GAP),
            (left, GAP),
        ];
        let areas = places.map(|(x, y)| Bounds {
            origin: point(x, y),
            size,
        });
        if let Some(area) = areas.into_iter().find(is_free) {
            elements.push((line, area.origin));
            drawn.line = Some(area);
        }
    }
    let elements = elements.into_iter().map(|(mut element, origin)| {
        element.prepaint_at(origin, window, cx);
        element
    });
    (elements.collect(), drawn, line_height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Render, TestAppContext, VisualTestContext};
    use gpui_component::Root;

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
                let notices = cx.default_global::<Notices>();
                notices.drawn.insert(id, Drawn::default());
                notices.dialogs.insert(id, Vec::new());
            }
        });
        closed
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.update(|cx| {
            forget_closed(cx);
            let rooms: Vec<_> = cx.global::<Rooms>().0.keys().copied().collect();
            let notices = cx.global::<Notices>();
            let drawn: Vec<_> = notices.drawn.keys().copied().collect();
            let dialogs: Vec<_> = notices.dialogs.keys().copied().collect();
            assert_eq!(rooms, [open.window_id()]);
            assert_eq!(drawn, [open.window_id()]);
            assert_eq!(dialogs, [open.window_id()]);
        });
    }

    struct Panels;

    impl Render for Panels {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().relative().size_full().children(layer(window, cx))
        }
    }

    struct One;
    struct Other;

    /// A window's notifications go with it.
    #[gpui::test]
    fn nothing_is_kept_of_a_closed_window(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let window = cx.add_window(|window, cx| Root::new(cx.new(|_| Panels), window, cx));
        let mut window_cx = VisualTestContext::from_window(window.into(), cx);
        let notes = window_cx.update(|window, cx| {
            window.push_notification(info("goes").id::<One>(), cx);
            window.push_notification(error("stays"), cx);
            assert!(window.has_notification::<One>(cx) && !window.has_notification::<Other>(cx));
            window.draw(cx).clear();
            assert_eq!(drawn(window, cx).map(|drawn| drawn.notes.len()), Some(2));
            let notes = window.notifications(cx);
            notes.iter().map(Entity::downgrade).collect::<Vec<_>>()
        });
        let other = cx.add_window(|window, cx| Root::new(cx.new(|_| Panels), window, cx));
        VisualTestContext::from_window(other.into(), cx).update(|window, cx| {
            // One that stays open.
            cx.default_global::<Notices>()
                .drawn
                .insert(window.window_handle().window_id(), Drawn::default());
        });
        window_cx.update(|window, _| window.remove_window());
        window_cx.run_until_parked();
        assert!(notes.iter().all(|note| note.upgrade().is_none()));
        cx.update(|cx| {
            let notices = cx.global::<Notices>();
            assert!(notices.pushed.is_empty());
            // The other one is still open.
            assert_eq!(notices.drawn.len(), 1);
        });
    }
}
