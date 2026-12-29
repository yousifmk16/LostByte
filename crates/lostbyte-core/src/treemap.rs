//! Squarified treemap layout (Bruls, Huizing and van Wijk, 2000), written from the paper.
//!
//! [`layout`] turns a folder of the [`Tree`] into rectangles. It stops descending when a
//! rectangle gets smaller than `min_side` pixels, so a drive with millions of files still
//! produces only a few thousand rectangles. Rendering is up to the caller.

use crate::tree::{NodeId, Tree};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
}

/// One laid-out block. Folders that were too small to open appear as a single block.
#[derive(Debug, Clone, Copy)]
pub struct Block {
    pub rect: Rect,
    pub node: NodeId,
    pub depth: u16,
    /// True for a file, or a folder drawn as one block because it was too small to open.
    pub leaf: bool,
}

/// Lays out `root` and everything under it into `bounds`.
pub fn layout(tree: &Tree, root: NodeId, bounds: Rect, min_side: f32) -> Vec<Block> {
    layout_shown(tree, root, bounds, min_side, true)
}

/// [`layout`], leaving out what Windows marks hidden unless `show_hidden`; the rest then
/// fills each folder's rectangle.
pub fn layout_shown(tree: &Tree, root: NodeId, bounds: Rect, min_side: f32, show_hidden: bool) -> Vec<Block> {
    if tree.is_empty() || tree.node(root).size == 0 {
        return Vec::new();
    }
    if show_hidden {
        return layout_with_visible(tree, root, bounds, min_side, None);
    }
    if tree.node(root).hidden {
        return Vec::new();
    }
    let vis = visible_sizes(tree, root);
    layout_with_visible(tree, root, bounds, min_side, Some(&vis))
}

/// [`layout`], using a precomputed [`visible_sizes`] slice when hidden items are excluded.
pub fn layout_with_visible(
    tree: &Tree,
    root: NodeId,
    bounds: Rect,
    min_side: f32,
    vis: Option<&[u64]>,
) -> Vec<Block> {
    let mut out = Vec::new();
    if tree.is_empty() {
        return out;
    }
    if let Some(v) = vis {
        if tree.node(root).hidden || node_visible_size(tree, v, root) == 0 {
            return out;
        }
    } else if tree.node(root).size == 0 {
        return out;
    }
    place(tree, root, bounds, 0, min_side, vis, &mut out);
    out
}

/// Visible size of `id` given a folder-only [`visible_sizes`] slice.
#[inline]
pub fn node_visible_size(tree: &Tree, vis: &[u64], id: NodeId) -> u64 {
    if let Some(di) = tree.dir_index(id) {
        vis.get(di).copied().unwrap_or(0)
    } else {
        let n = tree.node(id);
        if n.hidden { 0 } else { n.size }
    }
}

/// Post-order sum of non-hidden descendants under `root` stored ONLY for folders
/// (indexed by `tree.dir_index(id)`), saving ~85% RAM over a per-node `Vec<u64>`.
pub fn visible_sizes(tree: &Tree, root: NodeId) -> Vec<u64> {
    let mut sizes = vec![0u64; tree.dir_count()];
    if !tree.node(root).is_dir {
        return sizes;
    }
    let mut order = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        order.push(id);
        for c in tree.children(id) {
            let n = tree.node(c);
            if n.hidden {
                continue;
            }
            if n.is_dir {
                stack.push(c);
            }
        }
    }
    for &id in order.iter().rev() {
        let mut sum = 0u64;
        for c in tree.children(id) {
            let n = tree.node(c);
            if n.hidden {
                continue;
            }
            if let Some(di) = tree.dir_index(c) {
                sum = sum.saturating_add(sizes[di]);
            } else {
                sum = sum.saturating_add(n.size);
            }
        }
        if let Some(di) = tree.dir_index(id) {
            sizes[di] = sum;
        }
    }
    sizes
}

