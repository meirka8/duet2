// SPDX-License-Identifier: MIT
//! [`PasswordField`]: a field for a password, one of its own rather than the
//! library's masked `Input`, which keeps every edit in its undo history,
//! copies the plain text with Ctrl+C and leaves copies wherever its text
//! grew.
//!
//! Here the text is in one buffer that never moves or grows and is wiped
//! with the field; there is no undo, and nothing copies or cuts. An input
//! method can write (dead keys, compositions) but is told nothing about the
//! text around. What cannot be wiped: the event of each key, a pasted text's
//! copies in the clipboard, and, once the text is shown, what draws it.

use std::fmt;
use std::ops::Range;

use gpui::{
    App, Bounds, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, Render, Styled as _, TextRun, UTF16Selection, Window,
    actions, canvas, div, fill, point, px, size,
};
use zeroize::{Zeroize as _, Zeroizing};

use crate::input::is_line_break;
use crate::theme::TokenPalette;

/// The longest password, in bytes. Longer text is not taken at all.
pub const LONGEST: usize = 4096;

const CONTEXT: &str = "PasswordField";
const DOT: char = '\u{2022}';

actions!(
    duet_password,
    [
        Backspace,
        Delete,
        Clear,
        Left,
        Right,
        Home,
        End,
        SelectLeft,
        SelectRight,
        SelectHome,
        SelectEnd,
        SelectAll,
        Paste,
        Nothing,
    ]
);

/// Called by [`crate::init`].
pub(crate) fn bind_keys(cx: &mut App) {
    let here = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, here),
        KeyBinding::new("shift-backspace", Backspace, here),
        KeyBinding::new("delete", Delete, here),
        // Not a word: where one ends is nobody's business.
        KeyBinding::new("ctrl-backspace", Clear, here),
        KeyBinding::new("left", Left, here),
        KeyBinding::new("right", Right, here),
        KeyBinding::new("ctrl-left", Home, here),
        KeyBinding::new("ctrl-right", End, here),
        KeyBinding::new("home", Home, here),
        KeyBinding::new("end", End, here),
        KeyBinding::new("shift-left", SelectLeft, here),
        KeyBinding::new("shift-right", SelectRight, here),
        KeyBinding::new("shift-home", SelectHome, here),
        KeyBinding::new("shift-end", SelectEnd, here),
        KeyBinding::new("ctrl-a", SelectAll, here),
        KeyBinding::new("ctrl-v", Paste, here),
        KeyBinding::new("shift-insert", Paste, here),
        // They must not reach what is behind the field either.
        KeyBinding::new("ctrl-c", Nothing, here),
        KeyBinding::new("ctrl-insert", Nothing, here),
        KeyBinding::new("ctrl-x", Nothing, here),
        KeyBinding::new("shift-delete", Nothing, here),
        KeyBinding::new("ctrl-z", Nothing, here),
        KeyBinding::new("ctrl-shift-z", Nothing, here),
        KeyBinding::new("ctrl-y", Nothing, here),
    ]);
}

/// Text in a buffer of a fixed size, wiped when dropped, and what is cut off
/// it at once.
struct Kept {
    bytes: Zeroizing<Box<[u8]>>,
    len: usize,
}

impl Kept {
    fn new() -> Self {
        Self {
            bytes: Zeroizing::new(vec![0; LONGEST].into_boxed_slice()),
            len: 0,
        }
    }

    fn text(&self) -> &str {
        // `replace` puts whole text in at the borders of characters.
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }

    /// `false`, and nothing changes, if it gets too long.
    fn replace(&mut self, range: Range<usize>, text: &str) -> bool {
        let len = self.len - range.len() + text.len();
        if len > LONGEST {
            return false;
        }
        let behind = range.start + text.len();
        self.bytes.copy_within(range.end..self.len, behind);
        self.bytes[range.start..behind].copy_from_slice(text.as_bytes());
        if len < self.len {
            self.bytes[len..self.len].zeroize();
        }
        self.len = len;
        true
    }
}

/// The text was edited.
pub struct PasswordChanged;

/// See the module documentation. Enter and Esc are the dialog's.
pub struct PasswordField {
    kept: Kept,
    /// Bytes; the cursor is at `head`, the selection between the two.
    anchor: usize,
    head: usize,
    /// What an input method is still composing.
    marked: Option<Range<usize>>,
    shown: bool,
    locked: bool,
    focus_handle: FocusHandle,
    /// Where each character begins, and the end, as last drawn.
    stops: Vec<Pixels>,
    /// Where the text begins in the window, as last drawn.
    origin: Pixels,
    scrolled: Pixels,
}

