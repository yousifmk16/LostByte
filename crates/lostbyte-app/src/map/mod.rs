//! The map: a folder drawn as nested frames whose names are as loud as the folders are big.
//! This module paints the blocks and says where the names go; the window sets the names.

pub mod labels;
pub mod light;
pub mod motion;
pub mod moves;
pub mod view;

use std::collections::HashSet;

use lostbyte_core::format;
use lostbyte_core::scan::live::REST;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{Nest, Nested, Rect, layout_nested};
use rayon::prelude::*;
use slint::{Rgb8Pixel, SharedPixelBuffer};

use crate::filetype::{Bucket, bucket_for_name};
use light::Lens;
use motion::Shown;

/// What the map is drawn with. Colors are RGB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub ground: [u8; 3],
    /// Frames, by depth; deeper ones use the last.
    pub shells: [[u8; 3]; 4],
    pub kinds: [[u8; 3]; crate::filetype::BUCKETS],
    /// Can be freed, and what stays of something that shrinks.
    pub free: [u8; 3],
    pub free_dull: [u8; 3],
    /// Blocks that are not lit.
    pub unlit: [u8; 3],
    /// Text on blocks.
    ink: [u8; 3],
    /// Shaded blocks, in place of flat ones.
    pub cushion: bool,
    /// The time to color blocks by age, in place of by kind.
    pub age_at: Option<i64>,
}

impl Look {
    pub fn of(t: &crate::settings::palette::Tokens) -> Look {
        let rgb = |c: crate::settings::palette::Rgb| [c.0, c.1, c.2];
        let (ground, shells) = (rgb(t.canvas), t.shells.map(rgb));
        let between = |i: usize| ((u16::from(ground[i]) + u16::from(shells[0][i])) / 2) as u8;
        Look {
            ground,
            shells,
            kinds: Bucket::ALL.map(|b| b.rgb_in(t.dark)),
            free: rgb(t.free),
            free_dull: rgb(t.free_dull),
            unlit: [between(0), between(1), between(2)],
            ink: rgb(t.ink),
            cushion: false,
            age_at: None,
        }
    }

    /// The colors with what the settings say about blocks.
    pub fn with(s: &crate::settings::Settings, now: i64) -> Look {
        use crate::settings::{TreemapColor, TreemapStyle};
        let mut look = Look::of(&s.tokens());
        look.cushion = s.treemap_style == TreemapStyle::Cushion;
        look.age_at = (s.treemap_color == TreemapColor::Age).then_some(now);
        if !s.treemap_frames {
            look.shells = [look.ground; 4];
        }
        look
    }

    /// The color for something last changed at `modified`, light enough for the text on it.
    fn aged(&self, modified: i64, now: i64) -> [u8; 3] {
        let base = crate::filetype::age_rgb(modified, now);
        (0..=20)
            .map(|i| crate::filetype::mix(base, [255; 3], i as f32 / 20.0))
            .find(|&c| contrast(c, self.ink) >= if self.cushion { 6.5 } else { 5.0 })
            .unwrap_or([255; 3])
    }
}

/// WCAG contrast ratio.
fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let light = |c: [u8; 3]| {
        let l = c.map(|v| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        });
        0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2] + 0.05
    };
    let (a, b) = (light(a), light(b));
    a.max(b) / a.min(b)
}

/// One line of text on the map, in logical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub text: String,
    pub size: f32,
    pub face: usize,
    pub weight: i32,
    pub on: On,
}

/// What a line of text is on, which decides its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum On {
    Block,
    /// A frame's name strip.
    Shell,
    Unlit,
}

/// How a block is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coat {
    color: [u8; 3],
    /// Share of the block, from the bottom, that can be freed.
    lit: f32,
    /// Marks a block of which a good part can be freed: 1, or less while the mark grows.
    corner: f32,
}

impl Coat {
    pub fn plain(color: [u8; 3]) -> Coat {
        Coat { color, lit: 0.0, corner: 0.0 }
    }
}

