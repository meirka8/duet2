// SPDX-License-Identifier: MIT
//! Decoding a picture for the viewer, from a file that nobody vouches for:
//! F3 -- and the quick view, by merely moving the cursor -- opens whatever
//! is in the folder. A small file can ask for gigabytes of memory or name
//! other files to read.
//!
//! A bitmap is measured before it is decoded: it costs its file, its
//! decoded pixels (at most [`MAX_DECODED`]) and what the decoder keeps
//! besides. Of an SVG only the text ([`MAX_SVG_TEXT`]) and the canvas
//! ([`MAX_SIDE`]) are limited. What `usvg` and `resvg` make of that text
//! is not, and cannot be told from it: a small one written for the purpose
//! can take any amount of memory or time, or run out of stack, which ends
//! the program (see `known_issues.md`).

use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use resvg::tiny_skia::{Pixmap, Transform};
use usvg::roxmltree;

/// The longest side of what is handed to the GPU.
const MAX_SIDE: u32 = 4096;

/// The most pixels a bitmap may have: 134 megapixels, room for the 100 and
/// 108 megapixel photos of today's cameras. 512 MiB as RGBA.
const MAX_PIXELS: u64 = 1 << 27;

/// The most bytes the decoded pixels may take in the file's own format
/// (16-bit and floating-point pixels are larger than RGBA).
const MAX_DECODED: u64 = 512 << 20;

/// Bitmaps up to this size are scaled down with the smoother filter, which
/// needs a floating-point copy; larger ones by averaging.
const MAX_SMOOTH_PIXELS: u64 = 24_000_000;

/// The most text an SVG may have, decompressed, with its embedded SVGs.
const MAX_SVG_TEXT: usize = 64 << 20;

/// The most elements and text nodes in an SVG (`usvg` allows as many).
const MAX_SVG_NODES: u32 = 1_000_000;

/// A stack on which drawings nested as deep as `usvg` allows (1024 groups)
/// do not run out; only what is used of it takes memory. References that
/// go round in a circle run out of any stack.
pub(super) const DECODE_STACK: usize = 64 << 20;

/// A decoded picture, straight BGRA as `gpui` wants it.
#[derive(Debug)]
pub(super) struct Decoded {
    pub(super) bgra: Vec<u8>,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// Decodes `bytes`; the error is for the user.
pub(super) fn decode(bytes: Vec<u8>, svg_by_name: bool) -> Result<Decoded, String> {
    if svg_by_name || bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        decode_svg(&bytes)
    } else {
        decode_bitmap(bytes)
    }
}

fn decode_bitmap(bytes: Vec<u8>) -> Result<Decoded, String> {
    use image::ImageDecoder as _;

    let cannot_decode = |e: image::ImageError| match e {
        image::ImageError::Limits(_) => {
            "Image too large to show: decoding it needs too much memory".to_string()
        }
        e => format!("Can't decode image: {e}"),
    };
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Can't decode image: {e}"))?;
    reader.limits(limits);
    // Reads the header only. Of an animation the first frame is shown, and
    // these are the dimensions of the canvas every frame is drawn on.
    let decoder = reader.into_decoder().map_err(cannot_decode)?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_PIXELS || decoder.total_bytes() > MAX_DECODED {
        return Err(format!(
            "Image too large to show: {w} \u{d7} {h} pixels ({} megapixels)",
            pixels.div_ceil(1_000_000)
        ));
    }
    let mut decoded = image::DynamicImage::from_decoder(decoder).map_err(cannot_decode)?;
    if w > MAX_SIDE || h > MAX_SIDE {
        let scale = MAX_SIDE as f32 / w.max(h) as f32;
        let to = |side: u32| ((side as f32 * scale) as u32).max(1);
        decoded = if pixels > MAX_SMOOTH_PIXELS {
            decoded.thumbnail_exact(to(w), to(h))
        } else {
            decoded.resize_exact(to(w), to(h), image::imageops::FilterType::Triangle)
        };
    }
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = rgba.into_raw();
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Decoded {
        bgra,
        width,
        height,
    })
}

