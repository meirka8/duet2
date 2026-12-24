// SPDX-License-Identifier: MIT
//! Decoding a picture for the viewer, from a file that nobody vouches for:
//! F3 -- and the quick view, by merely moving the cursor -- opens whatever
//! is in the folder. A small file can ask for gigabytes of memory or name
//! other files to read, so everything is checked before it is spent.
//!
//! What the limits come to: a bitmap costs its file, its decoded pixels
//! (at most [`MAX_DECODED`]) and what the decoder keeps besides; an SVG
//! its text and tree (text at most [`MAX_SVG_TEXT`]) and at most
//! [`MAX_SVG_PIXELS`] of drawing surfaces.

use std::collections::HashMap;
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

/// The most pixels of drawing surfaces (canvas, and a layer for each
/// nested opacity, mask, clip or filter) alive at once: 512 MiB. A drawing
/// that needs more is drawn smaller.
const MAX_SVG_PIXELS: f64 = (1u64 << 27) as f64;

/// The most pixels an SVG may paint in total, a matter of time rather than
/// memory: some 250 times over the largest canvas.
const MAX_SVG_WORK: f64 = (1u64 << 32) as f64;

/// The most elements drawn, counting one again for each use of it.
const MAX_SVG_VISITS: u32 = 5_000_000;

/// The most memory an SVG's tree may take, by [`Expansion`]'s estimate.
const MAX_SVG_TREE: f64 = (512u64 << 20) as f64;

/// How deep an SVG may nest, following references: `usvg` and `resvg`
/// recurse, and the stack of the viewer's thread is sized for this.
const MAX_SVG_DEPTH: u32 = 1100;

/// The stack [`decode`] needs for that; only what is used of it takes
/// memory.
pub(super) const DECODE_STACK: usize = 64 << 20;

/// An SVG that would have to be drawn smaller than this to stay within the
/// limits is refused instead.
const MIN_SVG_SIDE: f32 = 256.0;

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
    let mut scale = (MAX_SIDE as f32 / w.max(h)).min(1.0);
    let side = |side: f32, scale: f32| ((side * scale).ceil() as u32).max(1);
    let cost = SvgCost::of(&tree, scale, side(w, scale), side(h, scale));
    let too_complex = || "Image too complex to show".to_string();
    if cost.visits > MAX_SVG_VISITS {
        return Err(too_complex());
    }
    let over = (cost.live / MAX_SVG_PIXELS).max(cost.work / MAX_SVG_WORK);
    if over > 1.0 {
        scale /= over.sqrt() as f32;
        if w.max(h) * scale < MIN_SVG_SIDE {
            return Err(too_complex());
        }
    }
    let (width, height) = (side(w, scale), side(h, scale));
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
    if !Expansion::is_acceptable(&doc) {
        return Err(SvgError::TooLarge("Image too complex to show".to_string()));
    }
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
    use memchr::memmem;

    let (Some(start), Some(end)) = (
        memmem::find(data, b"<!ENTITY"),
        memmem::rfind(data, b"<!ENTITY"),
    ) else {
        return 0;
    };
    let end = end + memchr::memchr(b'>', &data[end..]).unwrap_or(data.len() - end);
    let declared = &data[start..end];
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

/// What an element comes to once `usvg` has replaced references by copies.
#[derive(Clone, Copy, Default)]
struct Expanded {
    /// Bytes, roughly.
    size: f64,
    /// Vertices of the paths in it, each of which gets the mid-marker.
    vertices: f64,
    /// Paths in it, each of which gets the start and end markers.
    paths: f64,
    height: u32,
}

/// Works out [`Expanded`] for a document before `usvg` allocates it: a
/// marker is copied to every vertex of a path and a `<use>` copies its
/// target, so 80 KB of text can become gigabytes; and a long chain of
/// masks naming one another would run out of stack, which ends the
/// program. References made from a stylesheet are counted for markers
/// only, as if they applied to every path.
struct Expansion<'a, 'input> {
    ids: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    /// `None` while it is being worked out: a reference back to it is a
    /// loop, which `usvg` cuts.
    known: HashMap<roxmltree::NodeId, Option<Expanded>>,
}

/// The document nests deeper than [`MAX_SVG_DEPTH`].
struct TooDeep;