fn place(
    tree: &Tree,
    id: NodeId,
    r: Rect,
    depth: u16,
    min_side: f32,
    vis: Option<&[u64]>,
    out: &mut Vec<Block>,
) {
    let show_hidden = vis.is_none();
    let node = tree.node(id);
    let size_of = |nid: NodeId| vis.map_or_else(|| tree.node(nid).size, |v| node_visible_size(tree, v, nid));
    let mut children: Vec<NodeId> = tree.shown_children(id, show_hidden).filter(|&c| size_of(c) > 0).collect();
    if vis.is_some() {
        children.sort_unstable_by_key(|&a| std::cmp::Reverse(size_of(a)));
    }
    let too_small = r.w < min_side || r.h < min_side;
    if !node.is_dir || children.is_empty() || too_small {
        out.push(Block { rect: r, node: id, depth, leaf: true });
        return;
    }
    out.push(Block { rect: r, node: id, depth, leaf: false });

    let total = size_of(id) as f64;
    let area = (r.w as f64) * (r.h as f64);
    let areas: Vec<f64> = children.iter().map(|&c| size_of(c) as f64 / total * area).collect();
    for (rect, idx) in squarify(&areas, r) {
        if rect.w >= 0.5 && rect.h >= 0.5 {
            place(tree, children[idx], rect, depth + 1, min_side, vis, out);
        }
    }
}

/// Splits `r` into rectangles with the given areas (sorted descending), returning each
/// rectangle with the index of its area.
pub fn squarify(areas: &[f64], r: Rect) -> Vec<(Rect, usize)> {
    let mut out = Vec::with_capacity(areas.len());
    // The free space, in f64: rounding would add up over thousands of rows.
    let (mut x, mut y, mut w, mut h) = (f64::from(r.x), f64::from(r.y), f64::from(r.w), f64::from(r.h));
    let mut i = 0;
    while i < areas.len() {
        let side = w.min(h);
        if side <= 0.0 {
            break;
        }
        // Grow the row while the worst aspect ratio improves.
        let mut end = i + 1;
        let mut row_sum = areas[i];
        let mut row_max = areas[i];
        let mut row_min = areas[i];
        let mut best = worst_bounds(row_max, row_min, row_sum, side);
        while end < areas.len() {
            let next_sum = row_sum + areas[end];
            let next_max = row_max.max(areas[end]);
            let next_min = row_min.min(areas[end]);
            let worst = worst_bounds(next_max, next_min, next_sum, side);
            if worst > best {
                break;
            }
            best = worst;
            row_sum = next_sum;
            row_max = next_max;
            row_min = next_min;
            end += 1;
        }

        // Lay the row along the shorter side of the free space.
        let horizontal = w >= h; // row is a column on the left
        // Not more than there is: the last rows get what rounding left of the space.
        let thickness = (row_sum / side).min(w.max(h));
        let mut offset = 0.0;
        for (k, &a) in areas[i..end].iter().enumerate() {
            let len = if row_sum > 0.0 { a / row_sum * side } else { 0.0 };
            let rect = if horizontal {
                Rect { x: x as f32, y: (y + offset) as f32, w: thickness as f32, h: len as f32 }
            } else {
                Rect { x: (x + offset) as f32, y: y as f32, w: len as f32, h: thickness as f32 }
            };
            out.push((rect, i + k));
            offset += len;
        }
        if horizontal {
            x += thickness;
            w -= thickness;
        } else {
            y += thickness;
            h -= thickness;
        }
        i = end;
    }
    out
}

/// Worst aspect ratio in a row with extrema `max` / `min` summing to `sum`, laid along `side`.
#[inline]
fn worst_bounds(max: f64, min: f64, sum: f64, side: f64) -> f64 {
    if min <= 0.0 || sum <= 0.0 {
        return f64::MAX;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    (s2 * max / sum2).max(sum2 / (s2 * min))
}

/// The deepest block under a point, for click and hover handling.
pub fn hit(blocks: &[Block], x: f32, y: f32) -> Option<&Block> {
    blocks.iter().filter(|b| b.rect.contains(x, y)).max_by_key(|b| b.depth)
}

/// Sizes of [`layout_nested`], all in the pixels of `bounds`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Nest {
    /// Space on each side of the blocks at the top, and of those further in.
    pub gap_top: f32,
    pub gap: f32,
    /// Height of the name strip of an opened folder at the top, and further in.
    pub head_top: f32,
    pub head: f32,
    /// Space between an opened folder's edge and what is in it.
    pub inset: f32,
    /// A folder block smaller than this is not opened.
    pub open_w: f32,
    pub open_h: f32,
    /// Items that would get less area than this share one block.
    pub min_area: f32,
}