fn decode_svg(bytes: &[u8]) -> Result<Decoded, String> {
    let budget = Arc::new(AtomicUsize::new(MAX_SVG_TEXT));
    let tree = parse_svg(bytes, &budget)?;
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if w <= 0.0 || h <= 0.0 {
        return Err("Empty SVG".to_string());
    }
    let scale = (MAX_SIDE as f32 / w.max(h)).min(1.0);
    let side = |side: f32| ((side * scale).ceil() as u32).max(1);
    let (width, height) = (side(w), side(h));
    let mut pixmap =
        Pixmap::new(width, height).ok_or_else(|| "Image too large to show".to_string())?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut bgra = pixmap.take();
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        let alpha = pixel[3];
        if alpha > 0 && alpha < 255 {
            let a = f32::from(alpha) / 255.0;
            for channel in &mut pixel[..3] {
                *channel = (f32::from(*channel) / a).min(255.0) as u8;
            }
        }
    }
    Ok(Decoded {
        bgra,
        width,
        height,
    })
}

/// `usvg` options under which a drawing cannot reach outside its own file.
/// The defaults read any path an `<image>` or `<feImage>` names. (Fonts
/// and stylesheets are not loaded from files either way.)
pub(crate) fn self_contained_svg_options() -> usvg::Options<'static> {
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options
}

/// Parses an SVG or SVGZ. `budget` is what is left of [`MAX_SVG_TEXT`] for
/// it and the SVGs embedded in it as data URIs.
fn parse_svg(data: &[u8], budget: &Arc<AtomicUsize>) -> Result<usvg::Tree, String> {
    let mut options = self_contained_svg_options();
    let exceeded = Arc::new(std::sync::OnceLock::<String>::new());
    options.image_href_resolver.resolve_data = {
        let (budget, exceeded) = (budget.clone(), exceeded.clone());
        Box::new(move |mime, data, _| {
            // Embedded bitmaps are not drawn by this build of `resvg`.
            if !matches!(mime, "image/svg+xml" | "text/plain") {
                return None;
            }
            // Refused already: not again for every `<use>` of the image.
            if exceeded.get().is_some() {
                return None;
            }
            // As in `usvg` itself, an embedded SVG has no images.
            let mut options = self_contained_svg_options();
            options.image_href_resolver.resolve_data = Box::new(|_, _, _| None);
            match parse_svg_with(&data, &budget, &options) {
                Ok(tree) => Some(usvg::ImageKind::SVG(tree)),
                Err(SvgError::Invalid) => None,
                Err(SvgError::TooLarge(message)) => {
                    let _ = exceeded.set(message);
                    None
                }
            }
        })
    };
    let tree = parse_svg_with(data, budget, &options).map_err(|e| match e {
        SvgError::Invalid => "Not a valid SVG".to_string(),
        SvgError::TooLarge(message) => message,
    })?;
    match exceeded.get() {
        Some(message) => Err(message.clone()),
        None => Ok(tree),
    }
}

enum SvgError {
    Invalid,
    TooLarge(String),
}

fn parse_svg_with(
    data: &[u8],
    budget: &AtomicUsize,
    options: &usvg::Options,
) -> Result<usvg::Tree, SvgError> {
    let too_large = || {
        SvgError::TooLarge(format!(
            "Image too large to show: the SVG has more than {} MiB of text",
            MAX_SVG_TEXT >> 20
        ))
    };
    let left = budget.load(Ordering::Relaxed);
    let inflated;
    let data = if data.starts_with(&[0x1f, 0x8b]) {
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(data)
            .take(left as u64 + 1)
            .read_to_end(&mut text)
            .map_err(|_| SvgError::Invalid)?;
        inflated = text;
        inflated.as_slice()
    } else {
        data
    };
    let text = std::str::from_utf8(data);
    // A cut-off character at the limit must not read as "not valid".
    let spent = data.len().saturating_add(entity_expansion(data));
    if spent > left {
        return Err(too_large());
    }
    budget.store(left - spent, Ordering::Relaxed);
    let xml_options = roxmltree::ParsingOptions {
        allow_dtd: true,
        nodes_limit: MAX_SVG_NODES,
    };
    let doc =
        roxmltree::Document::parse_with_options(text.map_err(|_| SvgError::Invalid)?, xml_options)
            .map_err(|e| match e {
                roxmltree::Error::NodesLimitReached => {
                    SvgError::TooLarge("Image too complex to show".to_string())
                }
                _ => SvgError::Invalid,
            })?;
    usvg::Tree::from_xmltree(&doc, options).map_err(|e| match e {
        usvg::Error::ElementsLimitReached => {
            SvgError::TooLarge("Image too complex to show".to_string())
        }
        _ => SvgError::Invalid,
    })
}