impl<'a, 'input> Expansion<'a, 'input> {
    fn is_acceptable(doc: &'a roxmltree::Document<'input>) -> bool {
        let mut this = Self {
            ids: doc
                .descendants()
                .filter_map(|node| Some((node.attribute("id")?, node)))
                .collect(),
            known: HashMap::new(),
        };
        let Ok(mut root) = this.element(doc.root_element(), 0) else {
            return false;
        };
        for style in doc.descendants().filter(|n| n.has_tag_name("style")) {
            for part in style.children().filter_map(|n| n.text()) {
                if this.markers_in(part, &mut root, 0).is_err() {
                    return false;
                }
            }
        }
        root.size <= MAX_SVG_TREE
    }

    fn element(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
        depth: u32,
    ) -> Result<Expanded, TooDeep> {
        if depth > MAX_SVG_DEPTH {
            return Err(TooDeep);
        }
        match self.known.get(&node.id()) {
            Some(known) => return Ok(known.unwrap_or_default()),
            None => self.known.insert(node.id(), None),
        };
        let mut sum = Expanded {
            size: 256.0,
            ..Expanded::default()
        };
        for child in node.children() {
            if child.is_element() {
                let child = self.element(child, depth + 1)?;
                sum.size += child.size;
                sum.vertices += child.vertices;
                sum.paths += child.paths;
                sum.height = sum.height.max(child.height);
            } else {
                sum.size += child.text().map_or(0, str::len) as f64;
            }
        }
        let tag = node.tag_name().name();
        if matches!(
            tag,
            "path" | "polyline" | "polygon" | "line" | "rect" | "circle" | "ellipse"
        ) {
            sum.paths += 1.0;
            sum.vertices += 8.0;
        }
        for attribute in node.attributes() {
            let (name, value) = (attribute.name(), attribute.value());
            sum.size += value.len() as f64;
            match name {
                "d" | "points" => sum.vertices += vertices(value),
                "href" => {
                    if let Some(target) = value.trim().strip_prefix('#').and_then(|id| self.id(id))
                    {
                        let target = self.element(target, depth + 1)?;
                        sum.height = sum.height.max(target.height);
                        if tag == "use" {
                            sum.size += target.size;
                            sum.vertices += target.vertices;
                            sum.paths += target.paths;
                        }
                    }
                }
                _ => {
                    for id in references(value) {
                        if let Some(target) = self.id(id) {
                            let target = self.element(target, depth + 1)?;
                            sum.height = sum.height.max(target.height);
                        }
                    }
                }
            }
        }
        // Now that the vertices are counted.
        for attribute in node.attributes() {
            match attribute.name() {
                "style" => self.markers_in(attribute.value(), &mut sum, depth)?,
                name @ ("marker" | "marker-start" | "marker-mid" | "marker-end") => {
                    self.marker(name, attribute.value(), &mut sum, depth)?;
                }
                _ => {}
            }
        }
        sum.height += 1;
        if sum.height > MAX_SVG_DEPTH {
            return Err(TooDeep);
        }
        self.known.insert(node.id(), Some(sum));
        Ok(sum)
    }

    fn id(&self, id: &str) -> Option<roxmltree::Node<'a, 'input>> {
        self.ids.get(id).copied()
    }

    /// Adds the markers a piece of CSS gives to the paths of `of`.
    fn markers_in(&mut self, css: &str, of: &mut Expanded, depth: u32) -> Result<(), TooDeep> {
        for declaration in css.split(['{', '}', ';']) {
            if let Some((name, value)) = declaration.split_once(':') {
                let name = name.trim();
                if name.starts_with("marker") {
                    self.marker(name, value, of, depth)?;
                }
            }
        }
        Ok(())
    }

    fn marker(
        &mut self,
        name: &str,
        value: &str,
        of: &mut Expanded,
        depth: u32,
    ) -> Result<(), TooDeep> {
        let copies = match name {
            "marker-start" | "marker-end" => of.paths,
            _ => of.vertices,
        };
        for id in references(value) {
            if let Some(target) = self.id(id) {
                of.size += copies * self.element(target, depth + 1)?.size;
            }
        }
        Ok(())
    }
}

/// The ids named as `url(#id)`.
fn references(value: &str) -> impl Iterator<Item = &str> {
    value.split("url(").skip(1).filter_map(|rest| {
        let rest = rest.trim_start().trim_start_matches(['"', '\'']);
        let id = rest.trim_start().strip_prefix('#')?;
        Some(id.split([')', '"', '\'', ' ']).next().unwrap_or(id))
    })
}

