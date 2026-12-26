// SPDX-License-Identifier: MIT
//! Text cut to a width with an ellipsis where it does the least harm: a file
//! name keeps its extension and the end of its stem, a folder in a path both
//! its ends.
//!
//! [`fit`] remembers its answers, so a row that is drawn again is neither
//! measured nor built again. It is for text whose width is known before the
//! layout; `compat::cut_with_ellipsis` is for the rest.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;

use gpui::{Font, Pixels, SharedString, TextRun, Window};
use unicode_segmentation::UnicodeSegmentation as _;

const ELLIPSIS: &str = "\u{2026}";

/// Characters of the end of a name kept beside its extension.
const NAME_END: usize = 6;

/// An extension of more characters than this is not one worth keeping.
const LONGEST_EXTENSION: usize = 12;

/// Answers kept by [`fit`], and by [`width`]: many screens of rows. Then it
/// starts afresh.
const REMEMBERED: usize = 4096;

/// What of a text too long stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keep {
    /// Its beginning.
    Start,
    /// Its beginning, a few characters of its end, and the extension: the
    /// last so many bytes, the dot included (0 for none).
    Name { extension: usize },
    /// As much of its beginning as of its end.
    Ends,
}

/// A text that did not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    pub text: SharedString,
    /// Up to here it is the beginning of the original...
    head: usize,
    /// ...and after the ellipsis the original from here on.
    tail: usize,
}

impl Cut {
    /// Where `range` of the original is in [`Self::text`]: nothing, or in
    /// one or two parts.
    pub fn place(&self, range: Range<usize>) -> impl Iterator<Item = Range<usize>> + use<> {
        let shift = |ix: usize| ix - self.tail + self.head + ELLIPSIS.len();
        let head = range.start.min(self.head)..range.end.min(self.head);
        let tail = shift(range.start.max(self.tail))..shift(range.end.max(self.tail));
        [head, tail].into_iter().filter(|r| !r.is_empty())
    }
}

/// `text` in `available`, by the widths of its characters (their first
/// byte and width, in the order of the text).
fn cut(text: &str, chars: &[(usize, f32)], ellipsis: f32, available: f32, keep: Keep) -> Cut {
    let room = (available - ellipsis).max(0.);
    let sum = |chars: &[(usize, f32)]| -> f32 { chars.iter().map(|c| c.1).sum() };
    let (mut tail_from, share, most) = match keep {
        Keep::Start => (chars.len(), 0., 0),
        Keep::Ends => (chars.len(), 0.5, usize::MAX),
        Keep::Name { extension } => {
            let dot = text.len().saturating_sub(extension);
            let from = chars.partition_point(|c| c.0 < dot);
            let extension = &chars[from..];
            if extension.len() > LONGEST_EXTENSION || sum(extension) > room * 0.5 {
                (chars.len(), 0.6, NAME_END)
            } else {
                (from, 0.6, NAME_END)
            }
        }
    };
    let mut tail_width = sum(&chars[tail_from..]);
    for _ in 0..most {
        match tail_from.checked_sub(1) {
            Some(before) if tail_width + chars[before].1 <= room * share => {
                tail_from = before;
                tail_width += chars[before].1;
            }
            _ => break,
        }
    }
    let mut head_to = 0;
    let mut width = tail_width;
    while head_to < tail_from && width + chars[head_to].1 <= room {
        width += chars[head_to].1;
        head_to += 1;
    }
    let byte = |ix: usize| chars.get(ix).map_or(text.len(), |c| c.0);
    let head = text[..byte(head_to)].trim_end();
    let tail = byte(tail_from);
    Cut {
        text: format!("{head}{ELLIPSIS}{}", &text[tail..]).into(),
        head: head.len(),
        tail,
    }
}

fn shape(text: &SharedString, font: &Font, size: Pixels, window: &Window) -> gpui::ShapedLine {
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text.clone(), size, &[run], None)
}

/// How wide `text` (one line) is drawn. Remembered, as by [`fit`].
pub fn width(text: &SharedString, font: &Font, size: Pixels, window: &Window) -> Pixels {
    let asked = (text.clone(), f32::from(size).to_bits(), font.clone());
    if let Some(width) = WIDTHS.with_borrow(|widths| widths.get(&asked).copied()) {
        return width;
    }
    let width = shape(text, font, size, window).width;
    WIDTHS.with_borrow_mut(|widths| {
        if widths.len() >= REMEMBERED {
            widths.clear();
        }
        widths.insert(asked, width);
    });
    width
}

