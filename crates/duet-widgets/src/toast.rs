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
//! others go by themselves after they were there to be read for [`LASTS`]. One
//! that waits for room keeps its time. None is ever over a dialog
//! ([`note_dialog`]).

use std::any::TypeId;
use std::collections::HashMap;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, Context, DismissEvent, Div, Entity,
    EntityId, Global, MouseButton, Pixels, Point, SharedString, Task, WeakEntity, Window, WindowId,
    canvas, deferred, div, point, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component::notification::Notification as Upstream;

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
}

impl Notification {
    fn new(note: Upstream) -> Self {
        Self {
            note: note.on_click(|_, _, _| {}),
            id: None,
            stays: false,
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
        self.note = self.note.on_click(on_click);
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

/// The space to the right of them, and between two.
const RIGHT: Pixels = px(20.);
const GAP: Pixels = px(8.);

/// Something the user may want to know.
pub fn info(message: impl Into<SharedString>) -> Notification {
    Notification::new(Upstream::info(message))
}

/// [`info`] about something that is going on: stays until it is removed
/// (`WindowExt::remove_notification`) or dismissed.
pub fn going_on(message: impl Into<SharedString>) -> Notification {
    info(message).autohide(false)
}

/// Something done that shows nowhere else.
pub fn success(message: impl Into<SharedString>) -> Notification {
    Notification::new(Upstream::success(message))
}

/// Something that needs a look.
pub fn warning(message: impl Into<SharedString>) -> Notification {
    Notification::new(Upstream::warning(message))
}

/// [`warning`], but not to be missed: stays until dismissed.
pub fn warning_that_stays(message: impl Into<SharedString>) -> Notification {
    warning(message).autohide(false)
}

/// Something that failed. Stays until dismissed.
pub fn error(message: impl Into<SharedString>) -> Notification {
    Notification::new(Upstream::error(message)).autohide(false)
}

/// Shows `note` in `window`, in Duet's looks and for as long as Duet wants.
pub(crate) fn push(note: Notification, window: &mut Window, cx: &mut App) {
    let Notification { note, id, stays } = note;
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
    let pushed_ones = &mut cx.default_global::<Notices>().pushed;
    pushed_ones.insert(entity, Pushed { id, time });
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
    cx.on_window_closed(|cx| {
        if cx.has_global::<Notices>() {
            let there = cx.windows();
            let is_there = |id: &WindowId| there.iter().any(|window| window.window_id() == *id);
            let notices = cx.global_mut::<Notices>();
            notices.drawn.retain(|id, _| is_there(id));
            notices.dialogs.retain(|id, _| is_there(id));
        }
    })
    .detach();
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
                    let _ = note.update_in(cx, |note, window, cx| note.dismiss(window, cx));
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

/// Takes down those that are drawn. The others had no room yet, so nobody has
/// read them: they come next.
pub(crate) fn clear_drawn(window: &mut Window, cx: &mut App) {
    let notes = drawn(window, cx).map(|drawn| drawn.notes.clone());
    for (note, _) in notes.into_iter().flatten() {
        // (One that is gone already needs nothing.)
        let _ = note.update(cx, |_, cx| cx.emit(DismissEvent));
    }
    window.refresh();
}

/// The newest notifications of `window`, for the bottom right corner of the
/// (`relative`) element this is a child of, over everything else: as many as it
/// has room for from top to bottom, and how many more there are.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<impl IntoElement + use<>> {
    let all = window.notifications(cx);
    let id = window.window_handle().window_id();
    if cx.has_global::<Notices>() {
        // They are drawn after this, and before the list below has its place.
        cx.global_mut::<Notices>().dialogs.remove(&id);
    }
    if all.is_empty() {
        if cx.has_global::<Notices>() {
            cx.global_mut::<Notices>().drawn.remove(&id);
        }
        return None;
    }
    let list = canvas(
        move |bounds, window, cx| {
            let (elements, drawn) = placed(&all, bounds, window, cx);
            keep_time(&all, &drawn, window, cx);
            let id = window.window_handle().window_id();
            cx.default_global::<Notices>().drawn.insert(id, drawn);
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

/// The elements in their places in `bounds`, the newest lowest. That one is drawn
/// however little room there is, from its beginning, and nothing over it. If one
/// would be over a dialog, a line at the edge of the window says how many there
/// are, and they come back when there is room again.
fn placed(
    all: &[Entity<Upstream>],
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> (Vec<AnyElement>, Drawn) {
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
        let mut element = over_all().w(width).child(note.clone()).into_any_element();
        let size = element.layout_as_root(of_note, window, cx);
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
    (elements.collect(), drawn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Render, TestAppContext, VisualTestContext};
    use gpui_component::Root;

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