/// About how many vertices path data has: one for two numbers, and one for
/// each command (`h` and `v` take a single number).
fn vertices(data: &str) -> f64 {
    let (mut commands, mut numbers) = (0u32, 0u32);
    let mut in_number = false;
    for byte in data.bytes() {
        let digit = byte.is_ascii_digit() || byte == b'.';
        numbers += u32::from(digit && !in_number);
        commands += u32::from(byte.is_ascii_alphabetic());
        in_number = digit;
    }
    f64::from(commands) + f64::from(numbers) / 2.0
}

/// What drawing an SVG takes, in pixels, following how `resvg` allocates:
/// every isolated group (opacity, blending, mask, clip, filter) draws into
/// a layer of its own, as large as its content but at most 25 canvases.
struct SvgCost {
    /// Surfaces alive at once, at the worst moment.
    live: f64,
    /// Everything painted.
    work: f64,
    visits: u32,
    largest_layer: f64,
}

impl SvgCost {
    fn of(tree: &usvg::Tree, scale: f32, width: u32, height: u32) -> Self {
        let canvas = f64::from(width) * f64::from(height);
        let mut cost = Self {
            live: 0.0,
            work: 0.0,
            visits: 0,
            largest_layer: canvas * 25.0,
        };
        cost.live = canvas + cost.group(tree.root(), Transform::from_scale(scale, scale), canvas);
        cost
    }

    /// Adds `group` drawn onto a surface of `target` pixels; returns the
    /// surfaces needed on top of that one.
    fn group(&mut self, group: &usvg::Group, transform: Transform, target: f64) -> f64 {
        self.visits += 1;
        if self.visits > MAX_SVG_VISITS {
            return 0.0;
        }
        let transform = transform.pre_concat(group.transform());
        if !group.should_isolate() {
            return self.children(group, transform, target);
        }
        let layer = area(group.layer_bounding_box().to_rect(), transform).min(self.largest_layer);
        self.work += layer;
        let mut most = self.children(group, transform, layer);
        for filter in group.filters() {
            // Every step keeps its result; a blur has two buffers besides.
            let kept = layer * (filter.primitives().len() + 2) as f64;
            self.work += kept;
            for primitive in filter.primitives() {
                if let usvg::filter::Kind::Image(image) = primitive.kind() {
                    let inner = self.group(image.root(), transform, layer);
                    most = most.max(kept + inner);
                }
            }
            most = most.max(kept);
        }
        let mut clip = group.clip_path();
        let mut surfaces = 0.0;
        while let Some(path) = clip {
            surfaces += layer;
            self.work += layer;
            let inner = self.group(path.root(), transform.pre_concat(path.transform()), layer);
            most = most.max(surfaces + inner);
            clip = path.clip_path();
        }
        let mut mask = group.mask();
        let mut surfaces = 0.0;
        while let Some(of) = mask {
            // The mask's pixels and a coverage mask (a quarter of that).
            surfaces += layer * 1.25;
            self.work += layer;
            let inner = self.group(of.root(), transform, layer);
            most = most.max(surfaces + inner);
            mask = of.mask();
        }
        layer + most
    }

    fn children(&mut self, group: &usvg::Group, transform: Transform, target: f64) -> f64 {
        let mut most: f64 = 0.0;
        for node in group.children() {
            self.visits += 1;
            if self.visits > MAX_SVG_VISITS {
                break;
            }
            let inner = match node {
                usvg::Node::Group(group) => self.group(group, transform, target),
                usvg::Node::Path(path) => {
                    self.work += area(path.stroke_bounding_box(), transform).min(target);
                    let fill = path.fill().map(|fill| fill.paint());
                    let stroke = path.stroke().map(|stroke| stroke.paint());
                    [fill, stroke]
                        .into_iter()
                        .flatten()
                        .map(|paint| self.paint(paint, transform))
                        .fold(0.0, f64::max)
                }
                usvg::Node::Image(image) => match image.kind() {
                    usvg::ImageKind::SVG(tree) => {
                        self.work += target;
                        target + self.group(tree.root(), transform, target)
                    }
                    _ => 0.0,
                },
                usvg::Node::Text(text) => self.group(text.flattened(), transform, target),
            };
            most = most.max(inner);
        }
        most
    }