#[derive(PartialEq, Eq, Hash)]
struct Asked {
    text: SharedString,
    keep: Keep,
    available: u32,
    size: u32,
    font: Font,
}

thread_local! {
    static WIDTHS: RefCell<HashMap<(SharedString, u32, Font), Pixels>> = RefCell::default();
    static ANSWERS: RefCell<HashMap<Asked, Option<Cut>>> = RefCell::default();
    static ADVANCES: RefCell<Vec<Advances>> = RefCell::default();
}

/// How wide each ASCII character is in a font.
struct Advances {
    font: Font,
    size: Pixels,
    of: [f32; 128],
}

impl Advances {
    fn new(font: &Font, size: Pixels, window: &Window) -> Self {
        let text_system = window.text_system();
        let id = text_system.resolve_font(font);
        let of = std::array::from_fn(|c| {
            let c = c as u8;
            if c.is_ascii_control() {
                return f32::INFINITY;
            }
            text_system
                .advance(id, size, char::from(c))
                .map_or(f32::INFINITY, |advance| f32::from(advance.width))
        });
        Self {
            font: font.clone(),
            size,
            of,
        }
    }
}

/// Fonts and sizes kept in `ADVANCES`: a few are in use at a time.
const FONTS_REMEMBERED: usize = 16;

/// Whether `text` fits by the widths of its characters alone. Most texts in
/// a list do, and need neither be shaped nor remembered. `false`: it is not
/// known.
fn surely_fits(text: &str, available: Pixels, font: &Font, size: Pixels, window: &Window) -> bool {
    if !text.is_ascii() {
        return false;
    }
    ADVANCES.with_borrow_mut(|known| {
        let at = known.iter().position(|a| a.size == size && a.font == *font);
        let at = at.unwrap_or_else(|| {
            if known.len() >= FONTS_REMEMBERED {
                known.clear();
            }
            known.push(Advances::new(font, size, window));
            known.len() - 1
        });
        let wide: f32 = text.bytes().map(|c| known[at].of[usize::from(c)]).sum();
        // A pair of characters may stand a little farther apart.
        wide * 1.02 + 1. <= f32::from(available)
    })
}

/// `text` (one line) cut to `available`; `None` if it fits as it is.
pub fn fit(
    text: &SharedString,
    keep: Keep,
    available: Pixels,
    font: Font,
    size: Pixels,
    window: &Window,
) -> Option<Cut> {
    if text.is_empty() || surely_fits(text, available, &font, size, window) {
        return None;
    }
    let asked = Asked {
        text: text.clone(),
        keep,
        available: f32::from(available).to_bits(),
        size: f32::from(size).to_bits(),
        font,
    };
    if let Some(answer) = ANSWERS.with_borrow(|answers| answers.get(&asked).cloned()) {
        return answer;
    }
    let answer = measure_and_cut(text, keep, available, &asked.font, size, window);
    ANSWERS.with_borrow_mut(|answers| {
        if answers.len() >= REMEMBERED {
            answers.clear();
        }
        answers.insert(asked, answer.clone());
    });
    answer
}

/// The least room the folders of a cut path get beside the name.
const FOLDERS_ROOM: Pixels = gpui::px(32.);