/// What the map lights up, with the numbers for it.
#[derive(Clone, Copy)]
pub struct Lit<'a> {
    pub lens: light::Lens,
    /// Shrink, build folders, temporary files.
    pub parts: &'a [light::Light; 3],
    /// What the search found: only that keeps its color.
    pub found: Option<&'a light::Light>,
}

/// Least share of a block that must be free to get its corner marked.
const CORNER_SHARE: f64 = 0.1;

pub struct Drawn {
    /// One for each block.
    pub coats: Vec<Coat>,
    /// In physical pixels.
    pub blocks: Vec<Nested>,
    /// See [`motion::Shown::key`].
    pub keys: Vec<u64>,
    pub lines: Vec<Line>,
    /// The block that each line is on.
    pub line_on: Vec<usize>,
}

fn nest(scale: f32) -> Nest {
    Nest {
        gap_top: 3.0 * scale,
        gap: 1.0 * scale,
        head_top: 30.0 * scale,
        head: 22.0 * scale,
        inset: 2.0 * scale,
        open_w: 96.0 * scale,
        open_h: 62.0 * scale,
        min_area: 260.0 * scale * scale,
    }
}

/// Lays `focus` out in `w` by `h` physical pixels; `scale` is physical pixels per logical one.
/// `kinds` comes from [`crate::filetype::folder_kinds`], `vis` as in `layout_nested`.
#[allow(clippy::too_many_arguments)]
pub fn draw(tree: &Tree, kinds: &[u8], focus: NodeId, w: u32, h: u32, scale: f32, look: &Look, vis: Option<&[u64]>, lit: Lit) -> Drawn {
    let area = Rect { x: 0.0, y: 0.0, w: w.max(1) as f32, h: h.max(1) as f32 };
    let blocks = layout_nested(tree, focus, area, &nest(scale), vis);
    let shown: HashSet<NodeId> = blocks.iter().filter(|b| b.rest == 0).map(|b| b.node).collect();
    let mut lines = Vec::new();
    let mut line_on = Vec::new();
    let mut coats = Vec::with_capacity(blocks.len());
    for (i, b) in blocks.iter().enumerate() {
        line_on.resize(lines.len(), i.saturating_sub(1));
        if b.head.is_some() {
            coats.push(Coat { color: look.shells[usize::from(b.depth).min(look.shells.len() - 1)], lit: 0.0, corner: 0.0 });
            write_name(tree, b, scale, On::Shell, None, &mut lines);
            continue;
        }
        let kind = kind_of(tree, kinds, b.node);
        let free = |i: usize| lit.parts[i].in_block(tree, b, &shown);
        let part = match lit.lens {
            Lens::Shrink => Some(free(0)),
            Lens::Builds => Some(free(1)),
            Lens::Temp => Some(free(2)),
            Lens::Bin => Some(0),
            Lens::Kind(k) if k != kind => Some(0),
            Lens::Kind(_) | Lens::None => None,
        };
        let part = match lit.found {
            Some(f) => (f.in_block(tree, b, &shown) == 0).then_some(0),
            None => part,
        };
        let coat = match part {
            Some(0) => Coat { color: look.unlit, lit: 0.0, corner: 0.0 },
            Some(f) => Coat { color: look.free_dull, lit: (f as f64 / b.size.max(1) as f64).min(1.0) as f32, corner: 0.0 },
            None => {
                let some = (0..3).map(free).fold(0, u64::saturating_add);
                let corner = lit.lens == Lens::None && b.rect.w.min(b.rect.h) >= 30.0 * scale && some as f64 >= b.size as f64 * CORNER_SHARE && some > 0;
                let color = match (look.age_at, lit.lens) {
                    (Some(now), Lens::None) => look.aged(tree.node(b.node).modified, now),
                    _ => look.kinds[kind as usize],
                };
                Coat { color, lit: 0.0, corner: f32::from(corner) }
            }
        };
        coats.push(coat);
        let on = if part == Some(0) { On::Unlit } else { On::Block };
        // Says how much of it goes when a part stays.
        let of = part.filter(|&f| f > 0 && coat.lit < 0.98);
        write_name(tree, b, scale, on, of, &mut lines);
    }
    line_on.resize(lines.len(), blocks.len().saturating_sub(1));
    // What stands for small files has the most common ending in its name, which can change.
    let name = |n: &str| motion::hash(0, if n.starts_with(REST) { b"" } else { n.as_bytes() });
    let keys = motion::keys(&blocks, &tree.path(focus), |b| tree.with_name(b.node, name));
    Drawn { coats, blocks, keys, lines, line_on }
}

