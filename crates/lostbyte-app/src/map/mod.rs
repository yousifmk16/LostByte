//! The map: a folder drawn as nested frames whose names are as loud as the folders are big.
//! This module paints the blocks and says where the names go; the window sets the names.

pub mod labels;
pub mod light;
pub mod moves;
pub mod view;

use std::collections::HashSet;

use lostbyte_core::format;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{Nest, Nested, Rect, layout_nested};
use slint::{Rgba8Pixel, SharedPixelBuffer};

use crate::filetype::{Bucket, bucket_for_name};
use light::Lens;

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
    /// Marks a block of which a good part can be freed.
    corner: bool,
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
    pub lines: Vec<Line>,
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
    let mut coats = Vec::with_capacity(blocks.len());
    for b in &blocks {
        if b.head.is_some() {
            coats.push(Coat { color: look.shells[usize::from(b.depth).min(look.shells.len() - 1)], lit: 0.0, corner: false });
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
            Some(0) => Coat { color: look.unlit, lit: 0.0, corner: false },
            Some(f) => Coat { color: look.free_dull, lit: (f as f64 / b.size.max(1) as f64).min(1.0) as f32, corner: false },
            None => {
                let some = (0..3).map(free).fold(0, u64::saturating_add);
                let corner = lit.lens == Lens::None && b.rect.w.min(b.rect.h) >= 30.0 * scale && some as f64 >= b.size as f64 * CORNER_SHARE && some > 0;
                let color = match (look.age_at, lit.lens) {
                    (Some(now), Lens::None) => look.aged(tree.node(b.node).modified, now),
                    _ => look.kinds[kind as usize],
                };
                Coat { color, lit: 0.0, corner }
            }
        };
        coats.push(coat);
        let on = if part == Some(0) { On::Unlit } else { On::Block };
        // Says how much of it goes when a part stays.
        let of = part.filter(|&f| f > 0 && coat.lit < 0.98);
        write_name(tree, b, scale, on, of, &mut lines);
    }
    Drawn { coats, blocks, lines }
}

/// Paints the blocks. `rise` goes from 0 to 1 while the light comes up.
pub fn paint(blocks: &[Nested], coats: &[Coat], w: u32, h: u32, scale: f32, look: &Look, rise: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (w.max(1), h.max(1));
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let g = look.ground;
    let px = image.make_mut_slice();
    px.fill(Rgba8Pixel { r: g[0], g: g[1], b: g[2], a: 255 });
    let (pw, ph) = (w as usize, h as usize);
    for (b, c) in blocks.iter().zip(coats) {
        let radius = 3.0 * scale;
        fill_block(px, pw, ph, &b.rect, radius, c.color, b.rect.y);
        if c.lit > 0.0 && rise > 0.0 {
            fill_block(px, pw, ph, &b.rect, radius, look.free, b.rect.y + b.rect.h * (1.0 - c.lit * rise));
        }
        if look.cushion && b.head.is_none() && c.color != look.unlit {
            shade_block(px, pw, ph, &b.rect);
        }
        if c.corner {
            fill_corner(px, pw, ph, &b.rect, radius, 14.0 * scale, look.free);
        }
    }
    image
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

/// Fills a rectangle with rounded corners, on whole pixels, from `from` down.
fn fill_block(px: &mut [Rgba8Pixel], w: usize, h: usize, r: &Rect, radius: f32, c: [u8; 3], from: f32) {
    let at = |v: f32, max: usize| (v.round().max(0.0) as usize).min(max);
    let (x0, y0) = (at(r.x, w), at(r.y, h));
    let (x1, y1) = (at(r.x + r.w, w).max(x0), at(r.y + r.h, h).max(y0));
    let radius = radius.min((x1 - x0) as f32 / 2.0).min((y1 - y0) as f32 / 2.0);
    let corner = radius.ceil() as usize;
    for y in y0.max(at(from, h))..y1 {
        let row = &mut px[y * w..][x0..x1];
        let edge = (y - y0).min(y1 - 1 - y);
        let solid = Rgba8Pixel { r: c[0], g: c[1], b: c[2], a: 255 };
        if edge >= corner {
            row.fill(solid);
            continue;
        }
        let n = row.len();
        if n > 2 * corner {
            row[corner..n - corner].fill(solid);
        }
        let dy = radius - (edge as f32 + 0.5);
        for i in 0..corner.min(n) {
            let dx = radius - (i as f32 + 0.5);
            let cover = if dx <= 0.0 || dy <= 0.0 { 1.0 } else { (radius + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0) };
            for p in [i, n - 1 - i] {
                let old = row[p];
                let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * cover).round() as u8;
                row[p] = Rgba8Pixel { r: mix(old.r, c[0]), g: mix(old.g, c[1]), b: mix(old.b, c[2]), a: 255 };
            }
        }
    }
}

/// Shades a block from the upper left to the lower right. Kept slight: names stand on it.
fn shade_block(px: &mut [Rgba8Pixel], w: usize, h: usize, r: &Rect) {
    let at = |v: f32, max: usize| (v.round().max(0.0) as usize).min(max);
    let (x0, y0) = (at(r.x, w), at(r.y, h));
    let (x1, y1) = (at(r.x + r.w, w).max(x0), at(r.y + r.h, h).max(y0));
    let (bw, bh) = ((x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32);
    for y in y0..y1 {
        let down = (y - y0) as u32 * 6144 / bh;
        for (i, p) in px[y * w..][x0..x1].iter_mut().enumerate() {
            // 65536 is the color itself; 1.04 to 0.85 of it from corner to corner.
            let f = 68_096 - down - i as u32 * 6144 / bw;
            let s = |v: u8| ((u32::from(v) * f + 32_768) >> 16).min(255) as u8;
            *p = Rgba8Pixel { r: s(p.r), g: s(p.g), b: s(p.b), a: 255 };
        }
    }
}

/// Fills the lower right corner of a block, `side` along both edges.
fn fill_corner(px: &mut [Rgba8Pixel], w: usize, h: usize, r: &Rect, radius: f32, side: f32, c: [u8; 3]) {
    let at = |v: f32, max: usize| (v.round().max(0.0) as usize).min(max);
    let (x1, y1) = (at(r.x + r.w, w), at(r.y + r.h, h));
    let n = (side.round() as usize).min(x1).min(y1);
    for up in 0..n {
        for left in 0..n - up {
            let (dx, dy) = (radius - (left as f32 + 0.5), radius - (up as f32 + 0.5));
            if dx > 0.0 && dy > 0.0 && dx.hypot(dy) > radius {
                continue;
            }
            px[(y1 - 1 - up) * w + x1 - 1 - left] = Rgba8Pixel { r: c[0], g: c[1], b: c[2], a: 255 };
        }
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
                let image = paint(&d.blocks, &d.coats, w, h, scale, &look(), 0.5);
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
            let image = paint(&d.blocks, &d.coats, 1200, 700, 1.0, &look, 1.0);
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
                paint(&d.blocks, &d.coats, w, h, 1.0, &look(), 1.0);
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
            paint(&d.blocks, &d.coats, 900, 600, 1.0, &look, 1.0).as_bytes().to_vec()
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
}
