// SPDX-License-Identifier: MIT
//! `Input`/`InputState` façade over `gpui_component::input` (R-G7). Text
//! fields (path bar, rename, filter box, command line, ...) go through
//! `duet_widgets::input::*`, not `gpui_component::input` directly.
//!
//! [`NameField`] is the field for file names and paths, which may have line
//! breaks in them.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, ClipboardItem, Entity, EntityInputHandler as _, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, Styled as _, Subscription, Window, div,
};

pub use gpui_component::input::*;

/// Whether text goes on in a new line (a new paragraph, for the shaping)
/// after `c`.
pub fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The characters shown for line breaks, the usual ones first.
const SIGNS: &str = "\u{2424}\u{240d}\u{240a}\u{21b5}\u{23ce}\u{240b}\u{240c}\u{241c}\u{241d}\u{241e}\u{241f}\u{b6}";

/// A text as a field shows it: with a sign for every line break, which can't
/// be seen there and stops the cursor. Where the signs are is remembered, so
/// that the same character typed by the user is that character.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OneLine {
    shown: String,
    /// Where in `shown` a sign is, and for which line break.
    breaks: Vec<(usize, char)>,
}

impl OneLine {
    fn new(text: &str) -> Self {
        let mut signs = SIGNS.chars().filter(|sign| !text.contains(*sign));
        let mut chosen: Vec<(char, char)> = Vec::new();
        let mut line = Self::default();
        for c in text.chars() {
            if !is_line_break(c) {
                line.shown.push(c);
                continue;
            }
            let sign = match chosen.iter().find(|(_, is)| *is == c) {
                Some((sign, _)) => *sign,
                None => {
                    let sign = signs.next().unwrap_or(char::REPLACEMENT_CHARACTER);
                    chosen.push((sign, c));
                    sign
                }
            };
            line.breaks.push((line.shown.len(), c));
            line.shown.push(sign);
        }
        line
    }

    /// The text meant by the part `range` of what is shown.
    fn meant(&self, range: Range<usize>) -> String {
        let mut breaks = self.breaks.iter().peekable();
        let mut text = String::new();
        for (ix, c) in self.shown.char_indices() {
            let real = breaks.next_if(|(at, _)| *at == ix).map_or(c, |b| b.1);
            if range.contains(&ix) {
                text.push(real);
            }
        }
        text
    }

    /// What is shown after `shown` became `now`, and the part of it that is
    /// new. The line breaks outside of that part are still there.
    fn edited(&self, now: String) -> (Self, Range<usize>) {
        let common = |a: &mut dyn Iterator<Item = char>, b: &mut dyn Iterator<Item = char>| {
            a.zip(b)
                .take_while(|(a, b)| a == b)
                .map(|(c, _)| c.len_utf8())
                .sum::<usize>()
        };
        let start = common(&mut self.shown.chars(), &mut now.chars());
        let end = common(
            &mut self.shown[start..].chars().rev(),
            &mut now[start..].chars().rev(),
        );
        let (old_end, new_end) = (self.shown.len() - end, now.len() - end);
        let breaks = self.breaks.iter().filter_map(|&(at, c)| match at {
            at if at < start => Some((at, c)),
            at if at >= old_end => Some((at - old_end + new_end, c)),
            _ => None,
        });
        let breaks = breaks.collect();
        (Self { shown: now, breaks }, start..new_end)
    }
}

/// What the text of a [`NameField`] means.
#[derive(Default)]
struct Meaning {
    line: OneLine,
    /// The texts before edits that took line breaks out, for an undo.
    earlier: Vec<OneLine>,
}

impl Meaning {
    /// The field shows `now`, after a key, an undo, or something of ours.
    fn follow(&mut self, now: &str) {
        if self.line.shown == now {
            return;
        }
        let (line, new) = self.line.edited(now.to_string());
        let undone = (!new.is_empty())
            .then(|| {
                let same = |e: &&OneLine| {
                    e.shown == now && e.breaks.iter().any(|(at, _)| new.contains(at))
                };
                self.earlier.iter().rev().find(same).cloned()
            })
            .flatten();
        self.replace(undone.unwrap_or(line));
    }