/// Rows of the picture that one processor core paints.
struct Band<'a> {
    px: &'a mut [Rgb8Pixel],
    w: usize,
    /// The first row, and the one after the last.
    top: usize,
    end: usize,
}

/// A picture of `blocks`, `w` by `h` physical pixels.
#[cfg(test)]
pub fn paint(blocks: &[Shown], w: u32, h: u32, scale: f32, look: &Look, moving: bool) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut image = SharedPixelBuffer::<Rgb8Pixel>::new(w.max(1), h.max(1));
    paint_into(&mut image, blocks, scale, look, moving);
    image
}

/// Paints `blocks` over what is in `image`. At rest their edges are put on whole pixels; while
/// they are `moving` the edges are blended, so that slow blocks do not jump from pixel to pixel.
pub fn paint_into(image: &mut SharedPixelBuffer<Rgb8Pixel>, blocks: &[Shown], scale: f32, look: &Look, moving: bool) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let pool = PAINTERS.as_ref();
    let rows = h.div_ceil(pool.map_or(1, rayon::ThreadPool::current_num_threads)).max(64);
    let (ground, radius) = (pixel(look.ground), 3.0 * scale);
    let paint = |(i, px): (usize, &mut [Rgb8Pixel])| {
        let top = i * rows;
        let end = top + px.len() / w;
        let mut band = Band { px, w, top, end };
        band.px.fill(ground);
        for b in blocks {
            let r = if moving { b.rect } else { on_pixels(&b.rect, w, h) };
            if r.y >= end as f32 || r.y + r.h <= top as f32 || r.x >= w as f32 || r.x + r.w <= 0.0 {
                continue;
            }
            let c = &b.coat;
            band.fill(&r, radius, c.color, r.y);
            if c.lit > 0.0 {
                let from = b.rect.y + b.rect.h * (1.0 - c.lit);
                band.fill(&r, radius, look.free, if moving { from } else { from.round() });
            }
            if look.cushion && !b.frame && c.color != look.unlit {
                band.shade(&r);
            }
            if c.corner > 0.0 {
                band.corner(&r, radius, 14.0 * scale * c.corner, look.free);
            }
        }
    };
    let bands = image.make_mut_slice();
    match pool {
        Some(p) => p.install(|| bands.par_chunks_mut(rows * w).enumerate().for_each(paint)),
        None => bands.chunks_mut(rows * w).enumerate().for_each(paint),
    }
}

/// The threads that paint. In rayon's own the window would wait for what a scan does there.
static PAINTERS: std::sync::LazyLock<Option<rayon::ThreadPool>> = std::sync::LazyLock::new(|| {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).clamp(1, 6);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("lostbyte-paint-{i}"));
    pool.start_handler(|_| crate::draw_first()).build().ok()
});

fn pixel(c: [u8; 3]) -> Rgb8Pixel {
    Rgb8Pixel { r: c[0], g: c[1], b: c[2] }
}

fn on_pixels(r: &Rect, w: usize, h: usize) -> Rect {
    let at = |v: f32, max: usize| v.round().clamp(0.0, max as f32);
    let (x, y) = (at(r.x, w), at(r.y, h));
    Rect { x, y, w: (at(r.x + r.w, w) - x).max(0.0), h: (at(r.y + r.h, h) - y).max(0.0) }
}

pub fn kind_of(tree: &Tree, kinds: &[u8], id: NodeId) -> Bucket {
    match tree.dir_index(id) {
        Some(di) => kinds.get(di).map_or(Bucket::Other, |&k| Bucket::from_index(k)),
        None => tree.with_name(id, bucket_for_name),
    }
}

