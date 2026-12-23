//! Draws the treemap of one folder into an RGBA pixel buffer with tiny-skia.
//! Layout comes from `lostbyte_core::treemap::layout`; this module only paints it.

use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{self, Block};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use tiny_skia::{
    Color, Paint, PathBuilder, PixmapMut, Rect, Shader, Transform,
};

use crate::filetype::{FOLDER_RGB, age_rgb, file_rgb, folder_rgb, shade};

pub const MIN_SIDE: f32 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    pub cushion: bool,
    pub frames: bool,
    pub by_age: bool,
    pub background: [u8; 3],
    pub now: i64,
    pub show_hidden: bool,
    /// Height in pixels of the name strip on first-level folder frames (0 = no strips).
    /// Only used with `frames`.
    pub header: f32,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            cushion: true,
            frames: true,
            by_age: false,
            background: [30, 30, 30],
            now: 0,
            show_hidden: true,
            header: 0.0,
        }
    }
}

#[cfg(test)]
pub fn block_rgb(tree: &Tree, kinds: &[u8], id: NodeId) -> [u8; 3] {
    block_rgb_styled(tree, kinds, id, &Style::default())
}

/// Base color of a block. By type: the file's type color (unknown extensions get their
/// own muted hue), and for a folder too small to open the color of what fills it
/// (`kinds` comes from [`crate::filetype::folder_kinds`]). By age: the age ramp for
/// files and a neutral slate for closed folders.
pub fn block_rgb_styled(tree: &Tree, kinds: &[u8], id: NodeId, style: &Style) -> [u8; 3] {
    let node = tree.node(id);
    match (node.is_dir, style.by_age) {
        (true, true) => FOLDER_RGB,
        (true, false) => folder_rgb(tree, kinds, id),
        (false, true) => age_rgb(node.modified, style.now),
        (false, false) => file_rgb(tree.name(id).as_ref()),
    }
}

#[cfg(test)]
pub fn draw(pm: &mut PixmapMut, tree: &Tree, kinds: &[u8], focus: NodeId) -> Vec<Block> {
    draw_styled(pm, tree, kinds, focus, &Style::default())
}

#[cfg(test)]
pub fn draw_styled(
    pm: &mut PixmapMut,
    tree: &Tree,
    kinds: &[u8],
    focus: NodeId,
    style: &Style,
) -> Vec<Block> {
    draw_framed(pm, tree, kinds, focus, style).0
}

/// Lays out `focus` like `treemap::layout_shown`, but gives each first-level folder that is
/// big enough a frame with a name strip of `header` pixels on top; its contents go below the
/// strip. Returns the blocks and the indexes of the framed ones.
#[cfg(test)]
pub fn layout_framed(
    tree: &Tree,
    focus: NodeId,
    bounds: treemap::Rect,
    header: f32,
    show_hidden: bool,
) -> (Vec<Block>, Vec<usize>) {
    layout_framed_with_vis(tree, focus, bounds, header, show_hidden, None)
}

