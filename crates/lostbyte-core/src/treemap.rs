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
    let mut free = r;
    let mut i = 0;
    while i < areas.len() {
        let side = (free.w.min(free.h)) as f64;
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
            let w = worst_bounds(next_max, next_min, next_sum, side);
            if w > best {
                break;
            }
            best = w;
            row_sum = next_sum;
            row_max = next_max;
            row_min = next_min;
            end += 1;
        }

        // Lay the row along the shorter side of the free space.
        let horizontal = free.w >= free.h; // row is a column on the left
        let thickness = (row_sum / side) as f32;
        let mut offset = 0.0f32;
        for (k, &a) in areas[i..end].iter().enumerate() {
            let len = if row_sum > 0.0 { (a / row_sum * side) as f32 } else { 0.0 };
            let rect = if horizontal {
                Rect { x: free.x, y: free.y + offset, w: thickness, h: len }
            } else {
                Rect { x: free.x + offset, y: free.y, w: len, h: thickness }
            };
            out.push((rect, i + k));
            offset += len;
        }
        if horizontal {
            free.x += thickness;
            free.w -= thickness;
        } else {
            free.y += thickness;
            free.h -= thickness;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NO_PARENT, RawEntry, Tree};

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
        let e = |name: &str, parent, size, is_dir| RawEntry { name: Into::into(name), parent, size, is_dir, hidden: false, modified: 0 };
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
        let e = |name: &str, parent, size, hidden| RawEntry { name: Into::into(name), parent, size, is_dir: false, hidden, modified: 0 };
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
        let e = |name: &str, parent, size, is_dir, hidden| RawEntry {
            name: Into::into(name),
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
        let e = |name: &str, parent, size, is_dir| RawEntry {
            name: Into::into(name),
            parent,
            size,
            is_dir,
            hidden: false,
            modified: 0,
        };
        let tree = Tree::build(vec![e("root", NO_PARENT, 0, true), e("solo.bin", 0, 500, false)], 0);
        let r = Rect { x: 0.0, y: 0.0, w: 200.0, h: 100.0 };
        let blocks = layout_shown(&tree, 1, r, 2.0, false);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].node, 1);
        assert!(blocks[0].leaf);
    }
}