/// "SteamLibrary › steamapps" for a run of folders in one block; see [`Nested::end`].
pub fn block_name(tree: &Tree, b: &Nested) -> String {
    if b.rest > 0 {
        return format!("{} smaller items", format::count(u64::from(b.rest)));
    }
    if tree.with_name(b.node, |n| n.starts_with(REST)) {
        return "Smaller files".into();
    }
    let mut run: Vec<NodeId> = vec![b.end];
    if b.end != b.node {
        run.extend(tree.ancestors(b.end).take_while(|&a| a != b.node));
        run.push(b.node);
    }
    run.iter().rev().map(|&id| tree.name(id).to_string()).collect::<Vec<_>>().join(" › ")
}

/// `freed`: how much of the block goes, when that is not all of it.
fn write_name(tree: &Tree, b: &Nested, scale: f32, on: On, freed: Option<u64>, out: &mut Vec<Line>) {
    let (x, y, w, h) = (b.rect.x / scale, b.rect.y / scale, b.rect.w / scale, b.rect.h / scale);
    if w < 44.0 || h < 16.0 {
        return;
    }
    let mut size = format::bytes(b.size);
    if let Some(head) = b.head {
        let head = head / scale;
        let (font, pad) = if b.depth == 0 { (16.0, 9.0) } else { (13.0, 7.0) };
        let room = w - 2.0 * pad;
        let size_w = labels::width(&size, labels::TEXT) * font;
        let name = block_name(tree, b);
        let with_size = room - size_w - 8.0 >= 40.0;
        let name_w = (labels::width(&name, labels::TEXT) * font).min(if with_size { room - size_w - 8.0 } else { room });
        let y = y + (head - font * 1.3) / 2.0;
        out.push(Line { x: x + pad, y, w: name_w, text: name, size: font, face: labels::TEXT, weight: 700, on });
        if with_size {
            out.push(Line { x: x + pad + name_w + 8.0, y, w: size_w, text: size, size: font, face: labels::TEXT, weight: 400, on });
        }
        return;
    }
    let name = block_name(tree, b);
    if let Some(f) = freed {
        size = format!("{} of {size}", format::bytes(f));
    }
    let Some(fit) = labels::fit(&name, &size, w, h) else { return };
    let mut top = y + fit.pad;
    let inner = w - 2.0 * fit.pad;
    let weight = if fit.face == labels::TEXT && fit.size < 15.0 { 640 } else { 800 };
    for text in fit.lines {
        out.push(Line { x: x + fit.pad, y: top, w: inner, text, size: fit.size, face: fit.face, weight, on });
        top += fit.size * labels::LINE;
    }
    if let Some(s) = fit.sub {
        out.push(Line { x: x + fit.pad, y: top, w: inner, text: size, size: s, face: labels::TEXT, weight: if s < 15.0 { 420 } else { 340 }, on });
    }
}