pub fn layout_framed_with_vis(
    tree: &Tree,
    focus: NodeId,
    bounds: treemap::Rect,
    header: f32,
    show_hidden: bool,
    vis: Option<&[u64]>,
) -> (Vec<Block>, Vec<usize>) {
    if tree.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let node = tree.node(focus);
    let owned_vis;
    let active_vis: Option<&[u64]> = if show_hidden {
        None
    } else {
        if node.hidden {
            return (Vec::new(), Vec::new());
        }
        if let Some(v) = vis.filter(|v| v.len() == tree.dir_count() && treemap::node_visible_size(tree, v, focus) > 0) {
            Some(v)
        } else {
            owned_vis = treemap::visible_sizes(tree, focus);
            if treemap::node_visible_size(tree, &owned_vis, focus) == 0 {
                return (Vec::new(), Vec::new());
            }
            Some(&owned_vis)
        }
    };
    let size_of = |id: NodeId| active_vis.map_or_else(|| tree.node(id).size, |v| treemap::node_visible_size(tree, v, id));
    let mut children: Vec<NodeId> = tree
        .shown_children(focus, show_hidden)
        .filter(|&c| size_of(c) > 0)
        .collect();
    if active_vis.is_some() {
        children.sort_unstable_by_key(|&c| std::cmp::Reverse(size_of(c)));
    }
    let focus_size = size_of(focus);
    if header <= 0.0 || !node.is_dir || children.is_empty() || focus_size == 0 {
        return (treemap::layout_with_visible(tree, focus, bounds, MIN_SIDE, active_vis), Vec::new());
    }
    let mut blocks = vec![Block { rect: bounds, node: focus, depth: 0, leaf: false }];
    let mut framed = Vec::new();
    let total = focus_size as f64;
    let area = bounds.w as f64 * bounds.h as f64;
    let areas: Vec<f64> = children.iter().map(|&c| size_of(c) as f64 / total * area).collect();
    let pad = (header * 0.15).max(2.0).round();
    let deeper = |b: Block| Block { depth: b.depth + 1, ..b };
    for (rect, idx) in treemap::squarify(&areas, bounds) {
        if rect.w < 0.5 || rect.h < 0.5 {
            continue;
        }
        let c = children[idx];
        let big = tree.node(c).is_dir && rect.w >= header * 6.0 && rect.h >= header * 2.5;
        if big {
            let inner = treemap::Rect {
                x: rect.x + pad,
                y: rect.y + header,
                w: rect.w - 2.0 * pad,
                h: rect.h - header - pad,
            };
            let sub = treemap::layout_with_visible(tree, c, inner, MIN_SIDE, active_vis);
            if sub.len() > 1 {
                framed.push(blocks.len());
                blocks.push(Block { rect, node: c, depth: 1, leaf: false });
                blocks.extend(sub.into_iter().skip(1).map(deeper));
                continue;
            }
        }
        blocks.extend(treemap::layout_with_visible(tree, c, rect, MIN_SIDE, active_vis).into_iter().map(deeper));
    }
    (blocks, framed)
}

/// Paints the treemap of `focus`; returns the blocks and the indexes of the framed
/// first-level folders (see [`layout_framed`]).
#[cfg(test)]
pub fn draw_framed(
    pm: &mut PixmapMut,
    tree: &Tree,
    kinds: &[u8],
    focus: NodeId,
    style: &Style,
) -> (Vec<Block>, Vec<usize>) {
    draw_framed_with_vis(pm, tree, kinds, focus, style, None)
}