    fn replace(&mut self, line: OneLine) {
        let old = std::mem::replace(&mut self.line, line);
        if old.breaks.len() > self.line.breaks.len() && !self.earlier.contains(&old) {
            self.earlier.push(old);
        }
    }
}

thread_local! {
    /// The text last copied from a [`NameField`].
    static COPIED: RefCell<String> = RefCell::default();
}

/// A field for a file's name or path, which may have a line break in it: the
/// field shows a sign for it, and [`Self::value`] has the line break again.
/// So has a text copied from the field; one that is pasted loses the line
/// breaks around it, and its others are kept. Draw it with [`Self::element`],
/// and read and write the text here, not through [`Self::state`].
pub struct NameField {
    state: Entity<InputState>,
    meaning: Rc<RefCell<Meaning>>,
    _changes: Subscription,
}

impl NameField {
    pub fn new(
        value: &str,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let line = OneLine::new(value);
        let state = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(line.shown.clone())
                .placeholder(placeholder)
        });
        let meaning = Rc::new(RefCell::new(Meaning {
            line,
            earlier: Vec::new(),
        }));
        // Every edit by itself: several at once can't be told apart.
        let changes = window.subscribe(&state, cx, {
            let meaning = meaning.clone();
            move |state, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    meaning.borrow_mut().follow(&state.read(cx).value());
                }
            }
        });
        Self {
            state,
            meaning,
            _changes: changes,
        }
    }

    /// The widget's own state, to focus it and hear from it.
    pub fn state(&self) -> &Entity<InputState> {
        &self.state
    }

    pub fn value(&self, cx: &App) -> String {
        let mut meaning = self.meaning.borrow_mut();
        meaning.follow(&self.state.read(cx).value());
        meaning.line.meant(0..usize::MAX)
    }

    pub fn set_value(&self, value: &str, window: &mut Window, cx: &mut App) {
        let line = OneLine::new(value);
        let shown = line.shown.clone();
        self.meaning.borrow_mut().replace(line);
        self.state
            .update(cx, |state, cx| state.set_value(shown, window, cx));
    }

    /// The field, as wide as its parent.
    pub fn element(&self) -> impl IntoElement + use<> {
        let copy = |cut: bool| {
            let (state, meaning) = (self.state.clone(), self.meaning.clone());
            move |window: &mut Window, cx: &mut App| {
                if copy_from(&state, &meaning, cut, window, cx) {
                    cx.stop_propagation();
                }
            }
        };
        let (copy, cut) = (copy(false), copy(true));
        let (state, meaning) = (self.state.clone(), self.meaning.clone());
        // Before the widget's own handlers.
        div()
            .w_full()
            .capture_action(move |_: &Copy, window, cx| copy(window, cx))
            .capture_action(move |_: &Cut, window, cx| cut(window, cx))
            .capture_action(move |_: &Paste, window, cx| {
                cx.stop_propagation();
                paste_into(&state, &meaning, window, cx);
            })
            .child(Input::new(&self.state))
    }
}