impl Band<'_> {
    /// The rows of the band that `r` touches, and its columns.
    fn span(&self, r: &Rect) -> (std::ops::Range<usize>, usize, usize) {
        let whole = |v: f32| v.max(0.0) as usize;
        let rows = whole(r.y.floor()).max(self.top)..whole((r.y + r.h).ceil()).min(self.end);
        let x0 = whole(r.x.floor()).min(self.w);
        (rows, x0, whole((r.x + r.w).ceil()).clamp(x0, self.w))
    }

    fn row(&mut self, y: usize, x0: usize, x1: usize) -> &mut [Rgb8Pixel] {
        &mut self.px[(y - self.top) * self.w..][x0..x1]
    }

    /// Fills a rectangle with rounded corners, from `from` down.
    fn fill(&mut self, r: &Rect, radius: f32, c: [u8; 3], from: f32) {
        let radius = radius.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        let solid = pixel(c);
        let (rows, x0, x1) = self.span(r);
        let rows = rows.start.max(from.max(0.0) as usize)..rows.end;
        // Columns at each side that the edge or a corner may leave partly uncovered.
        let side = radius.ceil() as usize + 1;
        for y in rows {
            let mid = y as f32 + 0.5;
            let below = (y as f32 + 1.0 - from).clamp(0.0, 1.0);
            let down = below * cover(mid - r.y).min(cover(r.y + r.h - mid));
            let edge = (mid - r.y).min(r.y + r.h - mid);
            let row = self.row(y, x0, x1);
            let n = row.len();
            // Rounded rows need the corner; the others at most the outermost pixels.
            let rounded = edge < radius;
            let ends = if rounded { side } else { 1 }.min(n);
            if n > 2 * ends {
                if down >= 1.0 { row[ends..n - ends].fill(solid) } else { row[ends..n - ends].iter_mut().for_each(|p| blend(p, c, down)) }
            }
            let ends = if n > 2 * ends { ends } else { n.div_ceil(2) };
            for i in 0..ends {
                for (k, x) in [(i, x0 + i), (n - 1 - i, x0 + n - 1 - i)].into_iter().take(if i == n - 1 - i { 1 } else { 2 }) {
                    let at = x as f32 + 0.5;
                    let across = (at - r.x).min(r.x + r.w - at);
                    let (dx, dy) = (radius - across, radius - edge);
                    let share = if dx > 0.0 && dy > 0.0 { cover(radius - dx.hypot(dy)) * below } else { down * cover(across) };
                    blend(&mut row[k], c, share);
                }
            }
        }
    }

    /// Shades a block from the upper left to the lower right. Kept slight: names stand on it.
    fn shade(&mut self, r: &Rect) {
        let (rows, x0, x1) = self.span(r);
        let (bw, bh) = ((x1 - x0).max(1) as f32, r.h.max(1.0));
        for y in rows {
            let down = ((y as f32 - r.y).clamp(0.0, bh) * 6144.0 / bh) as u32;
            for (i, p) in self.row(y, x0, x1).iter_mut().enumerate() {
                // 65536 is the color itself; 1.04 to 0.85 of it from corner to corner.
                let f = 68_096 - down - (i as f32 * 6144.0 / bw) as u32;
                let s = |v: u8| ((u32::from(v) * f + 32_768) >> 16).min(255) as u8;
                *p = Rgb8Pixel { r: s(p.r), g: s(p.g), b: s(p.b) };
            }
        }
    }

    /// Fills the lower right corner of a block, `side` along both edges.
    fn corner(&mut self, r: &Rect, radius: f32, side: f32, c: [u8; 3]) {
        let (x1, y1) = (r.x + r.w, r.y + r.h);
        let area = Rect { x: (x1 - side).max(r.x), y: (y1 - side).max(r.y), w: side.min(r.w), h: side.min(r.h) };
        let (rows, a, b) = self.span(&area);
        for y in rows {
            let up = y1 - (y as f32 + 0.5);
            for (i, p) in self.row(y, a, b).iter_mut().enumerate() {
                let left = x1 - ((a + i) as f32 + 0.5);
                let (dx, dy) = (radius - left, radius - up);
                let round = if dx > 0.0 && dy > 0.0 { cover(radius - dx.hypot(dy)) } else { cover(left).min(cover(up)) };
                // The slanted edge, half a pixel wide on each side.
                blend(p, c, round * cover((side - left - up) * std::f32::consts::FRAC_1_SQRT_2));
            }
        }
    }
}

/// How much of a pixel is covered whose middle is `inside` pixels from the edge.
fn cover(inside: f32) -> f32 {
    (inside + 0.5).clamp(0.0, 1.0)
}

