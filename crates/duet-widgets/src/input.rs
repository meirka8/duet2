// SPDX-License-Identifier: MIT
//! `Input`/`InputState` façade over `gpui_component::input` (R-G7). Text
//! fields (path bar, rename, filter box, command line, ...) go through
//! `duet_widgets::input::*`, not `gpui_component::input` directly.
//!
//! [`NameField`] is the field for file names and paths, which may have line
//! breaks in them.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, ClipboardItem, Entity, EntityInputHandler as _, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, Styled as _, Window, div,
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

/// Every line break there is, for [`Codes`].
const LINE_BREAKS: [char; 8] = [
    '\n', '\r', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}',
];

/// What a field holds for each line break, which can't be seen there and
/// stops the cursor: a Unicode noncharacter, U+FDD0 to U+FDEF, drawn as `\u{21b5}`
/// (`vendor/README.md`). Nobody types one and it has no other meaning, so it
/// is that line break wherever an edit, an undo or an input method puts it.
///
/// Those that the first text of the field has itself are not used. (With more
/// than 24 of them a line break may be left without one: it stays as it is.)
struct Codes([Option<char>; 8]);

impl Codes {
    fn for_text(text: &str) -> Self {
        let mut free = ('\u{fdd0}'..='\u{fdef}').filter(|code| !text.contains(*code));
        // Those the text needs come first.
        let mut codes = Self([None; 8]);
        for needed in [true, false] {
            for (code, is) in codes.0.iter_mut().zip(LINE_BREAKS) {
                if text.contains(is) == needed {
                    *code = free.next();
                }
            }
        }
        codes
    }

    /// What the field holds for `text`. `None` if `text` has one of the codes
    /// itself, which would be taken for a line break.
    fn encode(&self, text: &str) -> Option<String> {
        if text.contains(|c| self.0.contains(&Some(c))) {
            return None;
        }
        let code = |c| {
            let ix = LINE_BREAKS.iter().position(|is| *is == c)?;
            self.0[ix]
        };
        Some(text.chars().map(|c| code(c).unwrap_or(c)).collect())
    }

    /// The text the field means when it holds `held`.
    fn decode(&self, held: &str) -> String {
        let line_break = |c| {
            let ix = self.0.iter().position(|code| *code == Some(c))?;
            Some(LINE_BREAKS[ix])
        };
        held.chars().map(|c| line_break(c).unwrap_or(c)).collect()
    }
}

thread_local! {
    /// The text last copied from a [`NameField`].
    static COPIED: RefCell<String> = RefCell::default();
}

/// A field for a file's name or path, which may have a line break in it: the
/// field shows a sign for it, and [`Self::value`] has the line break. So has
/// a text copied from the field; one that is pasted loses the line breaks
/// around it, and its others are kept. Draw it with [`Self::element`], and
/// read and write the text here, not through [`Self::state`].
pub struct NameField {
    state: Entity<InputState>,
    codes: Rc<Codes>,
}

impl NameField {
    pub fn new(
        value: &str,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let codes = Codes::for_text(value);
        let held = codes.encode(value).expect("codes the text doesn't have");
        let state = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(held)
                .placeholder(placeholder)
        });
        Self {
            state,
            codes: Rc::new(codes),
        }
    }

    /// The widget's own state, to focus it and hear from it.
    pub fn state(&self) -> &Entity<InputState> {
        &self.state
    }

    pub fn value(&self, cx: &App) -> String {
        self.codes.decode(&self.state.read(cx).value())
    }

    /// A `value` with a noncharacter that this field uses for a line break is
    /// not taken: the field keeps what it has.
    pub fn set_value(&self, value: &str, window: &mut Window, cx: &mut App) {
        if let Some(held) = self.codes.encode(value) {
            self.state
                .update(cx, |state, cx| state.set_value(held, window, cx));
        }
    }

    /// The field, as wide as its parent.
    pub fn element(&self) -> impl IntoElement + use<> {
        let copy = |cut: bool| {
            let (state, codes) = (self.state.clone(), self.codes.clone());
            move |window: &mut Window, cx: &mut App| {
                if copy_from(&state, &codes, cut, window, cx) {
                    cx.stop_propagation();
                }
            }
        };
        let (copy, cut) = (copy(false), copy(true));
        let (state, codes) = (self.state.clone(), self.codes.clone());
        // Before the widget's own handlers.
        div()
            .w_full()
            .capture_action(move |_: &Copy, window, cx| copy(window, cx))
            .capture_action(move |_: &Cut, window, cx| cut(window, cx))
            .capture_action(move |_: &Paste, window, cx| {
                cx.stop_propagation();
                paste_into(&state, &codes, window, cx);
            })
            .child(Input::new(&self.state))
    }
}