/// One rectangle of [`layout_nested`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Nested {
    pub rect: Rect,
    /// The item, or for a block of small items the folder they are in.
    pub node: NodeId,
    /// The folder whose contents are shown: `node`, or the last of a run of folders that each
    /// hold nothing but the next one.
    pub end: NodeId,
    pub depth: u16,
    /// Drawn as a frame with a name strip of this height and its contents below it.
    pub head: Option<f32>,
    /// How many small items share this block; 0 for an item with its own block.
    pub rest: u32,
    pub size: u64,
}

/// Which items a nested map holds, and how large each one is.
#[derive(Clone, Copy)]
pub enum Sizes<'a> {
    All,
    /// Without what is hidden; a [`visible_sizes`] slice.
    Visible(&'a [u64]),
    /// Only some items, hidden or not: how much of each belongs on the map, 0 for none of it.
    Only(&'a dyn Fn(NodeId) -> u64),
}

impl<'a> From<Option<&'a [u64]>> for Sizes<'a> {
    fn from(vis: Option<&'a [u64]>) -> Self {
        vis.map_or(Sizes::All, Sizes::Visible)
    }
}

impl<'a> Sizes<'a> {
    pub fn of(self, tree: &Tree, id: NodeId) -> u64 {
        match self {
            Sizes::All => tree.node(id).size,
            Sizes::Visible(v) => node_visible_size(tree, v, id),
            Sizes::Only(of) => of(id),
        }
    }

    /// What of `folder` can be on the map.
    pub fn children(self, tree: &'a Tree, folder: NodeId) -> impl Iterator<Item = NodeId> + 'a {
        tree.shown_children(folder, !matches!(self, Sizes::Visible(_))).filter(move |&c| match self {
            Sizes::Only(of) => of(c) > 0,
            _ => true,
        })
    }
}

/// Lays out `focus` as nested frames: every folder that is big enough shows its name above its
/// own contents. Items too small to see share one block per folder, so the number of blocks
/// depends on the area, not on the number of files. `focus` itself gets no block.
pub fn layout_nested<'a>(tree: &'a Tree, focus: NodeId, bounds: Rect, nest: &Nest, sizes: impl Into<Sizes<'a>>) -> Vec<Nested> {
    let sizes = sizes.into();
    let mut out = Vec::new();
    if tree.is_empty() || bounds.w <= 0.0 || bounds.h <= 0.0 || (matches!(sizes, Sizes::Visible(_)) && tree.node(focus).hidden) {
        return out;
    }
    // The gap of the outermost blocks falls outside, so that they touch the edges.
    let g = nest.gap_top;
    let r = Rect { x: bounds.x - g, y: bounds.y - g, w: bounds.w + 2.0 * g, h: bounds.h + 2.0 * g };
    nest_into(tree, focus, r, 0, nest, sizes, &mut out);
    out
}