impl fmt::Debug for PasswordField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordField(<redacted>)")
    }
}

impl EventEmitter<PasswordChanged> for PasswordField {}

impl Focusable for PasswordField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PasswordField {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            kept: Kept::new(),
            anchor: 0,
            head: 0,
            marked: None,
            shown: false,
            locked: false,
            focus_handle: cx.focus_handle(),
            stops: Vec::new(),
            origin: px(0.),
            scrolled: px(0.),
        }
    }

    /// The text itself, for as long as `read` runs: don't keep a copy that
    /// isn't wiped.
    pub fn read<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        read(self.kept.text())
    }

    pub fn is_empty(&self) -> bool {
        self.kept.len == 0
    }

    /// Wipes the text.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.edit(0..self.kept.len, "", cx);
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        (self.anchor, self.head) = (0, self.kept.len);
        cx.notify();
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Whether the text is shown instead of dots.
    pub fn show(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.shown = shown;
        cx.notify();
    }

    /// While locked the text stays as it is.
    pub fn lock(&mut self, locked: bool, cx: &mut Context<Self>) {
        self.locked = locked;
        cx.notify();
    }

    /// The bytes selected; empty at the cursor when nothing is.
    pub fn selected(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    /// Returns whether the text was taken.
    fn edit(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) -> bool {
        if !self.kept.replace(range.clone(), text) {
            return false;
        }
        self.head = range.start + text.len();
        self.anchor = self.head;
        self.marked = None;
        cx.emit(PasswordChanged);
        cx.notify();
        true
    }

    fn before(&self, at: usize) -> usize {
        let text = &self.kept.text()[..at];
        text.char_indices().next_back().map_or(0, |(ix, _)| ix)
    }

    fn after(&self, at: usize) -> usize {
        let next = self.kept.text()[at..].chars().next();
        at + next.map_or(0, char::len_utf8)
    }

    fn go(&mut self, to: usize, select: bool, cx: &mut Context<Self>) {
        self.head = to;
        if !select {
            self.anchor = to;
        }
        cx.notify();
    }

    fn delete(&mut self, back: bool, cx: &mut Context<Self>) {
        let mut range = self.selected();
        if range.is_empty() {
            match back {
                true => range.start = self.before(self.head),
                false => range.end = self.after(self.head),
            }
        }
        if !self.locked && !range.is_empty() {
            self.edit(range, "", cx);
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        let Some(text) = text.filter(|_| !self.locked) else {
            return;
        };
        let text = Zeroizing::new(text);
        // The end of the line it was copied with isn't part of it.
        self.edit(self.selected(), text.trim_matches(is_line_break), cx);
    }

    /// The byte that is `units` UTF-16 units into the text.
    fn byte_at(&self, units: usize) -> usize {
        let mut seen = 0;
        for (ix, c) in self.kept.text().char_indices() {
            if seen >= units {
                return ix;
            }
            seen += c.len_utf16();
        }
        self.kept.len
    }

    fn units_at(&self, byte: usize) -> usize {
        self.kept.text()[..byte].encode_utf16().count()
    }

    fn units(&self, range: Range<usize>) -> Range<usize> {
        self.units_at(range.start)..self.units_at(range.end)
    }

    /// What an input method writes over.
    fn target(&self, range: Option<Range<usize>>) -> Range<usize> {
        let given = range.map(|r| self.byte_at(r.start)..self.byte_at(r.end));
        given
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected())
    }

    /// The text as drawn, a character for each of its own.
    fn drawn(&self) -> String {
        let drawn = |c: char| match c {
            _ if !self.shown => DOT,
            c if is_line_break(c) => '\u{21b5}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        };
        self.kept.text().chars().map(drawn).collect()
    }

    fn char_ix(&self, byte: usize) -> usize {
        self.kept.text()[..byte].chars().count()
    }

    fn click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        if event.click_count > 1 {
            self.select_all(cx);
            return;
        }
        let x = event.position.x - self.origin;
        let far = |stop: &Pixels| (f32::from(*stop - x).abs() * 64.) as u32;
        let nearest = (0..self.stops.len()).min_by_key(|ix| far(&self.stops[*ix]));
        let text = self.kept.text();
        let byte = text.char_indices().nth(nearest.unwrap_or(0));
        let byte = byte.map_or(text.len(), |(ix, _)| ix);
        self.go(byte, event.modifiers.shift, cx);
    }
}