/// The path `text` (one line) cut to `available` among its folders, so that
/// the name at its end stays whole; the name itself is cut only where there
/// is no room for it, and then no folder is shown. `None` if all of it fits.
/// Not remembered: for a few rows at a time.
///
/// The first `archive` bytes (0 for none) are the path of an archive the rest
/// is in, with the slash after it. Its name is shown in any case, and has at
/// most half of the room if that is not enough for both names.
pub fn fit_path(
    text: &SharedString,
    archive: usize,
    available: Pixels,
    font: &Font,
    size: Pixels,
    window: &Window,
) -> Option<SharedString> {
    if width(text, font, size, window) <= available {
        return None;
    }
    // The slash at the end of a folder belongs to its name.
    let name_at = text.trim_end_matches('/').rfind('/').map_or(0, |at| at + 1);
    let name = SharedString::from(text[name_at..].to_string());
    let folders = SharedString::from(text[..name_at].to_string());
    let mut room = available - width(&name, font, size, window);
    let in_archive = text[..archive].trim_end_matches('/').rfind('/');
    let in_archive = in_archive.map_or(0, |at| at + 1)..archive;
    while name_at > 0 && room >= FOLDERS_ROOM {
        let cut = fit(&folders, Keep::Ends, room, font.clone(), size, window);
        let has_archive = cut.as_ref().is_none_or(|cut| {
            archive == 0 || cut.head >= in_archive.end || cut.tail <= in_archive.start
        });
        if !has_archive {
            break;
        }
        let shown = cut.map_or(folders.clone(), |cut| cut.text);
        let answer = SharedString::from(format!("{shown}{name}"));
        // The two can be a little wider side by side than apart.
        let over = width(&answer, font, size, window) - available;
        if over <= Pixels::ZERO {
            return Some(answer);
        }
        room -= over.max(gpui::px(1.));
    }
    let cut_name = |name: &SharedString, room: Pixels| {
        let extension = match name.rfind('.') {
            Some(dot) if dot > 0 && !name.ends_with('/') => name.len() - dot,
            _ => 0,
        };
        let keep = Keep::Name { extension };
        let cut = fit(name, keep, room, font.clone(), size, window);
        cut.map_or(name.clone(), |cut| cut.text)
    };
    // (An archive the text ends with is the name itself.)
    if archive == 0 || archive > name_at {
        return Some(cut_name(&name, available));
    }
    let before = if in_archive.start > 0 {
        "\u{2026}/"
    } else {
        ""
    };
    let between = if archive < name_at { "/\u{2026}/" } else { "/" };
    let archive = SharedString::from(text[in_archive].trim_end_matches('/').to_string());
    let measure = |text: &str| width(&text.to_string().into(), font, size, window);
    let mut room = available - measure(before) - measure(between);
    loop {
        let rest = (room - width(&name, font, size, window)).max(room / 2.);
        let archive = cut_name(&archive, rest);
        let name = cut_name(&name, room - width(&archive, font, size, window));
        let answer = format!("{before}{archive}{between}{name}");
        let over = measure(&answer) - available;
        if over <= Pixels::ZERO || room <= Pixels::ZERO {
            return Some(answer.into());
        }
        room -= over.max(gpui::px(1.));
    }
}

/// Shapes the characters `part` of `text` and enters their widths in
/// `chars`; returns how wide they are together.
fn weigh(
    text: &str,
    chars: &mut [(usize, f32)],
    part: Range<usize>,
    font: &Font,
    size: Pixels,
    window: &Window,
) -> Pixels {
    let from = chars[part.start].0;
    let to = chars.get(part.end).map_or(text.len(), |c| c.0);
    let line = shape(&text[from..to].to_string().into(), font, size, window);
    let chars = &mut chars[part];
    chars.iter_mut().for_each(|c| c.1 = 0.);
    // Each glyph up to the next one to its right, whatever the direction of
    // the text, counts for the character its bytes begin in.
    let mut glyphs: Vec<(f32, usize)> = line
        .runs
        .iter()
        .flat_map(|run| &run.glyphs)
        .map(|glyph| (f32::from(glyph.position.x), glyph.index + from))
        .collect();
    glyphs.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (nth, &(x, index)) in glyphs.iter().enumerate() {
        let next = glyphs.get(nth + 1).map_or(f32::from(line.width), |g| g.0);
        let char = chars.partition_point(|c| c.0 <= index).saturating_sub(1);
        chars[char].1 += next - x;
    }
    line.width
}