fn nest_into(tree: &Tree, folder: NodeId, r: Rect, depth: u16, nest: &Nest, sizes: Sizes, out: &mut Vec<Nested>) {
    let mut items: Vec<(NodeId, u64)> =
        sizes.children(tree, folder).map(|c| (c, sizes.of(tree, c))).filter(|c| c.1 > 0).collect();
    if items.is_empty() {
        return;
    }
    if !matches!(sizes, Sizes::All) {
        items.sort_unstable_by_key(|c| std::cmp::Reverse(c.1));
    }
    let total: f64 = items.iter().map(|c| c.1 as f64).sum();
    let per_byte = r.w as f64 * r.h as f64 / total;
    let own = items.partition_point(|c| c.1 as f64 * per_byte >= f64::from(nest.min_area));
    // One small item alone keeps its own block.
    let own = if items.len() - own == 1 { items.len() } else { own };
    let rest = (items.len() - own) as u32;
    if rest > 0 {
        let size = items[own..].iter().fold(0u64, |s, c| s.saturating_add(c.1));
        items.truncate(own);
        items.push((folder, size));
    }
    let areas: Vec<f64> = items.iter().map(|c| c.1 as f64 * per_byte).collect();
    let g = if depth == 0 { nest.gap_top } else { nest.gap };
    for (b, i) in squarify(&areas, r) {
        let rect = Rect { x: b.x + g, y: b.y + g, w: b.w - 2.0 * g, h: b.h - 2.0 * g };
        if rect.w <= 0.0 || rect.h <= 0.0 {
            continue;
        }
        let (node, size) = items[i];
        if rest > 0 && i == own {
            out.push(Nested { rect, node, end: node, depth, head: None, rest, size });
            continue;
        }
        let end = last_of_run(tree, node, sizes);
        let head = if depth == 0 { nest.head_top } else { nest.head };
        let open = tree.node(end).is_dir
            && rect.w >= nest.open_w
            && rect.h >= nest.open_h
            && sizes.children(tree, end).any(|c| sizes.of(tree, c) > 0);
        out.push(Nested { rect, node, end, depth, head: open.then_some(head), rest: 0, size });
        if open {
            let inner = Rect {
                x: rect.x + nest.inset,
                y: rect.y + head,
                w: rect.w - 2.0 * nest.inset,
                h: rect.h - head - nest.inset,
            };
            nest_into(tree, end, inner, depth + 1, nest, sizes, out);
        }
    }
}

/// Follows folders that hold nothing but one other folder; see [`Nested::end`].
pub fn last_of_run(tree: &Tree, mut id: NodeId, sizes: Sizes) -> NodeId {
    while tree.node(id).is_dir {
        let mut kids = sizes.children(tree, id);
        match (kids.next(), kids.next()) {
            (Some(only), None) if tree.node(only).is_dir => id = only,
            _ => break,
        }
    }
    id
}