    fn paint(&mut self, paint: &usvg::Paint, transform: Transform) -> f64 {
        let usvg::Paint::Pattern(pattern) = paint else {
            return 0.0;
        };
        // One tile, at the size it is drawn. Not limited by `resvg`.
        let (sx, sy) = transform.pre_concat(pattern.transform()).get_scale();
        let scale = Transform::from_scale(sx, sy);
        let tile = area(pattern.rect().to_rect(), scale);
        self.work += tile;
        tile + self.group(pattern.root(), scale, tile)
    }
}

/// The pixels `rect` covers once drawn, with the margin `resvg` adds.
fn area(rect: usvg::Rect, transform: Transform) -> f64 {
    let Some(rect) = rect.transform(transform) else {
        return 0.0;
    };
    (f64::from(rect.width()) + 4.0) * (f64::from(rect.height()) + 4.0)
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

    fn on_the_viewer_stack(svg: Vec<u8>) -> Result<u32, String> {
        std::thread::Builder::new()
            .stack_size(DECODE_STACK)
            .spawn(move || decode(svg, true).map(|picture| picture.width))
            .unwrap()
            .join()
            .unwrap()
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

    /// Every nested opacity needs a layer as large as the canvas -- larger,
    /// where the content sticks out.
    #[test]
    fn an_svg_with_many_layers_is_drawn_smaller() {
        let nested = |depth: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='4096' height='4096'>{}\
                 <rect x='-9999' y='-9999' width='30000' height='30000' fill='#f00'/>{}</svg>",
                "<g opacity='0.999'>".repeat(depth),
                "</g>".repeat(depth)
            )
            .into_bytes()
        };
        let full = decode(nested(0), true).unwrap();
        assert_eq!(full.width, 4096);
        let smaller = decode(nested(4), true).unwrap();
        assert!((500..1200).contains(&smaller.width), "{}", smaller.width);
        assert_eq!(middle(&smaller)[2], 255);
        let refused = on_the_viewer_stack(nested(900)).unwrap_err();
        assert_eq!(refused, "Image too complex to show");
    }

    /// Copies made of markers and `<use>` targets, and chains of masks:
    /// refused by their estimate, in no time and little memory.
    #[test]
    fn an_svg_that_grows_by_references_is_refused() {
        let many = "<path d='M1 1L2 2L3 1z'/>".repeat(200);
        let line = format!("d='M0 0 {}'", "1 1 ".repeat(20_000));
        let chain = |length: usize| {
            let masks: String = (0..length)
                .map(|i| {
                    format!(
                        "<mask id='m{i}'><rect width='8' height='8' fill='#fff' \
                         mask='url(#m{})'/></mask>",
                        i + 1
                    )
                })
                .collect();
            format!("{masks}<rect width='8' height='8' mask='url(#m0)'/>")
        };
        for (what, body) in [
            (
                "marker attribute",
                format!("<marker id='a'>{many}</marker><path marker-mid='url(#a)' {line}/>"),
            ),
            (
                "marker on a group, by CSS",
                format!(
                    "<style>.x {{ marker: url(\"#a\") }}</style><marker id='a'>{many}</marker>\
                     <g class='x'><path {line}/></g>"
                ),
            ),
            (
                "use of a large path",
                format!(
                    "<defs><path id='a' {line}/></defs>{}",
                    "<use href='#a'/>".repeat(9000)
                ),
            ),
            ("chain of masks", chain(30_000)),
        ] {
            let error = on_the_viewer_stack(svg(&body)).unwrap_err();
            assert_eq!(error, "Image too complex to show", "{what}");
        }
        // The longest chain let through fits the stack.
        on_the_viewer_stack(svg(&chain(500))).unwrap();
        // Loops are no growth, and arrow heads are fine.
        let picture = decode(
            svg(
                "<marker id='a'><path d='M0 0L9 5L0 9z' marker-end='url(#a)'/></marker>\
                 <g id='g'><use href='#g'/><path stroke='#000' d='M0 0L8 8' marker-end='url(#a)'/>\
                 </g><rect width='8' height='8' fill='#00f'/>",
            ),
            true,
        )
        .unwrap();
        assert_eq!(middle(&picture), [255, 0, 0, 255]);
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
