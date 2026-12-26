// SPDX-License-Identifier: MIT
//! `ViewerState`'s rendering: a title bar, the page body (text, hex or
//! image), the find/goto bar when open, and a status line. Rows are
//! plain monospace divs -- the entity decides which rows exist, so no
//! scroll container and no whole-file height are involved (see the
//! module doc comment in `mod.rs`).

use duet_widgets::cut;
use duet_widgets::input::{Escape, Input};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    ScrollWheelEvent, SharedString, Styled as _, StyledImage as _, TextRun, Window, div, px,
};

use super::{Bar, FONT_SIZE, LINE_HEIGHT, Mode, ViewerState, human_size, thousands};

impl ViewerState {
    fn measure_glyph(&mut self, window: &mut Window) {
        if self.ch_width.is_some() {
            return;
        }
        let run = TextRun {
            len: 1,
            font: gpui::font("monospace"),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window
            .text_system()
            .shape_line("0".into(), FONT_SIZE, &[run], None);
        if line.width > px(0.) {
            self.ch_width = Some(line.width);
        }
    }

    pub(crate) fn position_text(&self) -> String {
        if self.detected.is_none() {
            // Not open yet; or it can't be, and the status says why.
            let is_opened = self.worker.is_some();
            return if is_opened { "\u{2026}" } else { "" }.to_string();
        }
        if self.len == 0 {
            return "empty".to_string();
        }
        match self.mode {
            Some(Mode::Text) => {
                let offset = self.top.row_start;
                let pct = (offset as f64 / self.len as f64 * 100.0).floor() as u64;
                let pct = if self.text.as_ref().is_some_and(|t| t.page.at_end) {
                    100
                } else {
                    pct
                };
                match self.text.as_ref() {
                    Some(t) => match (t.line, t.total_lines) {
                        (Some(line), Some(total)) => format!(
                            "Line {} of {} · {pct}%",
                            thousands(line + 1),
                            thousands(total)
                        ),
                        (Some(line), None) => match self.index_progress {
                            Some(p) => format!(
                                "Line {} · {pct}% · indexing {:.0}%",
                                thousands(line + 1),
                                p * 100.0
                            ),
                            None => format!("Line {} · {pct}%", thousands(line + 1)),
                        },
                        _ => match self.index_progress {
                            Some(p) => format!("{pct}% · indexing {:.0}%", p * 100.0),
                            None => format!("offset {} · {pct}%", thousands(offset)),
                        },
                    },
                    None => "…".to_string(),
                }
            }
            Some(Mode::Hex) | Some(Mode::Binary) => {
                let offset = self.current_offset();
                let pct = match self.hex.as_ref() {
                    Some(h) if h.row_count > 0 => {
                        let shown_to = (h.first_row + h.rows.len() as u64).min(h.row_count);
                        (shown_to as f64 / h.row_count as f64 * 100.0).floor() as u64
                    }
                    _ => (offset as f64 / self.len as f64 * 100.0).floor() as u64,
                };
                if self.hex_layout.decimal {
                    format!("offset {} · {pct}%", thousands(offset))
                } else {
                    format!("offset 0x{offset:X} · {pct}%")
                }
            }
            Some(Mode::Image) => match self.image {
                Some((_, w, h)) => format!("{w} × {h}"),
                // It failed; the status says why.
                None if self.status.is_some() => String::new(),
                None => "decoding…".to_string(),
            },
            None => "…".to_string(),
        }
    }

    /// Not known of a file that isn't open.
    pub(crate) fn size_text(&self) -> String {
        match self.detected {
            Some(_) => human_size(self.len),
            None => String::new(),
        }
    }

    fn mode_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(mode) = self.mode {
            parts.push(mode.label().to_string());
        }
        match self.mode {
            Some(Mode::Text) => {
                let shown = self.text.as_ref().map(|t| t.encoding).or(self.encoding());
                if let Some(enc) = shown {
                    let mark = if self.encoding_override.is_some() {
                        " (manual)"
                    } else {
                        ""
                    };
                    parts.push(format!("{}{mark}", enc.name()));
                }
                if self.wrap {
                    parts.push("wrap".to_string());
                }
            }
            Some(Mode::Hex) => {
                parts.push(format!("{} bytes/row", self.hex_layout.width));
                parts.push(
                    if self.hex_layout.decimal {
                        "dec"
                    } else {
                        "hex"
                    }
                    .to_string(),
                );
            }
            _ => {}
        }
        parts.join(" · ")
    }