/// Copies what is selected, with its line breaks. `false` if it has none: the
/// widget copies it.
fn copy_from(
    state: &Entity<InputState>,
    meaning: &RefCell<Meaning>,
    cut: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let selected = state.update(cx, |state, cx| state.selected_text_range(true, window, cx));
    let Some(selected) = selected.map(|selection| selection.range) else {
        return false;
    };
    let text = {
        let mut meaning = meaning.borrow_mut();
        meaning.follow(&state.read(cx).value());
        let line = &meaning.line;
        let mut utf16 = 0;
        let mut range = line.shown.len()..line.shown.len();
        for (ix, c) in line.shown.char_indices() {
            if utf16 == selected.start {
                range.start = ix;
            }
            if utf16 == selected.end {
                range.end = ix;
            }
            utf16 += c.len_utf16();
        }
        line.meant(range)
    };
    if !text.contains(is_line_break) {
        return false;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    COPIED.set(text);
    if cut {
        state.update(cx, |state, cx| state.replace("", window, cx));
    }
    true
}

fn paste_into(
    state: &Entity<InputState>,
    meaning: &RefCell<Meaning>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
        return;
    };
    let ours = COPIED.with_borrow(|copied| *copied == text);
    let pasted = OneLine::new(if ours {
        &text
    } else {
        text.trim_matches(is_line_break)
    });
    let selected = state.update(cx, |state, cx| {
        let selected = state.selected_text_range(true, window, cx);
        state.replace(pasted.shown.clone(), window, cx);
        selected
    });
    let now = state.read(cx).value();
    let mut meaning = meaning.borrow_mut();
    // Where it went, by the selection: by the texts alone, one like the text
    // it replaced would not be seen.
    let start = selected.map_or(0, |selected| {
        let mut utf16 = 0;
        let before = now.char_indices().find(|(_, c)| {
            let found = utf16 >= selected.range.start;
            utf16 += c.len_utf16();
            found
        });
        before.map_or(now.len(), |(ix, _)| ix)
    });
    let end = start + pasted.shown.len();
    if now.get(start..end) != Some(pasted.shown.as_str()) {
        // Refused by the field.
        return;
    }
    let old_end = meaning.line.shown.len() + end - now.len();
    let old = meaning.line.breaks.iter();
    let mut breaks: Vec<_> = old
        .filter_map(|&(at, c)| match at {
            at if at < start => Some((at, c)),
            at if at >= old_end => Some((at - old_end + end, c)),
            _ => None,
        })
        .chain(pasted.breaks.iter().map(|&(at, c)| (at + start, c)))
        .collect();
    breaks.sort_unstable();
    meaning.replace(OneLine {
        shown: now.to_string(),
        breaks,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_break_is_shown_as_a_sign_and_meant_as_itself() {
        assert_eq!(OneLine::new("/a b").breaks, []);
        for path in [
            "/two\nlines\n",
            "/\u{2424}/\n\r\n",
            "/\u{1c}\u{1d}\u{1e}\u{85}\u{2028}\u{2029}\n\r",
        ] {
            let line = OneLine::new(path);
            assert!(!line.shown.contains(is_line_break), "{line:?}");
            assert_eq!(line.shown.chars().count(), path.chars().count());
            assert_eq!(line.meant(0..usize::MAX), path);
        }
    }

    /// What the text means after the field showed each of `shown`.
    fn after(text: &str, shown: &[&str]) -> String {
        let mut meaning = Meaning {
            line: OneLine::new(text),
            earlier: Vec::new(),
        };
        shown.iter().for_each(|now| meaning.follow(now));
        meaning.line.meant(0..usize::MAX)
    }

    #[test]
    fn a_sign_is_a_line_break_only_where_it_was_one() {
        let shown = "x\u{2424}y";
        // Edits around it.
        let around = ["ax\u{2424}y", "ax\u{2424}y\u{e9}", "a\u{2424}y\u{e9}"];
        assert_eq!(after("x\ny", &around), "a\ny\u{e9}");
        // Another beside it, deleted, and typed anew.
        assert_eq!(after("x\ny", &["x\u{2424}\u{2424}y"]), "x\n\u{2424}y");
        assert_eq!(
            after("x\ny", &["xy", "x\u{2424}\u{2424}y"]),
            "x\u{2424}\u{2424}y"
        );
        // All of it typed over.
        assert_eq!(after("x\ny", &["x", "x\u{2424}", shown]), shown);
        // All of it deleted, and that undone.
        assert_eq!(after("x\ny", &["", shown]), "x\ny");
        assert_eq!(after("x\ny", &["y", "", "y", shown]), "x\ny");
    }

    /// Every kind of line break, between text of both directions, shaped as
    /// one line and as text.
    #[gpui::test]
    fn a_line_break_does_not_stop_the_drawing(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            for c in (0..=0x10ffff).filter_map(char::from_u32) {
                if !is_line_break(c) {
                    continue;
                }
                let text = SharedString::from(format!("two{c}\u{5d0}\u{5d1}{c}"));
                let run = [gpui::TextRun {
                    len: text.len(),
                    font: window.text_style().font(),
                    color: gpui::black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }];
                let size = gpui::px(12.);
                let system = window.text_system();
                let line = system.shape_line(text.clone(), size, &run, None);
                assert_eq!(line.len(), text.len());
                system.shape_text(text, size, &run, None, None).unwrap();
            }
        });
    }

    struct Fields {
        name: NameField,
    }

    impl gpui::Render for Fields {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div().child(self.name.element())
        }
    }

    /// Runs `check` with a focused field that has `text`.
    fn with_field(
        cx: &mut gpui::TestAppContext,
        text: &str,
        check: impl FnOnce(&Entity<Fields>, &mut gpui::VisualTestContext),
    ) {
        cx.update(crate::init);
        let mut fields = None;
        let (_, vcx) = cx.add_window_view(|window, cx| {
            let name = NameField::new(text, "", window, cx);
            name.state().update(cx, |state, cx| state.focus(window, cx));
            let view = cx.new(|_| Fields { name });
            fields = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let fields = fields.unwrap();
        vcx.run_until_parked();
        check(&fields, vcx);
    }

    fn value(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext) -> String {
        vcx.run_until_parked();
        fields.read_with(vcx, |fields, cx| fields.name.value(cx))
    }

    fn shown(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext) -> String {
        fields.read_with(vcx, |f, cx| f.name.state().read(cx).value().to_string())
    }

    #[gpui::test]
    fn a_name_field_has_the_text_it_was_given(cx: &mut gpui::TestAppContext) {
        with_field(cx, "a\nb", |fields, vcx| {
            assert_eq!(shown(fields, vcx), "a\u{2424}b");
            assert_eq!(value(fields, vcx), "a\nb");
            fields.update_in(vcx, |f, window, cx| {
                f.name.set_value("\u{2424}\n", window, cx);
            });
            assert_eq!(value(fields, vcx), "\u{2424}\n");
        });
    }

    /// The name of another file, typed or pasted over that of the first.
    #[gpui::test]
    fn a_sign_of_the_users_is_that_character(cx: &mut gpui::TestAppContext) {
        with_field(cx, "x\ny", |fields, vcx| {
            vcx.write_to_clipboard(ClipboardItem::new_string("x\u{2424}y".into()));
            vcx.dispatch_action(SelectAll);
            vcx.dispatch_action(Paste);
            assert_eq!(value(fields, vcx), "x\u{2424}y");
            vcx.dispatch_action(Undo);
            fields.update_in(vcx, |f, window, cx| f.name.set_value("x\ny", window, cx));
            vcx.dispatch_action(SelectAll);
            vcx.simulate_input("x\u{2424}y");
            assert_eq!(value(fields, vcx), "x\u{2424}y");
        });
    }

    #[gpui::test]
    fn cut_paste_and_undo_keep_the_line_breaks(cx: &mut gpui::TestAppContext) {
        with_field(cx, "\u{e9}x\ny\n", |fields, vcx| {
            vcx.dispatch_action(SelectAll);
            vcx.dispatch_action(Cut);
            assert_eq!(value(fields, vcx), "");
            let copied = vcx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("\u{e9}x\ny\n"));
            vcx.dispatch_action(Undo);
            assert_eq!(value(fields, vcx), "\u{e9}x\ny\n");
            vcx.dispatch_action(SelectAll);
            vcx.dispatch_action(Paste);
            assert_eq!(value(fields, vcx), "\u{e9}x\ny\n");
        });
    }

    /// Of a text from elsewhere, those around it are dropped and the others
    /// kept, whatever kind they are.
    #[gpui::test]
    fn pasted_line_breaks_are_shown(cx: &mut gpui::TestAppContext) {
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            if !is_line_break(c) {
                continue;
            }
            with_field(cx, "d", |fields, vcx| {
                vcx.write_to_clipboard(ClipboardItem::new_string(format!("{c}a{c}b{c}")));
                vcx.dispatch_action(Paste);
                assert_eq!(value(fields, vcx), format!("a{c}bd"), "{c:?}");
                assert!(!shown(fields, vcx).contains(is_line_break));
            });
        }
    }
}