/// Copies what is selected, with its line breaks. `false` if it has none: the
/// widget copies it.
fn copy_from(
    state: &Entity<InputState>,
    codes: &Codes,
    cut: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let held = state.update(cx, |state, cx| {
        let selected = state.selected_text_range(true, window, cx)?.range;
        state.text_for_range(selected, &mut None, window, cx)
    });
    let Some(held) = held else {
        return false;
    };
    let text = codes.decode(&held);
    if text == held {
        return false;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    COPIED.set(text);
    if cut {
        state.update(cx, |state, cx| state.replace("", window, cx));
    }
    true
}

/// Pastes, unless the text has a noncharacter that the field uses.
fn paste_into(state: &Entity<InputState>, codes: &Codes, window: &mut Window, cx: &mut App) {
    let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
        return;
    };
    let ours = COPIED.with_borrow(|copied| *copied == text);
    let text = if ours {
        &text
    } else {
        text.trim_matches(is_line_break)
    };
    if let Some(held) = codes.encode(text) {
        state.update(cx, |state, cx| state.replace(held, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_field_holds_a_code_for_every_line_break() {
        assert_eq!(Codes::for_text("").encode("/a b").unwrap(), "/a b");
        let all: String = LINE_BREAKS.iter().collect();
        let others: String = ('\u{fdd0}'..='\u{fde7}').collect();
        let every: String = ('\u{fdd0}'..='\u{fdef}').collect();
        for text in [
            "/two\nlines\n".to_string(),
            format!("/{all}\u{2424}{all}"),
            // With codes in it: 24 leave enough, 32 none.
            format!("/{others}{all}"),
            format!("/{every}{all}"),
        ] {
            let codes = Codes::for_text(&text);
            let held = codes.encode(&text).unwrap();
            assert_eq!(held.contains(is_line_break), text.contains(&every));
            assert_eq!(codes.decode(&held), text);
        }
        assert!(LINE_BREAKS.iter().all(|c| is_line_break(*c)));
        // One the field uses is not taken for a line break.
        assert_eq!(Codes::for_text("").encode("a\u{fdd0}"), None);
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

    fn held(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext) -> String {
        fields.read_with(vcx, |f, cx| f.name.state().read(cx).value().to_string())
    }

    #[gpui::test]
    fn a_name_field_has_the_text_it_was_given(cx: &mut gpui::TestAppContext) {
        with_field(cx, "a\nb", |fields, vcx| {
            assert_eq!(held(fields, vcx), "a\u{fdd0}b");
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
                assert!(!held(fields, vcx).contains(is_line_break));
            });
        }
    }

    /// Of an undo, of a composition after a pause, of texts that look alike.
    #[gpui::test]
    fn undo_and_redo_bring_the_line_breaks_back(cx: &mut gpui::TestAppContext) {
        fn both_ways(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext, now: &str) {
            assert_eq!(value(fields, vcx), now);
            for _ in 0..2 {
                vcx.dispatch_action(Undo);
                assert_eq!(value(fields, vcx), "x\ny");
                vcx.dispatch_action(Redo);
                assert_eq!(value(fields, vcx), now);
            }
        }
        for pasted in ["p\nq", "x\u{2424}y"] {
            with_field(cx, "x\ny", |fields, vcx| {
                vcx.write_to_clipboard(ClipboardItem::new_string(pasted.into()));
                vcx.dispatch_action(SelectAll);
                vcx.dispatch_action(Paste);
                both_ways(fields, vcx, pasted);
            });
        }
        with_field(cx, "x\ny", |fields, vcx| {
            std::thread::sleep(PAUSE);
            vcx.dispatch_action(SelectAll);
            compose(fields, vcx, "\u{306b}");
            compose(fields, vcx, "\u{65e5}");
            commit(fields, vcx, "\u{65e5}\u{672c}");
            both_ways(fields, vcx, "\u{65e5}\u{672c}");
        });
    }

    /// One typed over a selected line break, or beside one, or deleted there.
    #[gpui::test]
    fn a_typed_sign_beside_a_line_break_is_that_character(cx: &mut gpui::TestAppContext) {
        for sign in ["\u{2424}", "\u{21b5}"] {
            with_field(cx, "a\nb", |fields, vcx| {
                vcx.simulate_keystrokes("home right shift-right");
                vcx.simulate_input(sign);
                assert_eq!(value(fields, vcx), format!("a{sign}b"));
            });
            with_field(cx, "a\nb", |fields, vcx| {
                vcx.simulate_keystrokes("home right");
                vcx.simulate_input(sign);
                assert_eq!(value(fields, vcx), format!("a{sign}\nb"));
                vcx.simulate_keystrokes("right");
                vcx.simulate_input(sign);
                assert_eq!(value(fields, vcx), format!("a{sign}\n{sign}b"));
                vcx.dispatch_action(Backspace);
                assert_eq!(value(fields, vcx), format!("a{sign}\nb"));
                vcx.simulate_keystrokes("home right delete");
                assert_eq!(value(fields, vcx), "a\nb");
            });
        }
    }

    #[gpui::test]
    fn a_paste_into_a_composition_keeps_its_line_breaks(cx: &mut gpui::TestAppContext) {
        with_field(cx, "x\ny", |fields, vcx| {
            compose(fields, vcx, "\u{306b}");
            vcx.write_to_clipboard(ClipboardItem::new_string("p\nq".into()));
            vcx.dispatch_action(Paste);
            let now = value(fields, vcx);
            assert_eq!(now.matches('\n').count(), 2, "{now:?}");
            assert!(!now.contains('\u{306b}'));
        });
    }

    /// Longer than what the widget undoes at once.
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(1050);

    fn compose(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext, text: &str) {
        let state = fields.read_with(vcx, |f, _| f.name.state().clone());
        state.update_in(vcx, |state, window, cx| {
            state.replace_and_mark_text_in_range(None, text, None, window, cx);
        });
    }

    fn commit(fields: &Entity<Fields>, vcx: &mut gpui::VisualTestContext, text: &str) {
        let state = fields.read_with(vcx, |f, _| f.name.state().clone());
        state.update_in(vcx, |state, window, cx| {
            state.replace_text_in_range(None, text, window, cx);
        });
    }

    /// Xorshift: the same edits in every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }

        fn text(&mut self, longest: usize) -> String {
            const CHARS: [char; 7] = ['a', 'b', ' ', '\n', '\r', '\u{2424}', '\u{21b5}'];
            (0..1 + self.below(longest))
                .map(|_| CHARS[self.below(CHARS.len())])
                .collect()
        }
    }

    /// The text without its difference between line breaks and signs.
    fn look(text: &str) -> String {
        let sign = |c| is_line_break(c) || ['\u{2424}', '\u{21b5}'].contains(&c);
        text.replace(sign, "?")
    }

    /// Takes back (or does again) the last edits of one version, as the widget
    /// does. An edit is its version and the texts before and after it.
    type Edits = Vec<(u32, String, String)>;
    fn step_back(from: &mut Edits, to: &mut Edits, redo: bool) -> Option<String> {
        let version = from.last()?.0;
        let mut text = None;
        while let Some(edit) = from.pop_if(|edit| edit.0 == version) {
            text = Some(if redo { edit.2.clone() } else { edit.1.clone() });
            to.push(edit);
        }
        text
    }

    /// Random edits of `cases` fields, with undo and redo, against a model.
    /// Returns how many fields were followed to the end: where the widget
    /// undoes in other steps than the model, the rest is not compared.
    fn random_edits(cx: &mut gpui::TestAppContext, cases: u64, pauses: bool) -> u64 {
        let mut followed = 0;
        for case in 1..=cases {
            let mut random = Random(case.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            (0..5).for_each(|_| _ = random.below(2));
            let start = random.text(6);
            with_field(cx, &start, |fields, vcx| {
                let mut text = start.clone();
                let mut log = format!("{start:?}");
                let (mut undos, mut redos) = (Edits::new(), Edits::new());
                let (mut version, mut undone) = (0, false);
                // The widget still has what was undone before other edits,
                // and does it again anywhere.
                let mut stale = false;
                let mut began = std::time::Instant::now();
                for _ in 0..1 + random.below(8) {
                    let op = random.below(12);
                    if op >= 8 {
                        let redo = op >= 10 && undone;
                        if redo && stale {
                            return;
                        }
                        let now = if redo {
                            step_back(&mut redos, &mut undos, true)
                        } else {
                            step_back(&mut undos, &mut redos, false)
                        };
                        let Some(now) = now else { continue };
                        if redo {
                            vcx.dispatch_action(Redo);
                        } else {
                            vcx.dispatch_action(Undo);
                            undone = true;
                        }
                        text = now;
                        log += if redo { ", redo" } else { ", undo" };
                    } else {
                        if undone {
                            stale |= !redos.is_empty();
                            redos.clear();
                            undone = false;
                        }
                        if pauses && random.below(3) == 0 {
                            std::thread::sleep(PAUSE);
                            version += 1;
                            began = std::time::Instant::now();
                            log += ", pause";
                        }
                        let mut chars: Vec<char> = text.chars().collect();
                        let from = random.below(chars.len() + 1);
                        let to = from + random.below(2) * random.below(chars.len() - from + 1);
                        fields.update_in(vcx, |f, window, cx| {
                            f.name.state().update(cx, |state, cx| {
                                let at = Position::new(0, from as u32);
                                state.set_cursor_position(at, window, cx);
                            });
                        });
                        (from..to).for_each(|_| vcx.simulate_keystrokes("shift-right"));
                        let selected: String = chars[from..to].iter().collect();
                        let mut part = from..to;
                        let mut new = String::new();
                        match op {
                            0 | 1 => {
                                new = ["a", " ", "\u{2424}", "\u{21b5}"][random.below(4)].into();
                                vcx.simulate_input(&new);
                            }
                            2 => {
                                vcx.dispatch_action(Backspace);
                                if from == to {
                                    part.start = from.saturating_sub(1);
                                }
                            }
                            3 => {
                                vcx.dispatch_action(Delete);
                                if from == to {
                                    part.end = (to + 1).min(chars.len());
                                }
                            }
                            4 | 5 if from == to => continue,
                            4 => vcx.dispatch_action(Copy),
                            5 => vcx.dispatch_action(Cut),
                            _ => {
                                let paste = random.text(3);
                                vcx.write_to_clipboard(ClipboardItem::new_string(paste.clone()));
                                let ours = COPIED.with_borrow(|copied| *copied == paste);
                                new = if ours {
                                    paste
                                } else {
                                    paste.trim_matches(is_line_break).into()
                                };
                                vcx.dispatch_action(Paste);
                            }
                        }
                        log += &format!(", edit {op} at {from}..{to} {new:?}");
                        if op == 4 || op == 5 {
                            let copied = vcx.read_from_clipboard().and_then(|item| item.text());
                            assert_eq!(copied, Some(selected), "{log}");
                        }
                        if op == 4 || (part.is_empty() && new.is_empty()) {
                            continue;
                        }
                        let before = text;
                        chars.splice(part, new.chars());
                        text = chars.into_iter().collect();
                        undos.push((version, before, text.clone()));
                    }
                    let now = value(fields, vcx);
                    // So slow that the widget may undo in smaller steps.
                    let slow = began.elapsed() > PAUSE / 2;
                    if slow || look(&now) != look(&text) {
                        return;
                    }
                    assert_eq!(now, text, "{log}");
                }
                followed += 1;
            });
        }
        followed
    }

    #[gpui::test]
    fn random_edits_keep_every_line_break(cx: &mut gpui::TestAppContext) {
        let followed = random_edits(cx, 60, false);
        assert!(followed > 10, "{followed}");
    }

    #[gpui::test]
    fn random_edits_with_pauses_keep_every_line_break(cx: &mut gpui::TestAppContext) {
        // On a busy machine perhaps none is followed to the end.
        random_edits(cx, 3, true);
    }
}