    /// One text or hex row: the text split around the highlight so the
    /// hit gets a background, with `h_offset` columns skipped in no-wrap
    /// text mode.
    fn row_element(
        &self,
        ix: usize,
        text: &str,
        highlight: Option<std::ops::Range<usize>>,
        fg: Hsla,
        hit_bg: Hsla,
        hit_fg: Hsla,
    ) -> impl IntoElement {
        let skip = if self.mode == Some(Mode::Text) && !self.wrap {
            self.h_offset
        } else {
            0
        };
        let skip_bytes = if skip == 0 {
            0
        } else {
            text.char_indices().nth(skip).map_or(text.len(), |(i, _)| i)
        };
        let shown = &text[skip_bytes..];
        let row = div()
            .id(("viewer-row", ix))
            .h(LINE_HEIGHT)
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .whitespace_nowrap()
            .overflow_hidden()
            .text_color(fg);
        match highlight {
            Some(hl) if hl.end > skip_bytes => {
                let a = hl.start.max(skip_bytes) - skip_bytes;
                let b = hl.end - skip_bytes;
                let b = b.min(shown.len());
                row.child(SharedString::from(shown[..a].to_string()))
                    .child(
                        div()
                            .bg(hit_bg)
                            .text_color(hit_fg)
                            .child(SharedString::from(shown[a..b].to_string())),
                    )
                    .child(SharedString::from(shown[b..].to_string()))
            }
            _ => row.child(SharedString::from(shown.to_string())),
        }
    }
}

/// What there was room for in the status line when it was last drawn: that is
/// measured again only for another width or text.
pub(super) type Fitted = std::rc::Rc<std::cell::RefCell<Option<Fit>>>;

#[derive(PartialEq)]
struct FitFor {
    notice: Option<SharedString>,
    hints: &'static [&'static str],
    room: gpui::Pixels,
    size: gpui::Pixels,
    font: gpui::Font,
}

pub(super) struct Fit {
    of: FitFor,
    notice: Option<SharedString>,
    hints: SharedString,
}

impl Fit {
    fn new(of: FitFor, window: &Window) -> Self {
        let FitFor { room, size, .. } = of;
        let width = |text: &SharedString| cut::width(text, &of.font, size, window);
        let notice = of.notice.clone().map(|text| {
            cut::fit(&text, cut::Keep::Start, room, of.font.clone(), size, window)
                .map_or(text, |cut| cut.text)
        });
        let left = match &notice {
            Some(notice) => room - width(notice) - NOTICE_GAP,
            None => room,
        };
        let hints = (0..=of.hints.len())
            .rev()
            .map(|n| SharedString::from(of.hints[..n].join(" · ")))
            .find(|hints| width(hints) <= left)
            .unwrap_or_default();
        Fit { of, notice, hints }
    }
}