fn blend(p: &mut Rgb8Pixel, c: [u8; 3], share: f32) {
    if share >= 1.0 {
        *p = pixel(c);
    } else if share > 0.0 {
        let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * share).round() as u8;
        *p = Rgb8Pixel { r: mix(p.r, c[0]), g: mix(p.g, c[1]), b: mix(p.b, c[2]) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filetype::folder_kinds;
    use crate::rows::tests::entry as entry_hidden;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};

    fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool) -> RawEntry {
        entry_hidden(name, parent, size, is_dir, false)
    }

    static NOTHING: std::sync::LazyLock<[light::Light; 3]> = std::sync::LazyLock::new(Default::default);

    fn dark() -> Lit<'static> {
        Lit { lens: Lens::None, parts: &NOTHING, found: None }
    }

    fn look() -> Look {
        Look::of(&crate::settings::Settings::default().tokens())
    }

    fn sample() -> Tree {
        let mut v = vec![entry("C:\\", NO_PARENT, 0, true), entry("Videos", 0, 0, true), entry("Steam", 0, 0, true), entry("common", 2, 0, true)];
        v.push(entry("trip.mp4", 1, 5_000_000, false));
        v.push(entry("game.pak", 3, 3_000_000, false));
        v.push(entry("game.dll", 3, 900_000, false));
        for i in 0..4000 {
            v.push(entry(&format!("{i}.txt"), 1, 10 + i, false));
        }
        Tree::build(v, 0)
    }

    #[test]
    fn draws_every_size_and_scale() {
        let tree = sample();
        let kinds = folder_kinds(&tree);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for (w, h) in [(1u32, 1u32), (7, 300), (300, 7), (1060, 500), (2560, 1300)] {
                let d = draw(&tree, &kinds, tree.root(), w, h, scale, &look(), None, dark());
                let image = paint(&motion::shown(&d), w, h, scale, &look(), false);
                assert_eq!((image.width(), image.height(), d.coats.len()), (w, h, d.blocks.len()));
                for l in &d.lines {
                    assert!(l.x >= 0.0 && l.y >= 0.0 && l.w > 0.0, "{l:?}");
                    assert!((l.x + l.w) * scale <= w as f32 + 1.0 && (l.y + l.size) * scale <= h as f32 + 1.0, "{l:?}");
                }
            }
        }
    }

    #[test]
    fn names_a_run_of_folders_and_the_small_items() {
        let tree = sample();
        let d = draw(&tree, &folder_kinds(&tree), tree.root(), 1200, 700, 1.0, &look(), None, dark());
        assert!(d.lines.iter().any(|l| l.text == "Steam › common" && l.on == On::Shell));
        assert!(d.lines.iter().any(|l| l.text == "trip.mp4" || l.text == "trip") && d.lines.iter().any(|l| l.size > 40.0));
        assert!(d.blocks.iter().any(|b| b.rest == 4000));
    }

    #[test]
    fn a_lens_lights_what_can_be_freed_and_nothing_else() {
        let tree = sample();
        let kinds = folder_kinds(&tree);
        let at = |name: &str| {
            let id = (0..tree.len() as NodeId).find(|&i| tree.name(i) == name).unwrap();
            tree.path_buf(id)
        };
        let parts = [light::Light::of(&tree, &[(at("trip.mp4"), 2_500_000)]), light::Light::default(), light::Light::default()];
        let look = look();
        let color_at = |lens, name: &str, share: f32| {
            let d = draw(&tree, &kinds, tree.root(), 1200, 700, 1.0, &look, None, Lit { lens, parts: &parts, found: None });
            let b = d.blocks.iter().find(|b| b.rest == 0 && tree.name(b.node) == name).unwrap().rect;
            let image = paint(&motion::shown(&d), 1200, 700, 1.0, &look, false);
            let p = image.as_slice()[(b.y + b.h * share) as usize * 1200 + (b.x + b.w / 2.0) as usize];
            ([p.r, p.g, p.b], d.lines)
        };
        assert_eq!(color_at(Lens::Shrink, "trip.mp4", 0.75).0, look.free);
        let (top, lines) = color_at(Lens::Shrink, "trip.mp4", 0.25);
        assert_eq!(top, look.free_dull);
        assert!(lines.iter().any(|l| l.text.contains(" of ")), "says how much of it goes");
        assert_eq!(color_at(Lens::Shrink, "game.pak", 0.5).0, look.unlit);
        assert_eq!(color_at(Lens::Builds, "trip.mp4", 0.75).0, look.unlit);
        let video = look.kinds[Bucket::Video as usize];
        assert_eq!(color_at(Lens::None, "trip.mp4", 0.5).0, video);
        assert_eq!(color_at(Lens::Kind(Bucket::Video), "trip.mp4", 0.5).0, video);
        assert_eq!(color_at(Lens::Kind(Bucket::Video), "game.pak", 0.5).0, look.unlit);
    }

    /// A drive with a million files; run with `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "measures time"]
    fn a_very_large_scan_draws_quickly() {
        let mut v = vec![entry("C:\\", NO_PARENT, 0, true)];
        for d in 0..2000u32 {
            v.push(entry(&format!("folder {d}"), if d < 40 { 0 } else { d / 7 + 1 }, 0, true));
        }
        for f in 0..1_000_000u32 {
            v.push(entry(&format!("file {f}.dat"), f % 2000 + 1, u64::from(f % 4099) * 4096 + 1, false));
        }
        let tree = Tree::build(v, 0);
        let kinds = folder_kinds(&tree);
        for (w, h) in [(1440, 760), (3840, 2000)] {
            let t = std::time::Instant::now();
            let mut n = (0, 0);
            for _ in 0..10 {
                let d = draw(&tree, &kinds, tree.root(), w, h, 1.0, &look(), None, dark());
                paint(&motion::shown(&d), w, h, 1.0, &look(), false);
                n = (d.blocks.len(), d.lines.len());
            }
            println!("{w}x{h}: {:.1} ms, {} blocks, {} lines", t.elapsed().as_secs_f64() * 100.0, n.0, n.1);
        }
    }

    #[test]
    fn text_is_readable_on_every_age_shaded_or_not() {
        use crate::settings::palette::PALETTES;
        use crate::settings::{Appearance, Settings, TreemapColor, TreemapStyle};
        const DAY: i64 = 86_400;
        let now = 1_800_000_000;
        for p in PALETTES {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for style in [TreemapStyle::Cushion, TreemapStyle::Flat] {
                    let s = Settings { palette: p.id.into(), appearance, treemap_style: style, treemap_color: TreemapColor::Age, ..Settings::default() };
                    let look = Look::with(&s, now);
                    let darkest = if look.cushion { 218.0 / 256.0 } else { 1.0 };
                    let ages = [0, 1, 30, 200, 400, 1500, 4000].map(|d| look.aged(now - d * DAY, now));
                    for c in ages.into_iter().chain([look.aged(0, now)]).chain(look.kinds) {
                        let c = c.map(|v| (f32::from(v) * darkest) as u8);
                        assert!(contrast(c, look.ink) >= 4.0, "{} {appearance:?} {style:?} {c:?} {}", p.id, contrast(c, look.ink));
                    }
                    assert!(contrast(ages[0], look.ink) > contrast(ages[6], look.ink), "{}: old is dimmer", p.id);
                }
            }
        }
    }

    #[test]
    fn age_shading_and_outlines_change_the_picture() {
        use crate::settings::{Settings, TreemapColor, TreemapStyle};
        let tree = sample();
        let kinds = folder_kinds(&tree);
        let flat = Settings { treemap_style: TreemapStyle::Flat, ..Settings::default() };
        let show = |s: &Settings| {
            let look = Look::with(s, 1_800_000_000);
            let d = draw(&tree, &kinds, tree.root(), 900, 600, 1.0, &look, None, dark());
            paint(&motion::shown(&d), 900, 600, 1.0, &look, false).as_bytes().to_vec()
        };
        let base = show(&flat);
        assert!(base == show(&flat));
        assert!(base != show(&Settings { treemap_style: TreemapStyle::Cushion, ..flat.clone() }));
        assert!(base != show(&Settings { treemap_color: TreemapColor::Age, ..flat.clone() }));
        assert!(base != show(&Settings { treemap_frames: false, ..flat.clone() }));
    }

    #[test]
    fn a_search_lights_only_what_it_found() {
        let tree = sample();
        let kinds = folder_kinds(&tree);
        let trip = (0..tree.len() as NodeId).find(|&id| tree.name(id).starts_with("trip")).unwrap();
        let found = light::Light::whole(&tree, &[trip]);
        let lit = Lit { found: Some(&found), ..dark() };
        let d = draw(&tree, &kinds, tree.root(), 1200, 700, 1.0, &look(), None, lit);
        for (b, c) in d.blocks.iter().zip(&d.coats).filter(|(b, _)| b.head.is_none()) {
            let has = b.rest == 0 && (b.node == trip || tree.ancestors(trip).any(|a| a == b.node));
            assert_eq!(c.color != look().unlit, has, "{}", block_name(&tree, b));
        }
    }

    #[test]
    fn a_second_drive_opens_without_its_hidden_items() {
        // The larger drive pushes the first folder of C: past the number of folders: this once crashed.
        let mut d = vec![entry("D:\\", NO_PARENT, 0, true)];
        d.extend((0..25).map(|i| entry(&format!("d_{i}.bin"), 0, 1000, false)));
        let c = Tree::build(
            vec![
                entry("C:\\", NO_PARENT, 0, true),
                entry("Alpha", 0, 0, true),
                entry("Beta", 0, 0, true),
                entry_hidden("HiddenRoot", 0, 0, true, true),
                entry_hidden("pagefile.sys", 0, 5000, false, true),
                entry("a.txt", 1, 200, false),
                entry("b.txt", 2, 200, false),
                entry("NestedVis", 3, 0, true),
                entry("nested.dat", 7, 300, false),
                entry("DeepVis", 1, 0, true),
                entry("deep.bin", 9, 200, false),
            ],
            0,
        );
        let tree = Tree::combine("C:\\; D:\\", vec![c, Tree::build(d, 0)]);
        let find = |name: &str| (0..tree.len() as NodeId).find(|&i| tree.name(i) == name).unwrap();
        let c_root = tree.children(tree.root()).find(|&c| tree.name(c) == "C:\\").unwrap();
        assert!(tree.children(c_root).start as usize >= tree.dir_count());
        let vis = lostbyte_core::treemap::visible_sizes(&tree, tree.root());
        let kinds = folder_kinds(&tree);
        let show = |focus| draw(&tree, &kinds, focus, 600, 300, 1.0, &look(), Some(&vis), dark()).blocks;
        assert!(!show(tree.root()).is_empty());
        let blocks = show(c_root);
        assert!(!blocks.iter().any(|b| ["HiddenRoot", "pagefile.sys"].contains(&tree.name(b.node).as_ref())));
        let area = |name: &str| blocks.iter().find(|b| b.node == find(name)).map(|b| b.rect.w * b.rect.h).unwrap();
        let ratio = area("Alpha") / area("Beta");
        assert!((ratio - 2.0).abs() < 0.2, "Alpha shows twice as much as Beta: {ratio}");
        assert!(show(find("DeepVis")).iter().any(|b| b.node == find("deep.bin")));
        assert!(show(find("NestedVis")).iter().any(|b| b.node == find("nested.dat")));
    }

    /// The last moving picture and the one at rest are the same, so nothing jumps when a motion ends.
    #[test]
    fn a_moving_block_is_drawn_between_the_pixels() {
        let show = |x: f32, moving| {
            let rect = Rect { x, y: 100.0, w: 200.0, h: 250.0 };
            let coat = Coat { color: [200, 100, 50], lit: 0.4, corner: 1.0 };
            paint(&[Shown { key: 1, rect, frame: false, coat }], 640, 480, 1.0, &look(), moving)
        };
        assert!(show(50.0, true).as_bytes() == show(50.0, false).as_bytes());
        let red = |image: SharedPixelBuffer<Rgb8Pixel>, x: usize| image.as_slice()[200 * 640 + x].r;
        let (ground, half, full) = (red(show(50.0, true), 49), red(show(50.5, true), 50), red(show(50.0, true), 50));
        assert_eq!(full, 200);
        assert!(half.abs_diff(((u16::from(ground) + 200) / 2) as u8) <= 1, "{ground} {half} {full}");
        // Far outside, and larger than the picture.
        for x in [-5000.0, -100.0, 639.5, 9000.0] {
            show(x, true);
        }
    }
}