/// The block at a pixel position (the innermost one), if any.
pub fn hit_nested(blocks: &[Nested], x: f32, y: f32) -> Option<&Nested> {
    // A folder comes before what is in it, and blocks beside each other do not overlap.
    blocks.iter().rev().find(|b| b.rect.contains(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NO_PARENT, RawEntry, Tree};

    fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool, hidden: bool) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden, modified: 0 }
    }

    #[test]
    fn squarify_covers_the_area() {
        let r = Rect { x: 0.0, y: 0.0, w: 600.0, h: 400.0 };
        let areas = [60000.0, 60000.0, 40000.0, 30000.0, 20000.0, 20000.0, 10000.0];
        let rects = squarify(&areas, r);
        assert_eq!(rects.len(), areas.len());
        for (rect, idx) in &rects {
            let a = (rect.w * rect.h) as f64;
            assert!((a - areas[*idx]).abs() < 1.0, "area {a} vs {}", areas[*idx]);
            assert!(rect.x >= -0.01 && rect.y >= -0.01);
            assert!(rect.x + rect.w <= 600.01 && rect.y + rect.h <= 400.01);
        }
    }

    #[test]
    fn layout_and_hit() {
        let e = |name: &str, parent, size, is_dir| entry(name, parent, size, is_dir, false);
        let tree = Tree::build(
            vec![e("root", NO_PARENT, 0, true), e("big.bin", 0, 300, false), e("small.bin", 0, 100, false)],
            0,
        );
        let blocks = layout(&tree, 0, Rect { x: 0.0, y: 0.0, w: 400.0, h: 100.0 }, 2.0);
        assert_eq!(blocks.len(), 3);
        let b = hit(&blocks, 10.0, 10.0).unwrap();
        assert_eq!(tree.name(b.node), "big.bin");
        let b = hit(&blocks, 390.0, 50.0).unwrap();
        assert_eq!(tree.name(b.node), "small.bin");
    }

    #[test]
    fn hidden_items_leave_the_map_to_the_rest() {
        let e = |name: &str, parent, size, hidden| entry(name, parent, size, false, hidden);
        let mut entries = vec![e("root", NO_PARENT, 0, false), e("pagefile.sys", 0, 300, true), e("a.bin", 0, 100, false)];
        entries[0].is_dir = true;
        let tree = Tree::build(entries, 0);
        let r = Rect { x: 0.0, y: 0.0, w: 400.0, h: 100.0 };
        assert_eq!(layout_shown(&tree, 0, r, 2.0, true).len(), 3);
        let blocks = layout_shown(&tree, 0, r, 2.0, false);
        assert_eq!(blocks.len(), 2);
        let a = blocks.iter().find(|b| b.leaf).unwrap();
        assert_eq!(tree.name(a.node), "a.bin");
        assert!((a.rect.w * a.rect.h - 40_000.0).abs() < 1.0);
    }

    #[test]
    fn hidden_subfolder_does_not_inflate_visible_parent() {
        let e = entry;
        let tree = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),   // 0
                e("Users", 0, 0, true, false),          // 1
                e("AppData", 1, 0, true, true),         // 2 (hidden)
                e("cache.bin", 2, 900, false, false),   // 3 (inside hidden AppData)
                e("doc.txt", 1, 100, false, false),     // 4 (visible)
                e("Games", 0, 0, true, false),          // 5
                e("game.pak", 5, 100, false, false),    // 6 (visible)
            ],
            0,
        );
        let r = Rect { x: 0.0, y: 0.0, w: 400.0, h: 100.0 };
        let blocks = layout_shown(&tree, 0, r, 2.0, false);
        let users = blocks.iter().find(|b| b.node == 1).unwrap();
        let games = blocks.iter().find(|b| b.node == 5).unwrap();
        // Both have 100 visible bytes, so their treemap areas must match (50/50), not 91/9.
        assert!((users.rect.w * users.rect.h - games.rect.w * games.rect.h).abs() < 2.0);
    }

    #[test]
    fn non_dir_root_with_hidden_off_still_emits_block() {
        let e = |name: &str, parent, size, is_dir| entry(name, parent, size, is_dir, false);
        let tree = Tree::build(vec![e("root", NO_PARENT, 0, true), e("solo.bin", 0, 500, false)], 0);
        let r = Rect { x: 0.0, y: 0.0, w: 200.0, h: 100.0 };
        let blocks = layout_shown(&tree, 1, r, 2.0, false);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].node, 1);
        assert!(blocks[0].leaf);
    }

    const NEST: Nest =
        Nest { gap_top: 3.0, gap: 1.0, head_top: 30.0, head: 22.0, inset: 2.0, open_w: 96.0, open_h: 62.0, min_area: 300.0 };

    /// A folder tree with `n` files in each of some nested folders.
    fn nested_tree(n: u32) -> Tree {
        let mut v = vec![entry("C:\\", NO_PARENT, 0, true, false)];
        for (name, parent) in [("Users", 0), ("me", 1), ("Videos", 2), ("Games", 0), ("Windows", 0), ("Temp", 5)] {
            v.push(entry(name, parent, 0, true, false));
        }
        for i in 0..n {
            for parent in [2, 3, 4, 5, 6] {
                v.push(entry(&format!("f{i}.bin"), parent, u64::from(i * i % 977 + 1) * u64::from(parent), false, i % 7 == 0));
            }
        }
        Tree::build(v, 0)
    }

    #[test]
    fn nested_blocks_stay_inside_and_apart() {
        for n in [1u32, 5, 60, 3000] {
            let tree = nested_tree(n);
            let vis = visible_sizes(&tree, tree.root());
            for (w, h) in [(1440.0, 760.0), (500.0, 700.0), (120.0, 90.0), (20.0, 9.0)] {
                for vis in [None, Some(vis.as_slice())] {
                    let r = Rect { x: 0.0, y: 0.0, w, h };
                    let blocks = layout_nested(&tree, tree.root(), r, &NEST, vis);
                    // The frames open around the block being checked.
                    let mut open: Vec<usize> = Vec::new();
                    for (i, b) in blocks.iter().enumerate() {
                        open.truncate(b.depth as usize);
                        let outer = open.last().map_or(r, |&p| {
                            let f = &blocks[p];
                            let head = f.head.expect("only frames hold blocks");
                            Rect { x: f.rect.x, y: f.rect.y + head, w: f.rect.w, h: f.rect.h - head }
                        });
                        let (a, o) = (b.rect, outer);
                        assert!(a.x >= o.x - 0.02 && a.y >= o.y - 0.02, "{a:?} in {o:?}");
                        assert!(a.x + a.w <= o.x + o.w + 0.02 && a.y + a.h <= o.y + o.h + 0.02, "{a:?} in {o:?}");
                        for c in blocks[..i].iter().filter(|c| c.depth == b.depth) {
                            let apart = a.x + a.w <= c.rect.x + 0.02
                                || c.rect.x + c.rect.w <= a.x + 0.02
                                || a.y + a.h <= c.rect.y + 0.02
                                || c.rect.y + c.rect.h <= a.y + 0.02;
                            assert!(apart, "{a:?} over {:?}", c.rect);
                        }
                        if b.head.is_some() {
                            open.push(i);
                        }
                    }
                }
            }
        }
    }

    /// Numbers that look random and are the same in every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) % n
        }

        /// From 1 byte to about 16 TB, small ones as often as large ones.
        fn size(&mut self) -> u64 {
            let digits = self.below(44);
            (1 << digits) + self.below(1 << digits)
        }
    }

    /// How far rounding may move an edge, in pixels.
    const SLACK: f32 = 0.002;

    fn inside(a: Rect, o: Rect) -> bool {
        a.w >= 0.0 && a.h >= 0.0 && a.x >= o.x - SLACK && a.y >= o.y - SLACK && a.x + a.w <= o.x + o.w + SLACK && a.y + a.h <= o.y + o.h + SLACK
    }

    fn apart(a: Rect, b: Rect) -> bool {
        a.x + a.w <= b.x + SLACK || b.x + b.w <= a.x + SLACK || a.y + a.h <= b.y + SLACK || b.y + b.h <= a.y + SLACK
    }

    /// Why it holds for any number of files, with exact numbers: the areas add up to that of the
    /// free space. A row takes `row_sum / side` of the longer side, so its area is `row_sum`, and as
    /// `row_sum` is at most the area that is left, it fits. Its blocks lie end to end and their
    /// lengths `a / row_sum * side` add up to `side`, so they fill the row, do not overlap, and each
    /// has the area `a`. What is left is a rectangle beside the row whose area is the sum of the
    /// areas that are left: the same case again with fewer blocks, down to none.
    ///
    /// The computer rounds. This tries how much that changes, on two million blocks.
    #[test]
    fn blocks_fill_the_map_without_overlapping() {
        let mut random = Random(1);
        let mut blocks = 0;
        for round in 0..60_000u64 {
            let r = Rect { x: random.below(300) as f32, y: random.below(300) as f32, w: 1.0 + random.below(3840) as f32, h: 1.0 + random.below(2160) as f32 };
            let n = if round % 500 == 0 { 3000 } else { 1 + random.below(60) };
            let mut sizes: Vec<u64> = (0..n).map(|_| random.size()).collect();
            sizes.sort_unstable_by_key(|&s| std::cmp::Reverse(s));
            let total: f64 = sizes.iter().map(|&s| s as f64).sum();
            let area = f64::from(r.w) * f64::from(r.h);
            let areas: Vec<f64> = sizes.iter().map(|&s| s as f64 / total * area).collect();
            let rects = squarify(&areas, r);
            blocks += rects.len();
            // Only blocks too thin to be seen may be left out, when rounding used up the space.
            let missing: f64 = areas[rects.len()..].iter().sum();
            assert!(missing <= f64::from(SLACK) * f64::from(r.w.max(r.h)), "{missing} of {area} left out");
            for (k, &(a, i)) in rects.iter().enumerate() {
                assert_eq!(k, i, "each item once, in order");
                assert!(inside(a, r), "{a:?} in {r:?}");
                let off = (f64::from(a.w) * f64::from(a.h) - areas[i]).abs();
                assert!(off <= 1e-3 * areas[i] + 1e-3, "{a:?} has not the area {}", areas[i]);
                if rects.len() < 100 {
                    assert!(rects[..k].iter().all(|&(b, _)| apart(a, b)), "{a:?} over another one");
                }
            }
        }
        assert!(blocks > 1_900_000, "{blocks}");
    }

    /// The same for whole trees of random shape and sizes, as the map shows them.
    #[test]
    fn any_tree_is_drawn_right() {
        let mut random = Random(2);
        for round in 0..3000 {
            let mut v = vec![entry("C:\\", NO_PARENT, 0, true, false)];
            let mut folders = vec![0 as NodeId];
            for i in 1..=1 + random.below(120) as NodeId {
                let is_dir = random.below(4) == 0;
                let parent = folders[random.below(folders.len() as u64) as usize];
                v.push(entry("x", parent, if is_dir { 0 } else { random.size() }, is_dir, random.below(5) == 0));
                if is_dir {
                    folders.push(i);
                }
            }
            let tree = Tree::build(v, 0);
            let vis = visible_sizes(&tree, tree.root());
            let r = Rect { x: 0.0, y: 0.0, w: 60.0 + random.below(1900) as f32, h: 40.0 + random.below(1000) as f32 };
            for vis in [None, Some(vis.as_slice())] {
                let blocks = layout_nested(&tree, tree.root(), r, &NEST, vis);
                let sizes = Sizes::from(vis);
                let mut open: Vec<usize> = Vec::new();
                for (i, b) in blocks.iter().enumerate() {
                    open.truncate(b.depth as usize);
                    let frame = open.last().map(|&p| &blocks[p]);
                    let outer = frame.map_or(r, |f| {
                        let head = f.head.expect("only frames hold blocks");
                        Rect { y: f.rect.y + head, h: f.rect.h - head, ..f.rect }
                    });
                    assert!(inside(b.rect, outer), "round {round}: {b:?} in {outer:?}");
                    let beside = blocks[..i].iter().filter(|c| c.depth == b.depth);
                    assert!(beside.clone().all(|c| apart(b.rect, c.rect)), "round {round}: {b:?} over another one");
                    let folder = frame.map_or(tree.root(), |f| f.end);
                    if b.rest > 0 {
                        assert_eq!(b.node, folder);
                        assert!(b.size <= sizes.of(&tree, folder));
                    } else {
                        assert_eq!((tree.node(b.node).parent, b.size), (folder, sizes.of(&tree, b.node)));
                        assert!(vis.is_none() || !tree.node(b.node).hidden, "a hidden item on the map");
                    }
                    if b.head.is_some() {
                        open.push(i);
                    }
                }
            }
        }
    }

    #[test]
    fn small_items_share_a_block_and_nothing_is_lost() {
        let tree = nested_tree(20_000);
        let blocks = layout_nested(&tree, tree.root(), Rect { x: 0.0, y: 0.0, w: 1440.0, h: 760.0 }, &NEST, None);
        assert!(blocks.len() < 1440 * 760 / 300 * 2, "{} blocks", blocks.len());
        let top: u64 = blocks.iter().filter(|b| b.depth == 0).map(|b| b.size).sum();
        assert_eq!(top, tree.node(tree.root()).size);
        let shared = blocks.iter().find(|b| b.rest > 0).expect("a block of small items");
        assert!(shared.rest > 1 && tree.node(shared.node).is_dir);
    }

    #[test]
    fn a_run_of_single_folders_is_one_block() {
        let tree = Tree::build(
            vec![
                entry("D:\\", NO_PARENT, 0, true, false),
                entry("SteamLibrary", 0, 0, true, false),
                entry("steamapps", 1, 0, true, false),
                entry("a.pak", 2, 900, false, false),
                entry("b.pak", 2, 100, false, false),
            ],
            0,
        );
        let blocks = layout_nested(&tree, tree.root(), Rect { x: 0.0, y: 0.0, w: 400.0, h: 300.0 }, &NEST, None);
        assert_eq!(blocks.len(), 3);
        assert_eq!((blocks[0].node, blocks[0].end), (1, 2));
        assert_eq!(tree.name(hit_nested(&blocks, 20.0, 200.0).unwrap().node), "a.pak");
        assert_eq!(hit_nested(&blocks, 20.0, 10.0).unwrap().node, 1);
    }
}