pub fn draw_framed_with_vis(
    pm: &mut PixmapMut,
    tree: &Tree,
    kinds: &[u8],
    focus: NodeId,
    style: &Style,
    vis: Option<&[u64]>,
) -> (Vec<Block>, Vec<usize>) {
    let width = pm.width() as usize;
    let height = pm.height() as usize;
    let bg = [style.background[0], style.background[1], style.background[2], 255];
    for px in pm.data_mut().as_chunks_mut::<4>().0 {
        *px = bg;
    }
    if tree.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let bounds = treemap::Rect {
        x: 0.0,
        y: 0.0,
        w: width as f32,
        h: height as f32,
    };
    let header = if style.frames { style.header } else { 0.0 };
    let (blocks, framed) = layout_framed_with_vis(tree, focus, bounds, header, style.show_hidden, vis);

    // Frames first: the strip with the name on top, a thin edge around the contents.
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    for &i in &framed {
        let b = &blocks[i];
        let base = block_rgb_styled(tree, kinds, b.node, style);
        paint.shader = Shader::SolidColor(rgb(shade(base, 0.34)));
        let r = (
            b.rect.x.round() + 1.0,
            b.rect.y.round() + 1.0,
            (b.rect.x + b.rect.w).round() - 1.0,
            (b.rect.y + b.rect.h).round() - 1.0,
        );
        let radius = (header * 0.2).clamp(2.0, 6.0);
        if let Some(path) = rounded_rect(r.0, r.1, r.2, r.3, radius) {
            pm.fill_path(&path, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
        }
    }

    let pixels = pm.data_mut();
    let stride = width * 4;
    let mut lut = [[0u8; 4]; 256];
    for b in blocks.iter().filter(|b| b.leaf) {
        let x0 = (b.rect.x.round() as i32).clamp(0, width as i32) as usize;
        let y0 = (b.rect.y.round() as i32).clamp(0, height as i32) as usize;
        let x1 = ((b.rect.x + b.rect.w).round() as i32).clamp(0, width as i32) as usize;
        let y1 = ((b.rect.y + b.rect.h).round() as i32).clamp(0, height as i32) as usize;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let base = block_rgb_styled(tree, kinds, b.node, style);
        let edge_rgb = shade(base, 0.45);
        let edge = [edge_rgb[0], edge_rgb[1], edge_rgb[2], 255];

        // Top 1px edge and left 1px edge.
        let top_row = &mut pixels[y0 * stride + x0 * 4..y0 * stride + x1 * 4];
        for px in top_row.as_chunks_mut::<4>().0 {
            *px = edge;
        }
        for y in (y0 + 1)..y1 {
            let off = y * stride + x0 * 4;
            pixels[off..off + 4].copy_from_slice(&edge);
        }

        let ix0 = x0 + 1;
        let iy0 = y0 + 1;
        if ix0 >= x1 || iy0 >= y1 {
            continue;
        }
        let iw = x1 - ix0;
        let ih = y1 - iy0;
        if style.cushion && iw >= 4 && ih >= 4 {
            fill_cushion_lut(&mut lut, base);
            let denom = (iw * iw + ih * ih) as f32;
            let step_x = (iw as f32 / denom) * 255.0;
            let step_y = (ih as f32 / denom) * 255.0;
            let dx_fp = (step_x * 65536.0) as i32;
            let dy_fp = (step_y * 65536.0) as i32;
            let mut row_fp = (0.5 * (step_x + step_y) * 65536.0) as i32;
            for y in iy0..y1 {
                let row = &mut pixels[y * stride + ix0 * 4..y * stride + x1 * 4];
                let mut t_fp = row_fp;
                for px in row.as_chunks_mut::<4>().0 {
                    let idx = (t_fp >> 16).clamp(0, 255) as usize;
                    *px = lut[idx];
                    t_fp += dx_fp;
                }
                row_fp += dy_fp;
            }
        } else {
            let fill = [base[0], base[1], base[2], 255];
            for y in iy0..y1 {
                let row = &mut pixels[y * stride + ix0 * 4..y * stride + x1 * 4];
                for px in row.as_chunks_mut::<4>().0 {
                    *px = fill;
                }
            }
        }
    }

    if !style.frames {
        return (blocks, framed);
    }
    let mut is_framed = vec![false; blocks.len()];
    for &i in &framed {
        is_framed[i] = true;
    }
    for (i, b) in blocks.iter().enumerate() {
        if b.leaf || b.depth < 1 || b.rect.w < 6.0 || b.rect.h < 6.0 || is_framed[i] {
            continue;
        }
        let bw = if b.depth == 1 { 2usize } else { 1usize };
        let x0 = (b.rect.x.round() as i32).clamp(0, width as i32) as usize;
        let y0 = (b.rect.y.round() as i32).clamp(0, height as i32) as usize;
        let x1 = ((b.rect.x + b.rect.w).round() as i32).clamp(0, width as i32) as usize;
        let y1 = ((b.rect.y + b.rect.h).round() as i32).clamp(0, height as i32) as usize;
        if x1 <= x0 + bw * 2 || y1 <= y0 + bw * 2 {
            continue;
        }
        // Top and bottom borders.
        for y in (y0..y0 + bw).chain((y1 - bw)..y1) {
            let row = &mut pixels[y * stride + x0 * 4..y * stride + x1 * 4];
            darken_170(row);
        }
        // Left and right borders between top and bottom (no double-darkened corners).
        for y in (y0 + bw)..(y1 - bw) {
            let left = &mut pixels[y * stride + x0 * 4..y * stride + (x0 + bw) * 4];
            darken_170(left);
            let right = &mut pixels[y * stride + (x1 - bw) * 4..y * stride + x1 * 4];
            darken_170(right);
        }
    }
    (blocks, framed)
}

#[inline]
fn darken_170(slice: &mut [u8]) {
    for px in slice.as_chunks_mut::<4>().0 {
        px[0] = ((u32::from(px[0]) * 85 + 127) / 255) as u8;
        px[1] = ((u32::from(px[1]) * 85 + 127) / 255) as u8;
        px[2] = ((u32::from(px[2]) * 85 + 127) / 255) as u8;
    }
}

fn fill_cushion_lut(lut: &mut [[u8; 4]; 256], base: [u8; 3]) {
    let c0 = shade(base, 1.35);
    let c2 = shade(base, 0.62);
    const MID: usize = 115; // 0.45 * 255
    for (i, slot) in lut.iter_mut().enumerate() {
        let (a, b, num, den) = if i <= MID {
            (c0, base, i as i32, MID as i32)
        } else {
            (base, c2, (i - MID) as i32, (255 - MID) as i32)
        };
        slot[0] = (i32::from(a[0]) + ((i32::from(b[0]) - i32::from(a[0])) * num + den / 2) / den) as u8;
        slot[1] = (i32::from(a[1]) + ((i32::from(b[1]) - i32::from(a[1])) * num + den / 2) / den) as u8;
        slot[2] = (i32::from(a[2]) + ((i32::from(b[2]) - i32::from(a[2])) * num + den / 2) / den) as u8;
        slot[3] = 255;
    }
}

fn rounded_rect(l: f32, t: f32, r: f32, b: f32, radius: f32) -> Option<tiny_skia::Path> {
    if r - l < 2.0 * radius || b - t < 2.0 * radius {
        return Rect::from_ltrb(l, t, r, b).map(PathBuilder::from_rect);
    }
    let k = radius * 0.4477;
    let mut p = PathBuilder::new();
    p.move_to(l + radius, t);
    p.line_to(r - radius, t);
    p.cubic_to(r - k, t, r, t + k, r, t + radius);
    p.line_to(r, b - radius);
    p.cubic_to(r, b - k, r - k, b, r - radius, b);
    p.line_to(l + radius, b);
    p.cubic_to(l + k, b, l, b - k, l, b - radius);
    p.line_to(l, t + radius);
    p.cubic_to(l, t + k, l + k, t, l + radius, t);
    p.close();
    p.finish()
}

#[cfg(test)]
pub fn render(
    tree: &Tree,
    kinds: &[u8],
    focus: NodeId,
    width: u32,
    height: u32,
    style: &Style,
) -> (SharedPixelBuffer<Rgba8Pixel>, Vec<Block>, Vec<usize>) {
    render_with_vis(tree, kinds, focus, width, height, style, None)
}

pub fn render_with_vis(
    tree: &Tree,
    kinds: &[u8],
    focus: NodeId,
    width: u32,
    height: u32,
    style: &Style,
    vis: Option<&[u64]>,
) -> (SharedPixelBuffer<Rgba8Pixel>, Vec<Block>, Vec<usize>) {
    let (width, height) = (width.max(1), height.max(1));
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let (blocks, framed) = match PixmapMut::from_bytes(buffer.make_mut_bytes(), width, height) {
        Some(mut pm) => draw_framed_with_vis(&mut pm, tree, kinds, focus, style, vis),
        None => (Vec::new(), Vec::new()),
    };
    (buffer, blocks, framed)
}

pub fn child_of_focus(tree: &Tree, focus: NodeId, id: NodeId) -> Option<NodeId> {
    if id == focus {
        return None;
    }
    let mut cur = id;
    for anc in tree.ancestors(id) {
        if anc == focus {
            return Some(cur);
        }
        cur = anc;
    }
    None
}

fn rgb(c: [u8; 3]) -> Color {
    Color::from_rgba8(c[0], c[1], c[2], 255)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};
    use tiny_skia::Pixmap;

    /// A small but varied folder: videos, photos, music, archives, code, and a deep folder
    /// with many small files.
    fn demo_tree() -> Tree {
        let mut v = vec![RawEntry {
            name: "D:\\".into(),
            parent: NO_PARENT,
            size: 0,
            is_dir: true,
            hidden: false,
            modified: 0,
        }];
        let dir = |v: &mut Vec<RawEntry>, name: &str, parent: u32| {
            v.push(RawEntry {
                name: name.into(),
                parent,
                size: 0,
                is_dir: true,
                hidden: false,
                modified: 0,
            });
            (v.len() - 1) as u32
        };
        let file = |v: &mut Vec<RawEntry>, name: String, parent: u32, size: u64| {
            v.push(RawEntry {
                name: name.into(),
                parent,
                size,
                is_dir: false,
                hidden: false,
                modified: 0,
            });
        };
        let videos = dir(&mut v, "Videos", 0);
        for i in 0..6u64 {
            file(
                &mut v,
                format!("clip{i}.mp4"),
                videos,
                (900 - i * 120) << 20,
            );
        }
        let photos = dir(&mut v, "Photos", 0);
        for y in 0..4 {
            let year = dir(&mut v, &format!("20{}", 20 + y), photos);
            for i in 0..120u64 {
                file(&mut v, format!("IMG_{i}.jpg"), year, (2 + i % 9) << 20);
            }
        }
        let music = dir(&mut v, "Music", 0);
        for i in 0..40u64 {
            file(&mut v, format!("track{i}.flac"), music, (20 + i % 15) << 20);
        }
        let dl = dir(&mut v, "Downloads", 0);
        file(&mut v, "setup.exe".into(), dl, 300 << 20);
        file(&mut v, "backup.zip".into(), dl, 700 << 20);
        file(&mut v, "manual.pdf".into(), dl, 40 << 20);
        let code = dir(&mut v, "src", 0);
        for i in 0..300u64 {
            file(&mut v, format!("mod{i}.rs"), code, (40 + i * 7) << 10);
        }
        file(&mut v, "pagefile.sys".into(), 0, 1200 << 20);
        file(&mut v, "notes".into(), 0, 90 << 20);
        Tree::build(v, 0)
    }

    #[test]
    fn renders_png_with_all_blocks_inside() {
        let tree = demo_tree();
        let (w, h) = (800, 500);
        let mut pixmap = Pixmap::new(w, h).unwrap();
        let kinds = crate::filetype::folder_kinds(&tree);
        let blocks = draw(&mut pixmap.as_mut(), &tree, &kinds, tree.root());
        assert!(blocks.len() > 100, "only {} blocks", blocks.len());
        for b in &blocks {
            assert!(b.rect.x >= -0.01 && b.rect.y >= -0.01);
            assert!(
                b.rect.x + b.rect.w <= w as f32 + 0.01 && b.rect.y + b.rect.h <= h as f32 + 0.01
            );
        }
        // pagefile.sys (executable bucket) is one big block; its center
        // pixel must be close to the orange base color, not the background.
        let pf = blocks
            .iter()
            .find(|b| tree.name(b.node) == "pagefile.sys")
            .unwrap();
        let (cx, cy) = (
            (pf.rect.x + pf.rect.w / 2.0) as u32,
            (pf.rect.y + pf.rect.h / 2.0) as u32,
        );
        let px = pixmap.pixel(cx, cy).unwrap();
        assert!(px.red() > 200 && px.blue() < 120, "pixel {px:?}");

        let out = std::env::temp_dir().join("lostbyte-treemap-test.png");
        pixmap.save_png(&out).unwrap();
        eprintln!("treemap written to {}", out.display());
    }

    #[test]
    fn render_fills_slint_buffer() {
        let tree = demo_tree();
        let kinds = crate::filetype::folder_kinds(&tree);
        let (buf, blocks, _) = render(&tree, &kinds, tree.root(), 320, 200, &Style::default());
        assert_eq!((buf.width(), buf.height()), (320, 200));
        assert!(!blocks.is_empty());
        // Every pixel is opaque.
        assert!(buf.as_slice().iter().all(|p| p.a == 255));
    }

    #[test]
    fn zoom_target_is_child_of_focus() {
        let tree = demo_tree();
        let root = tree.root();
        let photos = tree
            .children(root)
            .find(|&c| tree.name(c) == "Photos")
            .unwrap();
        let year = tree.children(photos).start;
        let img = tree.children(year).start;
        assert_eq!(child_of_focus(&tree, root, img), Some(photos));
        assert_eq!(child_of_focus(&tree, photos, img), Some(year));
        assert_eq!(child_of_focus(&tree, photos, photos), None);
        assert_eq!(child_of_focus(&tree, year, photos), None);
    }

    #[test]
    fn colors_follow_buckets() {
        let tree = demo_tree();
        let root = tree.root();
        let videos = tree
            .children(root)
            .find(|&c| tree.name(c) == "Videos")
            .unwrap();
        let kinds = crate::filetype::folder_kinds(&tree);
        // A closed folder of videos is drawn in a (softened) video red, not grey.
        let folder = block_rgb(&tree, &kinds, videos);
        assert_ne!(folder, FOLDER_RGB);
        assert!(folder[0] > folder[1] && folder[0] > folder[2], "{folder:?}");
        let clip = tree.children(videos).start;
        assert_eq!(block_rgb(&tree, &kinds, clip), crate::filetype::Bucket::Video.rgb());
    }

    #[test]
    fn small_video_folder_is_painted_video_colored() {
        // A folder of videos too small to open is one leaf block in the video color.
        let mut v = vec![RawEntry {
            name: "R".into(),
            parent: NO_PARENT,
            size: 0,
            is_dir: true,
            hidden: false,
            modified: 0,
        }];
        let entry = |name: &str, parent: u32, size: u64, is_dir: bool| RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden: false,
            modified: 0,
        };
        v.push(entry("big.bin", 0, 100 << 20, false));
        v.push(entry("Clips", 0, 0, true));
        for i in 0..50 {
            v.push(entry(&format!("c{i}.mp4"), 2, 20 << 10, false));
        }
        let tree = Tree::build(v, 0);
        let kinds = crate::filetype::folder_kinds(&tree);
        let mut pixmap = Pixmap::new(200, 120).unwrap();
        let blocks = draw(&mut pixmap.as_mut(), &tree, &kinds, tree.root());
        let clips = blocks
            .iter()
            .find(|b| tree.name(b.node) == "Clips")
            .expect("Clips block");
        assert!(clips.leaf, "Clips should be too small to open");
        let rgb = block_rgb(&tree, &kinds, clips.node);
        let video = crate::filetype::Bucket::Video.rgb();
        assert_eq!(rgb, crate::filetype::mix(video, FOLDER_RGB, 0.22));
    }

    #[test]
    fn unknown_extension_is_not_other_grey() {
        let tree = Tree::build(
            vec![
                RawEntry {
                    name: "R".into(),
                    parent: NO_PARENT,
                    size: 0,
                    is_dir: true,
                    hidden: false,
                    modified: 0,
                },
                RawEntry {
                    name: "thing.xyz".into(),
                    parent: 0,
                    size: 10,
                    is_dir: false,
                    hidden: false,
                    modified: 0,
                },
            ],
            0,
        );
        let kinds = crate::filetype::folder_kinds(&tree);
        let file = tree.children(tree.root()).start;
        let rgb = block_rgb(&tree, &kinds, file);
        assert_ne!(rgb, crate::filetype::Bucket::Other.rgb());
        assert_ne!(rgb, FOLDER_RGB);
    }

    #[test]
    fn flat_style_has_uniform_blocks() {
        let tree = demo_tree();
        let style = Style {
            cushion: false,
            frames: false,
            ..Style::default()
        };
        let mut pixmap = Pixmap::new(400, 300).unwrap();
        let kinds = crate::filetype::folder_kinds(&tree);
        let blocks = draw_styled(&mut pixmap.as_mut(), &tree, &kinds, tree.root(), &style);
        let pf = blocks
            .iter()
            .find(|b| tree.name(b.node) == "pagefile.sys")
            .unwrap();
        let px = |x: f32, y: f32| pixmap.pixel(x as u32, y as u32).unwrap();
        let a = px(pf.rect.x + 4.0, pf.rect.y + 4.0);
        let b = px(pf.rect.x + pf.rect.w - 4.0, pf.rect.y + pf.rect.h - 4.0);
        assert_eq!(
            (a.red(), a.green(), a.blue()),
            (b.red(), b.green(), b.blue())
        );
    }

    #[test]
    fn age_coloring_uses_modified_time() {
        let mut tree_entries = vec![RawEntry {
            name: "R".into(),
            parent: NO_PARENT,
            size: 0,
            is_dir: true,
            hidden: false,
            modified: 0,
        }];
        let now = 2_000_000_000;
        for (name, modified) in [("new.mp4", now - 3600), ("old.mp4", now - 9 * 365 * 86_400)] {
            tree_entries.push(RawEntry {
                name: name.into(),
                parent: 0,
                size: 100,
                is_dir: false,
                hidden: false,
                modified,
            });
        }
        let tree = Tree::build(tree_entries, 0);
        let style = Style {
            by_age: true,
            now,
            ..Style::default()
        };
        let kinds = crate::filetype::folder_kinds(&tree);
        let kids = tree.children(tree.root());
        let colors: Vec<_> = kids
            .map(|k| block_rgb_styled(&tree, &kinds, k, &style))
            .collect();
        assert_ne!(colors[0], colors[1]);
        assert_ne!(colors[0], crate::filetype::Bucket::Video.rgb());
    }

    #[test]
    fn first_level_folders_get_a_name_strip() {
        let tree = demo_tree();
        let bounds = treemap::Rect { x: 0.0, y: 0.0, w: 1200.0, h: 600.0 };
        let (blocks, framed) = layout_framed(&tree, tree.root(), bounds, 20.0, true);
        assert!(!framed.is_empty());
        for &i in &framed {
            let f = blocks[i];
            assert_eq!(f.depth, 1);
            assert!(tree.node(f.node).is_dir);
            // Everything inside the folder sits below its strip.
            for b in blocks.iter().filter(|b| b.depth > 1 && child_of_focus(&tree, tree.root(), b.node) == Some(f.node)) {
                assert!(b.rect.y >= f.rect.y + 20.0 - 0.01, "{}", tree.name(b.node));
            }
        }
        // The strip belongs to the folder: a hit there finds the folder itself.
        let f = blocks[framed[0]];
        let hit = treemap::hit(&blocks, f.rect.x + f.rect.w / 2.0, f.rect.y + 5.0).unwrap();
        assert_eq!(hit.node, f.node);
        // Without a strip it is the plain layout.
        let (plain, none) = layout_framed(&tree, tree.root(), bounds, 0.0, true);
        assert!(none.is_empty());
        assert_eq!(plain.len(), treemap::layout_shown(&tree, tree.root(), bounds, MIN_SIDE, true).len());
    }

    #[test]
    fn background_follows_style() {
        let tree = Tree::build(Vec::new(), 0);
        let style = Style {
            background: [1, 2, 3],
            ..Style::default()
        };
        let (buf, blocks, _) = render(&tree, &[], 0, 8, 8, &style);
        assert!(blocks.is_empty());
        let p = buf.as_slice()[0];
        assert_eq!((p.r, p.g, p.b), (1, 2, 3));
    }

    #[test]
    fn layout_framed_reuses_visible_sizes_with_hidden_subfolders() {
        let e = |name: &str, parent, size, is_dir, hidden| RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden,
            modified: 0,
        };
        let tree = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),   // 0
                e("Users", 0, 0, true, false),          // 1
                e("AppData", 1, 0, true, true),         // 2 (hidden)
                e("cache.bin", 2, 900, false, false),   // 3 (inside hidden)
                e("doc.txt", 1, 100, false, false),     // 4 (visible)
                e("Games", 0, 0, true, false),          // 5
                e("game.pak", 5, 100, false, false),    // 6 (visible)
            ],
            0,
        );
        let bounds = treemap::Rect { x: 0.0, y: 0.0, w: 600.0, h: 200.0 };
        let vis = treemap::visible_sizes(&tree, tree.root());
        let (blocks, _) = layout_framed_with_vis(&tree, tree.root(), bounds, 20.0, false, Some(&vis));
        let users_id = (0..tree.len() as NodeId).find(|&i| tree.name(i) == "Users").unwrap();
        let games_id = (0..tree.len() as NodeId).find(|&i| tree.name(i) == "Games").unwrap();
        let users = blocks.iter().find(|b| b.node == users_id).unwrap();
        let games = blocks.iter().find(|b| b.node == games_id).unwrap();
        assert!((users.rect.w * users.rect.h - games.rect.w * games.rect.h).abs() < 2.0);
    }

    #[test]
    fn combined_two_drive_tree_zooms_into_second_drive_without_hidden() {
        let e = |name: &str, parent, size, is_dir, hidden| RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden,
            modified: 0,
        };
        // Larger D:\ drive so its node count pushes C:\'s children past tree.dir_count().
        let mut d_entries = vec![e("D:\\", NO_PARENT, 0, true, false)];
        for i in 0..25u64 {
            d_entries.push(e(&format!("d_{i}.bin"), 0, 1000, false, false));
        }
        let d_tree = Tree::build(d_entries, 0);

        // Smaller C:\ drive with hidden folder/file, visible siblings, and a visible subfolder inside a hidden folder.
        let c_tree = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),         // 0
                e("Alpha", 0, 0, true, false),                // 1
                e("Beta", 0, 0, true, false),                 // 2
                e("HiddenRoot", 0, 0, true, true),            // 3 (hidden folder)
                e("pagefile.sys", 0, 5000, false, true),      // 4 (hidden file)
                e("a.txt", 1, 200, false, false),             // 5
                e("b.txt", 2, 200, false, false),             // 6
                e("NestedVis", 3, 0, true, false),            // 7 (visible inside hidden)
                e("nested.dat", 7, 300, false, false),        // 8
                e("DeepVis", 1, 0, true, false),              // 9
                e("deep.bin", 9, 200, false, false),          // 10
            ],
            0,
        );

        let tree = Tree::combine("C:\\; D:\\", vec![c_tree, d_tree]);
        let c_root = tree.children(tree.root()).find(|&c| tree.name(c) == "C:\\").unwrap();
        let c_first_child = tree.children(c_root).start;
        assert!(
            c_first_child as usize >= tree.dir_count(),
            "expected c_first_child ({c_first_child}) >= dir_count ({}) to reproduce OOB crash",
            tree.dir_count()
        );

        let vis = treemap::visible_sizes(&tree, tree.root());
        let kinds = crate::filetype::folder_kinds(&tree);
        let bounds = treemap::Rect { x: 0.0, y: 0.0, w: 600.0, h: 300.0 };
        let style = Style {
            header: 20.0,
            show_hidden: false,
            ..Style::default()
        };

        // 1. Root with precomputed vis.
        let (root_blocks, _) = layout_framed_with_vis(&tree, tree.root(), bounds, 20.0, false, Some(&vis));
        assert!(!root_blocks.is_empty());

        // 2. Second drive (C:\) with precomputed vis AND with None.
        let (c_blocks_vis, _) = layout_framed_with_vis(&tree, c_root, bounds, 20.0, false, Some(&vis));
        let (c_blocks_none, _) = layout_framed_with_vis(&tree, c_root, bounds, 20.0, false, None);
        assert!(!c_blocks_vis.is_empty());
        assert_eq!(c_blocks_vis.len(), c_blocks_none.len());
        let (_buf, _rblocks, _) = render_with_vis(&tree, &kinds, c_root, 600, 300, &style, Some(&vis));

        // Hidden items must be excluded.
        assert!(!c_blocks_vis.iter().any(|b| tree.name(b.node) == "HiddenRoot"));
        assert!(!c_blocks_vis.iter().any(|b| tree.name(b.node) == "pagefile.sys"));

        // Visible proportions: Alpha (a.txt 200 + DeepVis 200 = 400) vs Beta (b.txt 200) -> 2:1 area ratio.
        let alpha = c_blocks_vis.iter().find(|b| tree.name(b.node) == "Alpha").unwrap();
        let beta = c_blocks_vis.iter().find(|b| tree.name(b.node) == "Beta").unwrap();
        let alpha_area = alpha.rect.w * alpha.rect.h;
        let beta_area = beta.rect.w * beta.rect.h;
        let ratio = alpha_area / beta_area;
        assert!((ratio - 2.0).abs() < 0.05, "expected Alpha:Beta ratio ~2.0, got {ratio:.3}");

        // 3. Deep visible subfolder inside C:\ whose NodeId >= dir_count().
        let deep_vis = (0..tree.len() as NodeId).find(|&i| tree.name(i) == "DeepVis").unwrap();
        assert!(deep_vis as usize >= tree.dir_count());
        let (deep_blocks, _) = layout_framed_with_vis(&tree, deep_vis, bounds, 20.0, false, Some(&vis));
        assert!(deep_blocks.iter().any(|b| tree.name(b.node) == "deep.bin"));

        // 4. Non-hidden subfolder inside hidden ancestor -> fallback computes visible_sizes(tree, focus).
        let nested_vis = (0..tree.len() as NodeId).find(|&i| tree.name(i) == "NestedVis").unwrap();
        assert_eq!(treemap::node_visible_size(&tree, &vis, nested_vis), 0);
        let (nested_blocks, _) = layout_framed_with_vis(&tree, nested_vis, bounds, 20.0, false, Some(&vis));
        assert!(nested_blocks.iter().any(|b| tree.name(b.node) == "nested.dat"));
    }
}
