//! The map: a folder drawn as nested frames whose names are as loud as the folders are big.
//! This module paints the blocks and says where the names go; the window sets the names.

pub mod labels;

use lostbyte_core::format;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{Nest, Nested, Rect, layout_nested};
use slint::{Rgba8Pixel, SharedPixelBuffer};

use crate::filetype::{Bucket, bucket_for_name};

/// What the map is drawn with. Colors are RGB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub ground: [u8; 3],
    /// Frames, by depth; deeper ones use the last.
    pub shells: [[u8; 3]; 4],
    pub kinds: [[u8; 3]; crate::filetype::BUCKETS],
}

impl Default for Look {
    fn default() -> Self {
        Look {
            ground: [0x0a, 0x25, 0x30],
            shells: [[0x12, 0x38, 0x45], [0x1a, 0x47, 0x55], [0x23, 0x56, 0x66], [0x28, 0x5d, 0x6d]],
            // In the order of `Bucket::ALL`.
            kinds: [
                [0xf7, 0x91, 0x79],
                [0x93, 0xd6, 0xa3],
                [0xf3, 0xac, 0xd2],
                [0xdf, 0xb4, 0x8c],
                [0xe6, 0xe4, 0xdc],
                [0xba, 0xaa, 0xf4],
                [0x5f, 0xca, 0xc5],
                [0x8e, 0xc6, 0xef],
                [0xa3, 0xb4, 0xbf],
                [0x8f, 0xa9, 0xa5],
            ],
        }
    }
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
    /// On a frame's name strip, not on a colored block.
    pub on_shell: bool,
}

pub struct Drawn {
    pub image: SharedPixelBuffer<Rgba8Pixel>,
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

/// Draws `focus` into `w` by `h` physical pixels; `scale` is physical pixels per logical one.
/// `kinds` comes from [`crate::filetype::folder_kinds`], `vis` as in `layout_nested`.
#[allow(clippy::too_many_arguments)]
pub fn draw(tree: &Tree, kinds: &[u8], focus: NodeId, w: u32, h: u32, scale: f32, look: &Look, vis: Option<&[u64]>) -> Drawn {
    let (w, h) = (w.max(1), h.max(1));
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let blocks = layout_nested(tree, focus, Rect { x: 0.0, y: 0.0, w: w as f32, h: h as f32 }, &nest(scale), vis);
    let g = look.ground;
    image.make_mut_slice().fill(Rgba8Pixel { r: g[0], g: g[1], b: g[2], a: 255 });
    let mut lines = Vec::new();
    for b in &blocks {
        let color = match b.head {
            Some(_) => look.shells[usize::from(b.depth).min(look.shells.len() - 1)],
            None => look.kinds[kind_of(tree, kinds, b.node) as usize],
        };
        fill_block(image.make_mut_slice(), w as usize, h as usize, &b.rect, 3.0 * scale, color);
        write_name(tree, b, scale, &mut lines);
    }
    Drawn { image, blocks, lines }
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

fn write_name(tree: &Tree, b: &Nested, scale: f32, out: &mut Vec<Line>) {
    let (x, y, w, h) = (b.rect.x / scale, b.rect.y / scale, b.rect.w / scale, b.rect.h / scale);
    if w < 44.0 || h < 16.0 {
        return;
    }
    let size = format::bytes(b.size);
    if let Some(head) = b.head {
        let head = head / scale;
        let (font, pad) = if b.depth == 0 { (16.0, 9.0) } else { (13.0, 7.0) };
        let room = w - 2.0 * pad;
        let size_w = labels::width(&size, labels::TEXT) * font;
        let name = block_name(tree, b);
        let with_size = room - size_w - 8.0 >= 40.0;
        let name_w = (labels::width(&name, labels::TEXT) * font).min(if with_size { room - size_w - 8.0 } else { room });
        let y = y + (head - font * 1.3) / 2.0;
        out.push(Line { x: x + pad, y, w: name_w, text: name, size: font, face: labels::TEXT, weight: 700, on_shell: true });
        if with_size {
            out.push(Line { x: x + pad + name_w + 8.0, y, w: size_w, text: size, size: font, face: labels::TEXT, weight: 400, on_shell: true });
        }
        return;
    }
    let name = block_name(tree, b);
    let Some(fit) = labels::fit(&name, &size, w, h) else { return };
    let mut top = y + fit.pad;
    let inner = w - 2.0 * fit.pad;
    let weight = if fit.face == labels::TEXT && fit.size < 15.0 { 640 } else { 800 };
    for text in fit.lines {
        out.push(Line { x: x + fit.pad, y: top, w: inner, text, size: fit.size, face: fit.face, weight, on_shell: false });
        top += fit.size * labels::LINE;
    }
    if let Some(s) = fit.sub {
        out.push(Line { x: x + fit.pad, y: top, w: inner, text: size, size: s, face: labels::TEXT, weight: if s < 15.0 { 420 } else { 340 }, on_shell: false });
    }
}

/// Fills a rectangle with rounded corners, on whole pixels.
fn fill_block(px: &mut [Rgba8Pixel], w: usize, h: usize, r: &Rect, radius: f32, c: [u8; 3]) {
    let at = |v: f32, max: usize| (v.round().max(0.0) as usize).min(max);
    let (x0, y0) = (at(r.x, w), at(r.y, h));
    let (x1, y1) = (at(r.x + r.w, w).max(x0), at(r.y + r.h, h).max(y0));
    let radius = radius.min((x1 - x0) as f32 / 2.0).min((y1 - y0) as f32 / 2.0);
    let corner = radius.ceil() as usize;
    for y in y0..y1 {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filetype::folder_kinds;
    use crate::rows::tests::entry as entry_hidden;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};

    fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool) -> RawEntry {
        entry_hidden(name, parent, size, is_dir, false)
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
                let d = draw(&tree, &kinds, tree.root(), w, h, scale, &Look::default(), None);
                assert_eq!((d.image.width(), d.image.height()), (w, h));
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
        let d = draw(&tree, &folder_kinds(&tree), tree.root(), 1200, 700, 1.0, &Look::default(), None);
        assert!(d.lines.iter().any(|l| l.text == "Steam › common" && l.on_shell));
        assert!(d.lines.iter().any(|l| l.text == "trip.mp4" || l.text == "trip") && d.lines.iter().any(|l| l.size > 40.0));
        assert!(d.blocks.iter().any(|b| b.rest == 4000));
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
                let d = draw(&tree, &kinds, tree.root(), w, h, 1.0, &Look::default(), None);
                n = (d.blocks.len(), d.lines.len());
            }
            println!("{w}x{h}: {:.1} ms, {} blocks, {} lines", t.elapsed().as_secs_f64() * 100.0, n.0, n.1);
        }
    }
}