fn measure_and_cut(
    text: &SharedString,
    keep: Keep,
    available: Pixels,
    font: &Font,
    size: Pixels,
    window: &Window,
) -> Option<Cut> {
    let mut chars: Vec<(usize, f32)> = text
        .grapheme_indices(true)
        .map(|(ix, _)| (ix, 0.))
        .collect();
    // Of a text far too long only the ends are measured: about as many
    // characters as there is room for, narrow ones allowed for.
    let some = (available / size / 0.4).ceil().max(0.) as usize + LONGEST_EXTENSION;
    let whole = chars.len() <= 2 * some
        || weigh(text, &mut chars, 0..some, font, size, window) <= available;
    if whole {
        let all = 0..chars.len();
        if weigh(text, &mut chars, all, font, size, window) <= available {
            return None;
        }
    } else {
        let end = chars.len() - some..chars.len();
        chars[some..end.start]
            .iter_mut()
            .for_each(|c| c.1 = f32::INFINITY);
        weigh(text, &mut chars, end, font, size, window);
    }
    let ellipsis = f32::from(width(&ELLIPSIS.into(), font, size, window));
    let available = f32::from(available);
    let mut room = available;
    let mut answer = cut(text, &chars, ellipsis, room, keep);
    // The parts can be a little wider side by side than they were.
    for _ in 0..3 {
        let over = f32::from(width(&answer.text, font, size, window)) - available;
        if over <= 0. {
            break;
        }
        room -= over.max(1.);
        answer = cut(text, &chars, ellipsis, room, keep);
    }
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    /// `text` in the room of so many characters.
    fn cut_to(text: &str, available: usize, keep: Keep) -> Cut {
        let chars: Vec<_> = text
            .grapheme_indices(true)
            .map(|(ix, _)| (ix, 1.))
            .collect();
        cut(text, &chars, 1., available as f32, keep)
    }

    fn name(text: &str, available: usize) -> String {
        let extension = text.rfind('.').map_or(0, |dot| text.len() - dot);
        cut_to(text, available, Keep::Name { extension })
            .text
            .to_string()
    }

    #[test]
    fn a_cut_name_keeps_its_extension_and_the_end_of_its_stem() {
        assert_eq!(
            name("IMG_20251224_183012_holid.jpeg", 20),
            "IMG_2025\u{2026}_holid.jpeg"
        );
        assert_ne!(
            name("IMG_20251224_183012_holi.jpeg", 16),
            name("IMG_20251224_183012_holid.jpeg", 16)
        );
        // No extension, or one too long to be one.
        assert_eq!(
            name("a folder with a long name", 14),
            "a folde\u{2026}g name"
        );
        assert_eq!(
            name("notes.about-this-and-that-and-more", 14),
            "notes.a\u{2026}d-more"
        );
        // Too little room for the extension and anything else.
        assert_eq!(name("something.jpeg", 6), "so\u{2026}peg");
        assert_eq!(name("something.jpeg", 0), "\u{2026}");
    }

    #[test]
    fn the_other_ways_to_cut() {
        let ends = cut_to("a-rather-long-folder", 11, Keep::Ends);
        assert_eq!(ends.text.as_ref(), "a-rat\u{2026}older");
        let start = cut_to("2025-12-24 18:30", 12, Keep::Start);
        assert_eq!(
            start.text.as_ref(),
            "2025-12-24\u{2026}",
            "no space before it"
        );
    }

    #[test]
    fn characters_of_several_code_points_stay_whole() {
        // e with a combining accent, a family, a flag.
        let text = "e\u{301}e\u{301}e\u{301}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{1f1eb}\u{1f1f7}e\u{301}e\u{301}.txt";
        let whole: Vec<&str> = text.graphemes(true).collect();
        for available in 0..whole.len() {
            let cut = cut_to(text, available, Keep::Name { extension: 4 });
            for part in cut.text.graphemes(true) {
                assert!(part == ELLIPSIS || whole.contains(&part), "{part:?}");
            }
        }
    }

    #[test]
    fn a_marked_part_is_found_in_the_cut_text() {
        let text = "IMG_20251224_183012_holid.jpeg";
        let cut = cut_to(text, 20, Keep::Name { extension: 5 });
        let marked =
            |range| -> Vec<String> { cut.place(range).map(|r| cut.text[r].to_string()).collect() };
        assert_eq!(marked(0..3), ["IMG"]);
        assert_eq!(marked(20..25), ["holid"]);
        assert_eq!(marked(9..12), [""; 0], "not shown");
        assert_eq!(marked(4..22), ["2025", "_ho"]);
    }

    #[gpui::test]
    fn the_answer_fits_and_is_remembered(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let (font, size) = (gpui::font("Any"), gpui::px(10.));
            let text = SharedString::from("IMG_20251224_183012_holid.jpeg");
            let keep = Keep::Name { extension: 5 };
            let whole = width(&text, &font, size, window);
            assert_eq!(fit(&text, keep, whole, font.clone(), size, window), None);
            let ask = || fit(&text, keep, whole * 0.6, font.clone(), size, window).unwrap();
            let first = ask();
            assert!(width(&first.text, &font, size, window) <= whole * 0.6);
            assert!(first.text.ends_with(".jpeg"));
            // Far too long, where only the ends are measured: the same rule.
            let long = SharedString::from(format!("{}_holid.jpeg", "IMG_2025".repeat(40)));
            let cut = fit(&long, keep, whole * 0.6, font.clone(), size, window).unwrap();
            assert_eq!(cut.text, first.text);
            // The very same string, not another like it.
            assert_eq!(first.text.as_ptr(), ask().text.as_ptr());
        });
    }

    #[gpui::test]
    fn what_surely_fits_does(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let (font, size) = (gpui::font("Any"), gpui::px(10.));
            let fits = |text: &str, room| surely_fits(text, room, &font, size, window);
            let name = SharedString::from("a name.txt");
            let whole = width(&name, &font, size, window);
            assert!(fits(&name, whole * 1.1 + px(1.)));
            assert!(!fits(&name, whole - px(0.1)));
            // Not known without shaping.
            assert!(!fits("\u{e9}t\u{e9}", px(1000.)));
            assert!(!fits("a\nb", px(1000.)));
        });
    }

    #[gpui::test]
    fn a_path_is_cut_among_its_folders(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let (font, size) = (gpui::font("Any"), gpui::px(10.));
            let wide = |text: &str| width(&text.to_string().into(), &font, size, window);
            let fitted_in = |text: &str, archive: &str, room: Pixels| {
                let (text, archive) = (text.to_string().into(), archive.len());
                let cut = fit_path(&text, archive, room, &font, size, window)?;
                assert!(wide(&cut) <= room, "{cut}");
                Some(cut.to_string())
            };
            let fitted = |text: &str, room: Pixels| fitted_in(text, "", room);
            let path = format!("a.zip/sub/{}needle.txt", "deep/".repeat(30));
            assert_eq!(fitted(&path, wide(&path)), None);
            let cut = fitted(&path, wide(&path) / 2.).unwrap();
            assert!(cut.starts_with("a.zip/sub/deep/"), "{cut}");
            assert!(cut.ends_with("deep/needle.txt"), "{cut}");
            assert_eq!(cut.matches(ELLIPSIS).count(), 1, "{cut}");
            // A folder's slash is not where its name begins.
            let cut = fitted(&format!("{path}/folder/"), wide(&path) / 2.).unwrap();
            assert!(cut.ends_with("/folder/"), "{cut}");
            // Just the name, then not all of that.
            let name = wide("needle.txt") + px(8.);
            assert_eq!(fitted(&path, name).as_deref(), Some("needle.txt"));
            let cut = fitted(&path, wide("needle.txt") - px(8.)).unwrap();
            assert!(cut.starts_with("n") && cut.ends_with(".txt"), "{cut}");

            // Of what is in an archive, that archive is seen too.
            let long = "needle_in_a_very_long_file_name_that_goes_on_final.txt";
            let half = wide(long) / 2.;
            let cut = fitted_in(&format!("good.zip/{long}"), "good.zip/", half).unwrap();
            assert!(cut.starts_with("good.zip/needle_"), "{cut}");
            assert!(cut.ends_with("_final.txt"), "{cut}");
            for folder in ["", &"deep/".repeat(30)] {
                let archive = format!("{}good.zip/", "far/".repeat(30));
                let path = format!("{archive}{folder}{long}");
                let begins = match folder {
                    "" => "\u{2026}/good.zip/needle_",
                    _ => "\u{2026}/good.zip/\u{2026}/needle_",
                };
                let cut = fitted_in(&path, &archive, half * 1.2).unwrap();
                assert!(cut.starts_with(begins), "{cut}");
                assert!(cut.ends_with("_final.txt"), "{cut}");
            }
            // The archive's name is long too: each has its part.
            let path = format!("{long}.zip/{long}");
            let cut = fitted_in(&path, &format!("{long}.zip/"), half).unwrap();
            let (archive, name) = cut.split_once('/').unwrap();
            assert!(
                archive.starts_with("need") && archive.ends_with(".zip"),
                "{cut}"
            );
            assert!(name.starts_with("need") && name.ends_with(".txt"), "{cut}");
        });
    }

    /// Every kind of line break, between text of both directions.
    #[gpui::test]
    fn a_line_break_is_measured_as_a_blank(cx: &mut gpui::TestAppContext) {
        let vcx = cx.add_empty_window();
        vcx.update(|window, _| {
            let font = window.text_style().font();
            let size = gpui::px(12.);
            for c in (0..=0x10ffff).filter_map(char::from_u32) {
                if !crate::input::is_line_break(c) {
                    continue;
                }
                let text = SharedString::from(format!("two{c}\u{5d0}\u{5d1}{c}"));
                let wide = width(&text, &font, size, window);
                assert_eq!(width(&text, &font, size, window), wide);
                fit(&text, Keep::Ends, wide / 2., font.clone(), size, window);
            }
        });
    }
}