/// An upper bound of what the document's own entities (`<!ENTITY a "...">`,
/// used as `&a;`) add to its text: "billion laughs". Zero without any.
fn entity_expansion(data: &[u8]) -> usize {
    let declared = internal_subset(data);
    if memchr::memmem::find(declared, b"<!ENTITY").is_none() {
        return 0;
    }
    let own_references = |text: &[u8]| {
        memchr::memchr_iter(b'&', text)
            .filter(|&at| {
                let rest = &text[at + 1..];
                !["#", "amp;", "lt;", "gt;", "quot;", "apos;"]
                    .iter()
                    .any(|known| rest.starts_with(known.as_bytes()))
            })
            .count()
    };
    // The parser allows 255 references within one entity.
    let nested = if own_references(declared) > 0 { 256 } else { 1 };
    declared
        .len()
        .saturating_mul(own_references(data))
        .saturating_mul(nested)
}

/// What stands between the brackets of `<!DOCTYPE svg [...]>`, where alone
/// entities are declared. This reads the file from the top exactly as
/// `roxmltree` does (`tokenizer.rs`), so nothing that looks like a beginning
/// or an end hides a declaration from it. It stops where the parser fails.
fn internal_subset(data: &[u8]) -> &[u8] {
    /// From the first of `ends` that is not in quotes.
    fn unquoted<'a>(data: &'a [u8], ends: &[&[u8]]) -> &'a [u8] {
        let mut at = 0;
        while at < data.len() {
            let rest = &data[at..];
            if ends.iter().any(|end| rest.starts_with(end)) {
                return rest;
            }
            at += match rest[0] {
                quote @ (b'"' | b'\'') => {
                    memchr::memchr(quote, &rest[1..]).map_or(rest.len(), |len| len + 2)
                }
                _ => 1,
            };
        }
        &[]
    }
    /// Past the first `end`, looking from `skip` on.
    fn past<'a>(data: &'a [u8], skip: usize, end: &[u8]) -> &'a [u8] {
        memchr::memmem::find(&data[skip..], end).map_or(&[], |at| &data[skip + at + end.len()..])
    }
    /// Past blanks, comments and processing instructions.
    fn past_misc(mut data: &[u8]) -> &[u8] {
        loop {
            let blank = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
            let blanks = data.iter().take_while(|b| blank(b)).count();
            data = &data[blanks..];
            data = if data.starts_with(b"<!--") {
                past(data, 4, b"-->")
            } else if data.starts_with(b"<?") {
                past(data, 2, b"?>")
            } else {
                return data;
            };
        }
    }

    let mut rest = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if rest.starts_with(b"<?xml ") {
        // Unlike the other instructions it has values in quotes.
        rest = unquoted(rest, &[b"?>"]).get(2..).unwrap_or_default();
    }
    rest = past_misc(rest);
    if !rest.starts_with(b"<!DOCTYPE") {
        return &[];
    }
    let Some(subset) = unquoted(rest, &[b"[", b">"]).strip_prefix(b"[") else {
        return &[];
    };
    rest = subset;
    loop {
        rest = past_misc(rest);
        rest = if rest.starts_with(b"<!ENTITY") {
            unquoted(rest, &[b">"]).get(1..).unwrap_or_default()
        } else if rest.starts_with(b"<!") {
            // The parser ends these at the first `>`, in quotes or not.
            past(rest, 2, b">")
        } else {
            // `]`, or something it refuses.
            return &subset[..subset.len() - rest.len()];
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write as _;

    fn gzip(data: impl Fn(&mut dyn std::io::Write)) -> Vec<u8> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        data(&mut out);
        out.finish().unwrap()
    }

    /// An SVG that is almost all blanks: `megabytes` of them.
    fn svgz_bomb(megabytes: usize) -> Vec<u8> {
        gzip(|out| {
            out.write_all(b"<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>")
                .unwrap();
            let blanks = vec![b' '; 1 << 20];
            for _ in 0..megabytes {
                out.write_all(&blanks).unwrap();
            }
            out.write_all(b"</svg>").unwrap();
        })
    }

    fn base64(data: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n =
                chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
            for i in 0..4 {
                out.push(if i <= chunk.len() {
                    ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char
                } else {
                    '='
                });
            }
        }
        out
    }

    fn svg(body: &str) -> Vec<u8> {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
             width='8' height='8'>{body}</svg>"
        )
        .into_bytes()
    }

    /// The colour in the middle, BGRA.
    fn middle(picture: &Decoded) -> [u8; 4] {
        let at = ((picture.height / 2 * picture.width + picture.width / 2) * 4) as usize;
        picture.bgra[at..at + 4].try_into().unwrap()
    }

    /// A PNG of `w` x `h` whose pixel data ends at once: enough to see
    /// whether the header alone is refused.
    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8], data: &[u8]| {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(data);
            let mut crc = flate2::Crc::new();
            crc.update(kind);
            crc.update(data);
            png.extend(crc.sum().to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 0, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib.write_all(&[0; 64]).unwrap();
        chunk(b"IDAT", &zlib.finish().unwrap());
        chunk(b"IEND", &[]);
        png
    }

    fn gif_header(w: u16, h: u16) -> Vec<u8> {
        let mut gif = b"GIF89a".to_vec();
        gif.extend(w.to_le_bytes());
        gif.extend(h.to_le_bytes());
        gif.extend([0, 0, 0]);
        // One 1 x 1 frame of an otherwise empty animation.
        gif.extend([0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0x80, 0, 0, 0, 255, 255, 255]);
        gif.extend([2, 2, 0x44, 1, 0, 0x3b]);
        gif
    }

    #[test]
    fn an_oversized_bitmap_is_refused_by_its_header() {
        for (name, bytes) in [
            ("png", png_header(22_000, 22_000)),
            ("gif", gif_header(22_000, 22_000)),
        ] {
            let error = decode(bytes, false).unwrap_err();
            assert_eq!(
                error, "Image too large to show: 22000 \u{d7} 22000 pixels (484 megapixels)",
                "{name}"
            );
        }
        // 100 megapixels are not "too large": this one is only cut short.
        let error = decode(png_header(12_000, 9_000), false).unwrap_err();
        assert!(error.starts_with("Can't decode image"), "{error}");
        assert_eq!(decode(gif_header(30, 20), false).unwrap().width, 30);
    }

    #[test]
    fn a_large_bitmap_is_scaled_down_keeping_its_shape_and_colours() {
        // Below and above `MAX_SMOOTH_PIXELS`.
        for (w, h) in [(8192, 512), (16_384, 1536)] {
            let gray = image::GrayImage::from_pixel(w, h, image::Luma([90]));
            let mut png = std::io::Cursor::new(Vec::new());
            gray.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let picture = decode(png.into_inner(), false).unwrap();
            assert_eq!((picture.width, picture.height), (4096, h * 4096 / w));
            assert_eq!(middle(&picture), [90, 90, 90, 255]);
        }
    }

    #[test]
    fn an_svg_reads_no_other_file() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.svg");
        std::fs::write(&other, svg("<rect width='8' height='8' fill='#f00'/>")).unwrap();
        let path = other.display();
        for body in [
            format!("<image href='{path}' width='8' height='8'/>"),
            format!("<image xlink:href='{path}' width='8' height='8'/>"),
            format!(
                "<filter id='f'><feImage href='{path}'/></filter>\
                 <rect width='8' height='8' fill='none' filter='url(#f)'/>"
            ),
            format!("<use href='{path}'/>"),
            format!(
                "<style>@import url('{path}'); @font-face {{ font-family: x; src: \
                 url('{path}') }}</style><text y='8' font-family='x'>x</text>"
            ),
        ] {
            let picture = decode(svg(&body), true).unwrap();
            assert_eq!(middle(&picture)[3], 0, "drew {path} for {body}");
        }
    }

    #[test]
    fn an_svg_drawn_inside_an_svg_still_shows_but_not_its_references() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.svg");
        std::fs::write(&other, svg("<rect width='8' height='8' fill='#f00'/>")).unwrap();
        let embed = |inner: Vec<u8>| {
            svg(&format!(
                "<image width='8' height='8' href='data:image/svg+xml;base64,{}'/>",
                base64(&inner)
            ))
        };
        let blue = svg("<rect width='8' height='8' fill='#00f'/>");
        let picture = decode(embed(blue), true).unwrap();
        assert_eq!(middle(&picture), [255, 0, 0, 255]);

        let nested = svg(&format!(
            "<image width='8' height='8' href='{}'/>",
            other.display()
        ));
        let picture = decode(embed(nested), true).unwrap();
        assert_eq!(middle(&picture)[3], 0);
    }

    #[test]
    fn an_svgz_that_inflates_without_end_is_refused() {
        let bomb = svgz_bomb(200);
        assert!(bomb.len() < 2 << 20);
        let error = decode(bomb, true).unwrap_err();
        assert!(error.starts_with("Image too large to show"), "{error}");

        // The same hidden in an embedded image, in several pieces.
        let part = base64(&svgz_bomb(40));
        let image =
            format!("<image width='8' height='8' href='data:image/svg+xml;base64,{part}'/>");
        let error = decode(svg(&image.repeat(3)), true).unwrap_err();
        assert!(error.starts_with("Image too large to show"), "{error}");

        // An ordinary one shows.
        let small = gzip(|out| {
            out.write_all(&svg("<rect width='8' height='8' fill='#0f0'/>"))
                .unwrap();
        });
        assert_eq!(middle(&decode(small, true).unwrap()), [0, 255, 0, 255]);
    }

    #[test]
    fn entities_that_expand_without_end_are_refused() {
        let with = |entities: &str, body: &str| {
            let mut data = format!("<!DOCTYPE svg [{entities}]>").into_bytes();
            data.extend(svg(body));
            data
        };
        let long = "x".repeat(1 << 20);
        let body = format!("<desc>{}</desc>", "&a;".repeat(1000));
        let error = decode(with(&format!("<!ENTITY a '{long}'>"), &body), true).unwrap_err();
        assert!(error.starts_with("Image too large to show"), "{error}");

        // The same where the last value holds what looks like its end.
        let tricks = format!(
            "<!ENTITY a '{}'><!ENTITY b '&gt;>{}'>",
            "x".repeat(10_000),
            "&a;".repeat(200)
        );
        let body = format!("<desc>{}</desc>", "&b;".repeat(1000));
        let error = decode(with(&tricks, &body), true).unwrap_err();
        assert!(error.starts_with("Image too large to show"), "{error}");

        // As drawing programs use them.
        let picture = decode(
            with(
                "<!ENTITY red '#f00'>",
                "<desc>a &amp; b</desc><rect width='8' height='8' fill='&red;'/>",
            ),
            true,
        )
        .unwrap();
        assert_eq!(middle(&picture), [0, 0, 255, 255]);
    }

    /// Old Illustrator exports declare their namespaces as entities.
    #[test]
    fn brackets_after_the_document_type_are_not_its_end() {
        let entities = format!("<!ENTITY ns 'http://example.org/{}'>", "x".repeat(1000));
        for later in [
            "<style>g[id]>path{fill:#f00}</style>",
            "<desc>a]></desc>",
            "<desc>a] ></desc>",
            "<!--]>-->",
        ] {
            let mut data = format!("<!DOCTYPE svg [{entities}]>").into_bytes();
            data.extend(svg(&format!(
                "<desc>{}{}</desc>{later}",
                "x".repeat(130_000),
                "&ns;".repeat(500)
            )));
            // Before, the whole drawing counted as declared.
            assert!(entity_expansion(&data) < 600_000, "{later}");
            let result = decode(data, true);
            assert!(result.is_ok(), "{later}: {:?}", result.unwrap_err());
        }
    }

    #[test]
    fn declarations_cannot_be_hidden_from_the_count() {
        let long = "x".repeat(100_000);
        let bomb = format!("<!ENTITY a '{long}'>");
        let body = svg(&format!("<desc>{}</desc>", "&a;".repeat(10_000)));
        for (before, inside) in [
            ("", ""),
            ("", "<!-- ]> -->"),
            ("", "<!-- ' -->"),
            ("", "<?x ]> ' ?>"),
            ("", "<!ENTITY b ']>'>"),
            ("", "<!ENTITY b \"]>'\">"),
            ("", "<!ENTITY % b ']>'>"),
            ("", "<!ENTITY b SYSTEM ']>'>"),
            ("", "<!ENTITY b PUBLIC \"]>\" ']>' NDATA c>"),
            ("", "<!ELEMENT svg ANY ]>"),
            ("", "<!ELEMENT svg '>"),
            ("", "<!ATTLIST svg a CDATA \"]>"),
            ("", "<!NOTATION n ' ]>"),
            ("\u{feff}", ""),
            ("\u{feff}\r\n\t ", ""),
            ("<?xml version='1.0'?>", ""),
            ("<?xml version='?>' encoding=\"?>\"?>", ""),
            ("<!-- <!ENTITY a ''> ]> -->", ""),
            ("<!--><!DOCTYPE svg []>-->", ""),
            ("<?x <!DOCTYPE svg []> '?>", ""),
        ] {
            for id in ["", " SYSTEM '[]>'", " PUBLIC \"[]>'\" '[\"]>' "] {
                let mut data = format!("{before}<!DOCTYPE svg{id}[{inside}{bomb}] >").into_bytes();
                data.extend(&body);
                assert!(
                    std::str::from_utf8(&data).is_ok_and(|text| {
                        // The parser does see the declaration.
                        let text = text
                            .replace(&long, "x")
                            .replace(&"&a;".repeat(10_000), "&a;");
                        let options = roxmltree::ParsingOptions {
                            allow_dtd: true,
                            ..Default::default()
                        };
                        roxmltree::Document::parse_with_options(&text, options)
                            .is_ok_and(|doc| doc.descendants().any(|n| n.text() == Some("x")))
                    }),
                    "a poor test: {before} {id} {inside}"
                );
                let error = decode(data, true).unwrap_err();
                assert!(
                    error.starts_with("Image too large to show"),
                    "{before} {id} {inside}: {error}"
                );
            }
        }
    }

    #[test]
    fn an_external_entity_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.txt");
        std::fs::write(&other, "<rect width='8' height='8' fill='#f00'/>").unwrap();
        for path in [
            other.display().to_string(),
            format!("file://{}", other.display()),
        ] {
            let mut data = format!("<!DOCTYPE svg [<!ENTITY a SYSTEM '{path}'>]>").into_bytes();
            data.extend(svg("&a;"));
            assert_eq!(decode(data, true).unwrap_err(), "Not a valid SVG");
        }
    }

    #[test]
    fn a_refused_embedded_image_is_not_unpacked_for_every_use_of_it() {
        let image = |uses: usize| {
            svg(&format!(
                "<image id='i' width='8' height='8' href='data:image/svg+xml;base64,{}'/>{}",
                base64(&svgz_bomb(80)),
                "<use href='#i'/>".repeat(uses)
            ))
        };
        let time = |bytes| {
            let started = std::time::Instant::now();
            let error = decode(bytes, true).unwrap_err();
            assert!(error.starts_with("Image too large to show"), "{error}");
            started.elapsed()
        };
        let once = time(image(0));
        assert!(time(image(20)) < once * 6);
    }

    /// Peak memory of one file, in a process of its own:
    /// `DUET_IMAGE=<file> cargo nextest run -p duet-ui --release
    /// --run-ignored only --no-capture peak_memory`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn measure_peak_memory() {
        let path = std::path::PathBuf::from(std::env::var_os("DUET_IMAGE").unwrap());
        let svg = path
            .extension()
            .is_some_and(|e| e.to_string_lossy().starts_with("svg"));
        let started = std::time::Instant::now();
        let bytes = std::fs::read(&path).unwrap();
        let result = std::thread::Builder::new()
            .stack_size(DECODE_STACK)
            .spawn(move || decode(bytes, svg))
            .unwrap()
            .join()
            .unwrap();
        let shown = match &result {
            Ok(picture) => format!("{} x {}", picture.width, picture.height),
            Err(e) => e.clone(),
        };
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let peak = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        eprintln!(
            "MEASURED {}: {shown}; {peak}; {:?}",
            path.display(),
            started.elapsed()
        );
    }
}