/// The right part of the status line: `notice`, shortened if it has to be, and
/// as many of the `hints` as there is room for beside it. That is known once
/// their place is.
fn notice_and_hints(
    notice: Option<SharedString>,
    warning: gpui::Hsla,
    hints: &'static [&'static str],
    fitted: Fitted,
    #[cfg(test)] viewer: gpui::Entity<ViewerState>,
) -> impl IntoElement {
    div()
        .relative()
        .flex_1()
        .min_w_0()
        // As high as a line.
        .child("\u{a0}")
        .child(
            gpui::canvas(
                move |bounds, window, _cx| {
                    let style = window.text_style();
                    let size = style.font_size.to_pixels(window.rem_size());
                    let of = FitFor {
                        notice,
                        hints,
                        room: bounds.size.width,
                        size,
                        font: style.font(),
                    };
                    let mut fitted = fitted.borrow_mut();
                    let fit = match fitted.take() {
                        Some(fit) if fit.of == of => fit,
                        _ => Fit::new(of, window),
                    };
                    let (notice, shown) = (fit.notice.clone(), fit.hints.clone());
                    *fitted = Some(fit);
                    #[cfg(test)]
                    viewer.update(_cx, |viewer, _| {
                        let notice = notice.clone().unwrap_or_default();
                        viewer.drawn_status = (notice.to_string(), shown.to_string());
                    });
                    let line = |text: SharedString, color| {
                        let run = gpui::TextRun {
                            color,
                            ..style.to_run(text.len())
                        };
                        window.text_system().shape_line(text, size, &[run], None)
                    };
                    (
                        notice.map(|text| line(text, warning)),
                        line(shown, style.color),
                    )
                },
                |bounds, (notice, hints), window, cx| {
                    // Both at the right end, the hints last.
                    let mut at = bounds.top_right();
                    let height = bounds.size.height;
                    at.x -= hints.width;
                    let _ = hints.paint(at, height, window, cx);
                    if let Some(notice) = notice {
                        if hints.width > px(0.) {
                            at.x -= NOTICE_GAP;
                        }
                        at.x -= notice.width;
                        let _ = notice.paint(at, height, window, cx);
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

const NOTICE_GAP: gpui::Pixels = px(12.);

impl Render for ViewerState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.measure_glyph(window);
        let tokens = TokenPalette::current(cx);
        let colors = tokens.color;
        let this = cx.entity().clone();
        let title_name: SharedString = if self.embedded {
            if self.files.is_empty() {
                "Quick view".to_string()
            } else {
                format!("Quick view  {}", self.file_name())
            }
        } else {
            format!(
                "{}  ({} of {})",
                self.file_name(),
                self.file_ix + 1,
                self.files.len()
            )
        }
        .into();
        let size_text: SharedString = self.size_text().into();
        let mode_text: SharedString = self.mode_text().into();
        let position: SharedString = self.position_text().into();
        let status: Option<SharedString> = match (self.status_text(), self.search_progress) {
            (Some(s), _) => Some(s.clone().into()),
            (None, Some(p)) => Some(format!("Searching… {:.0}%", p * 100.0).into()),
            (None, None) => None,
        };

        let placeholder = self.placeholder.clone();
        let body = match self.mode {
            _ if placeholder.is_some() => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(colors.statusbar_fg)
                .child(
                    div().flex().flex_col().items_center().children(
                        placeholder
                            .unwrap_or_default()
                            .split('\n')
                            .map(|line| SharedString::from(line.to_string()))
                            .collect::<Vec<_>>(),
                    ),
                )
                .into_any_element(),
            Some(Mode::Text) => {
                let rows: Vec<_> = self
                    .text
                    .as_ref()
                    .map(|t| {
                        t.page
                            .rows
                            .iter()
                            .enumerate()
                            .map(|(ix, r)| {
                                self.row_element(
                                    ix,
                                    &r.text,
                                    r.highlight.clone(),
                                    colors.panel_fg_active,
                                    colors.selection_bg,
                                    colors.selection_fg,
                                )
                                .into_any_element()
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                div().flex().flex_col().children(rows).into_any_element()
            }
            Some(Mode::Hex) | Some(Mode::Binary) => {
                let rows: Vec<_> = self
                    .hex
                    .as_ref()
                    .map(|h| {
                        h.rows
                            .iter()
                            .enumerate()
                            .map(|(ix, r)| {
                                self.row_element(
                                    ix,
                                    &r.text,
                                    r.highlight.clone(),
                                    colors.panel_fg_active,
                                    colors.selection_bg,
                                    colors.selection_fg,
                                )
                                .into_any_element()
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                div().flex().flex_col().children(rows).into_any_element()
            }
            Some(Mode::Image) => match &self.image {
                Some((image, _, _)) => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        gpui::img(gpui::ImageSource::Render(image.clone()))
                            .object_fit(gpui::ObjectFit::ScaleDown)
                            .max_w_full()
                            .max_h_full(),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            },
            None => div().into_any_element(),
        };

        let bar = match self.bar {
            Bar::None => None,
            Bar::Find => Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .bg(colors.header_bg)
                    .text_color(colors.header_fg)
                    .child(div().text_size(px(12.)).child("Find:"))
                    .child(div().flex_1().child(Input::new(&self.find_input)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(colors.statusbar_fg)
                            .child("Enter next · Shift+Enter previous · Esc close"),
                    ),
            ),
            Bar::Goto => Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .bg(colors.header_bg)
                    .text_color(colors.header_fg)
                    .child(div().text_size(px(12.)).child("Go to:"))
                    .child(div().flex_1().child(Input::new(&self.goto_input)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(colors.statusbar_fg)
                            .child("line · 50% · 0x1F · Esc close"),
                    ),
            ),
        };

        let hints: &'static [&'static str] = match self.mode {
            // Its keys work once it has the keyboard.
            _ if self.embedded && !self.focus_handle.contains_focused(window, cx) => {
                &["Ctrl+Q close", "Tab to the quick view"]
            }
            _ if self.embedded => &[
                "Esc / Ctrl+Q close",
                "Tab back to the panel",
                "Ctrl+2 hex",
                "W wrap",
            ],
            Some(Mode::Image) => &[
                "Esc close",
                "Ctrl+1 text",
                "Ctrl+2 hex",
                "Ctrl+PgDn/PgUp next/prev file",
            ],
            Some(Mode::Hex) | Some(Mode::Binary) => &[
                "Esc close",
                "Ctrl+F find",
                "Ctrl+G offset",
                "Ctrl+1 text",
                "Ctrl+4 image",
                "Ctrl+PgDn/PgUp next/prev file",
            ],
            _ => &[
                "Esc close",
                "Ctrl+F find",
                "Ctrl+G line",
                "W wrap",
                "Ctrl+E encoding",
                "Ctrl+2 hex",
                "Ctrl+PgDn/PgUp next/prev file",
            ],
        };
        // What was just done comes instead of the keys; what stays true for
        // as long as the file is shown, beside them.
        let going = self.going_text().filter(|_| self.search_progress.is_none());
        let (notice, hints) = match (status, self.unproven) {
            _ if going.is_some() => (going.map(Into::into), hints),
            (Some(status), _) => (Some(status), &hints[..0]),
            (None, Some(why)) => (Some(why.message().into()), hints),
            (None, None) => (self.unread.clone().map(Into::into), hints),
        };

        let key_context = if self.embedded {
            "Viewer QuickView"
        } else {
            "Viewer"
        };
        div()
            .id("viewer")
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.panel_bg_active)
            .text_color(colors.panel_fg_active)
            .on_action(cx.listener(|this, _: &super::ViewerClose, window, cx| {
                if this.bar != Bar::None {
                    this.close_bar(window, cx);
                } else {
                    this.close(window, cx);
                }
            }))
            .on_action(cx.listener(
                |this, _: &crate::file_table::QuickSearchCancel, window, cx| {
                    if this.bar != Bar::None {
                        this.close_bar(window, cx);
                    } else {
                        this.close(window, cx);
                    }
                },
            ))
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                if this.bar != Bar::None {
                    this.close_bar(window, cx);
                } else {
                    this.close(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &super::ViewerPassword, _w, cx| {
                if this.bar == Bar::None {
                    this.ask_password(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &super::ViewerPageDown, _w, cx| this.page_down(cx)))
            .on_action(cx.listener(|this, _: &super::ViewerPageUp, _w, cx| this.page_up(cx)))
            .on_action(
                cx.listener(|this, _: &super::ViewerLineDown, _w, cx| this.scroll_rows(1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &super::ViewerLineUp, _w, cx| this.scroll_rows(-1, cx)),
            )
            .on_action(cx.listener(|this, _: &super::ViewerHome, _w, cx| this.go_home(cx)))
            .on_action(cx.listener(|this, _: &super::ViewerEnd, _w, cx| this.go_end(cx)))
            .on_action(cx.listener(|this, _: &super::ViewerLeft, _w, cx| this.scroll_left(cx)))
            .on_action(cx.listener(|this, _: &super::ViewerRight, _w, cx| this.scroll_right(cx)))
            .on_action(
                cx.listener(|this, _: &super::ViewerFind, window, cx| this.open_find(window, cx)),
            )
            .on_action(cx.listener(|this, _: &super::ViewerFindPrev, _w, cx| this.find(true, cx)))
            .on_action(
                cx.listener(|this, _: &super::ViewerGoto, window, cx| this.open_goto(window, cx)),
            )
            .on_action(cx.listener(|this, _: &super::ViewerWrap, _w, cx| this.toggle_wrap(cx)))
            .on_action(
                cx.listener(|this, _: &super::ViewerModeText, _w, cx| {
                    this.set_mode(Mode::Text, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &super::ViewerModeHex, _w, cx| this.set_mode(Mode::Hex, cx)),
            )
            .on_action(cx.listener(|this, _: &super::ViewerModeBinary, _w, cx| {
                this.set_mode(Mode::Binary, cx)
            }))
            .on_action(cx.listener(|this, _: &super::ViewerModeImage, _w, cx| {
                this.set_mode(Mode::Image, cx)
            }))
            .on_action(
                cx.listener(|this, _: &super::ViewerEncoding, _w, cx| this.cycle_encoding(cx)),
            )
            .on_action(cx.listener(|this, _: &super::ViewerNextFile, window, cx| {
                this.step_file(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &super::ViewerPrevFile, window, cx| {
                this.step_file(-1, window, cx)
            }))
            // Title bar.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_2()
                    .py_1()
                    .bg(colors.header_bg)
                    .text_color(colors.header_fg)
                    .text_size(px(12.))
                    .child(div().font_weight(gpui::FontWeight::BOLD).child(title_name))
                    .child(div().child(mode_text))
                    .child(div().child(size_text)),
            )
            // Body: the rows, over a canvas that measures the area.
            .child(
                div()
                    .id("viewer-body")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .px_2()
                    .font_family("monospace")
                    .text_size(FONT_SIZE)
                    .line_height(LINE_HEIGHT)
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _window, cx| {
                        let delta = event.delta.pixel_delta(LINE_HEIGHT);
                        let rows = (f32::from(delta.y) / f32::from(LINE_HEIGHT)).round() as i64;
                        if rows != 0 {
                            this.scroll_rows(-rows * 3 / 3, cx);
                        }
                    }))
                    .child(body)
                    .child(
                        gpui::canvas(
                            move |bounds, _window, cx| {
                                this.update(cx, |this, cx| this.record_viewport(bounds.size, cx));
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
            .when_some(bar, |root, bar| root.child(bar))
            // Status line.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_2()
                    .py_1()
                    .bg(colors.statusbar_bg)
                    .text_color(colors.statusbar_fg)
                    .text_size(px(11.))
                    .child(div().flex_none().whitespace_nowrap().child(position))
                    .child(notice_and_hints(
                        notice,
                        colors.warning,
                        hints,
                        self.fitted.clone(),
                        #[cfg(test)]
                        cx.entity().clone(),
                    )),
            )
    }
}