impl EntityInputHandler for PasswordField {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.units(self.selected()),
            reversed: self.head < self.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone().map(|range| self.units(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.locked {
            self.edit(self.target(range), text, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.target(range);
        let start = target.start;
        if !self.locked && self.edit(target, text, cx) && !text.is_empty() {
            self.marked = Some(start..start + text.len());
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for PasswordField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = TokenPalette::current(cx).color;
        let focused = self.focus_handle.is_focused(window);
        let field = cx.entity();
        let drawing = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let focus_handle = field.read(cx).focus_handle.clone();
                window.handle_input(
                    &focus_handle,
                    ElementInputHandler::new(bounds, field.clone()),
                    cx,
                );
                let style = window.text_style();
                let font_size = style.font_size.to_pixels(window.rem_size());
                let text = field.read(cx).drawn();
                let run = TextRun {
                    len: text.len(),
                    font: style.font(),
                    color: colors.panel_fg_active,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let ends = text.char_indices().map(|(ix, _)| ix).chain([text.len()]);
                let ends: Vec<usize> = ends.collect();
                let line = window
                    .text_system()
                    .shape_line(text.into(), font_size, &[run], None);
                let (origin, from, to, head) = field.update(cx, |field, _| {
                    field.stops = ends.iter().map(|ix| line.x_for_index(*ix)).collect();
                    let stop = |byte| field.stops[field.char_ix(byte)];
                    let (selected, head) = (field.selected(), stop(field.head));
                    let (from, to) = (stop(selected.start), stop(selected.end));
                    // The cursor stays in sight.
                    let room = bounds.size.width - px(2.);
                    let most = (line.width - room).max(px(0.));
                    field.scrolled = field
                        .scrolled
                        .min(head)
                        .max(head - room)
                        .min(most)
                        .max(px(0.));
                    field.origin = bounds.left() - field.scrolled;
                    (field.origin, from, to, head)
                });
                let at = |x: Pixels, width: Pixels| {
                    let corner = point(origin + x, bounds.top());
                    Bounds::new(corner, size(width, bounds.size.height))
                };
                window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                    if from < to {
                        window.paint_quad(fill(at(from, to - from), colors.selection_bg));
                    }
                    let height = bounds.size.height;
                    let _ = line.paint(point(origin, bounds.top()), height, window, cx);
                    if focused {
                        window.paint_quad(fill(at(head, px(1.)), colors.panel_fg_active));
                    }
                });
            },
        );
        div()
            .id("password-field")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .w_full()
            .px_2()
            .py_1()
            .border_1()
            .border_color(match focused {
                true => colors.border_focus,
                false => colors.statusbar_fg,
            })
            .rounded_md()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::click))
            .on_action(cx.listener(|this, _: &Backspace, _, cx| this.delete(true, cx)))
            .on_action(cx.listener(|this, _: &Delete, _, cx| this.delete(false, cx)))
            .on_action(cx.listener(|this, _: &Clear, _, cx| {
                if !this.locked {
                    this.clear(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Left, _, cx| {
                let selected = this.selected();
                let to = match selected.is_empty() {
                    true => this.before(this.head),
                    false => selected.start,
                };
                this.go(to, false, cx);
            }))
            .on_action(cx.listener(|this, _: &Right, _, cx| {
                let selected = this.selected();
                let to = match selected.is_empty() {
                    true => this.after(this.head),
                    false => selected.end,
                };
                this.go(to, false, cx);
            }))
            .on_action(cx.listener(|this, _: &Home, _, cx| this.go(0, false, cx)))
            .on_action(cx.listener(|this, _: &End, _, cx| this.go(this.kept.len, false, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| {
                this.go(this.before(this.head), true, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| {
                this.go(this.after(this.head), true, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectHome, _, cx| this.go(0, true, cx)))
            .on_action(cx.listener(|this, _: &SelectEnd, _, cx| {
                this.go(this.kept.len, true, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(|_: &Nothing, _, _| {})
            .child(drawing.w_full().h(px(20.)))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ClipboardItem, Entity, TestAppContext, VisualTestContext};

    use super::*;

    #[test]
    fn what_is_cut_off_is_wiped_at_once() {
        let mut kept = Kept::new();
        let place = kept.bytes.as_ptr();
        assert!(kept.replace(0..0, "hunter2"));
        assert!(kept.replace(3..3, "\u{e9}\u{1f600}"));
        assert_eq!(kept.text(), "hun\u{e9}\u{1f600}ter2");
        assert!(kept.replace(1..9, ""));
        assert_eq!(kept.text(), "hter2");
        assert!(kept.bytes[5..].iter().all(|b| *b == 0));
        assert!(!kept.replace(0..0, &"x".repeat(LONGEST)));
        assert_eq!(kept.text(), "hter2");
        assert!(kept.replace(0..5, &"x".repeat(LONGEST)));
        assert!(kept.replace(0..LONGEST, ""));
        assert!(kept.bytes.iter().all(|b| *b == 0));
        assert_eq!(kept.bytes.as_ptr(), place, "it never moves");
    }

    fn field(cx: &mut TestAppContext) -> (Entity<PasswordField>, &mut VisualTestContext) {
        cx.update(|cx| {
            crate::init(cx);
            let mode = crate::theme::ThemeMode::Dark;
            crate::theme::TokenPalette::built_in(mode).install(cx);
        });
        let (field, vcx) = cx.add_window_view(|window, cx| {
            let field = PasswordField::new(cx);
            window.focus(&field.focus_handle);
            field
        });
        vcx.run_until_parked();
        (field, vcx)
    }

    fn text(field: &Entity<PasswordField>, vcx: &mut VisualTestContext) -> String {
        field.read_with(vcx, |field, _| field.read(str::to_string))
    }

    #[gpui::test]
    fn the_keys_edit_and_never_copy(cx: &mut TestAppContext) {
        let (field, vcx) = field(cx);
        vcx.simulate_input("ab\u{e9}\u{1f600}");
        vcx.simulate_keystrokes("left left backspace");
        assert_eq!(text(&field, vcx), "a\u{e9}\u{1f600}");
        vcx.simulate_keystrokes("shift-end delete");
        assert_eq!(text(&field, vcx), "a");

        let clipboard =
            |vcx: &mut VisualTestContext| vcx.update(|_, cx| cx.read_from_clipboard()?.text());
        vcx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("pasted\n".into())));
        for shown in [false, true] {
            field.update(vcx, |field, cx| field.show(shown, cx));
            vcx.simulate_keystrokes("ctrl-a ctrl-c ctrl-insert ctrl-x shift-delete ctrl-z ctrl-y");
            assert_eq!(text(&field, vcx), "a");
            assert_eq!(clipboard(vcx).as_deref(), Some("pasted\n"));
        }
        vcx.simulate_keystrokes("end ctrl-v");
        assert_eq!(text(&field, vcx), "apasted");
        vcx.simulate_keystrokes("ctrl-backspace ctrl-z ctrl-shift-z");
        assert_eq!(text(&field, vcx), "", "nothing brings it back");
    }

    #[gpui::test]
    fn dots_are_drawn_and_the_text_only_when_asked_for(cx: &mut TestAppContext) {
        let (field, vcx) = field(cx);
        vcx.simulate_input("p\u{e9}\u{1f600}");
        let drawn = |vcx: &mut VisualTestContext| field.read_with(vcx, |field, _| field.drawn());
        assert_eq!(drawn(vcx), "\u{2022}\u{2022}\u{2022}");
        field.update(vcx, |field, cx| field.show(true, cx));
        assert_eq!(drawn(vcx), "p\u{e9}\u{1f600}");
        assert_eq!(
            field.read_with(vcx, |field, _| format!("{field:?}")),
            "PasswordField(<redacted>)"
        );
        // A line break in the middle stays, and does not stop the drawing.
        vcx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into())));
        vcx.simulate_keystrokes("ctrl-a ctrl-v");
        vcx.run_until_parked();
        assert_eq!(text(&field, vcx), "a\nb");
        assert_eq!(drawn(vcx), "a\u{21b5}b");
    }

    /// A dead key: what it writes is replaced by the letter.
    #[gpui::test]
    fn an_input_method_composes_and_reads_nothing(cx: &mut TestAppContext) {
        let (field, vcx) = field(cx);
        vcx.simulate_input("\u{1f600}x");
        field.update_in(vcx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "\u{b4}", None, window, cx);
            assert_eq!(field.marked_text_range(window, cx), Some(3..4));
            assert_eq!(field.text_for_range(0..4, &mut None, window, cx), None);
            field.replace_text_in_range(None, "\u{e9}", window, cx);
        });
        assert_eq!(text(&field, vcx), "\u{1f600}x\u{e9}");
        field.update(vcx, |field, cx| field.lock(true, cx));
        vcx.simulate_input("y");
        vcx.simulate_keystrokes("backspace ctrl-backspace");
        assert_eq!(text(&field, vcx), "\u{1f600}x\u{e9}", "while locked");
    }
}
