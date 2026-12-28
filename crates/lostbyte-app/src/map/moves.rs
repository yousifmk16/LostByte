//! Finding the way on the map: which block an arrow key goes to, where going out leads, and
//! which block stands for an item.

use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::Nested;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    pub fn of(key: &str) -> Option<Dir> {
        Some(match key {
            "left" => Dir::Left,
            "right" => Dir::Right,
            "up" => Dir::Up,
            "down" => Dir::Down,
            _ => return None,
        })
    }
}

/// The nearest block without an inside in direction `dir`; from nowhere, the first one.
pub fn next(blocks: &[Nested], from: Option<usize>, dir: Dir) -> Option<usize> {
    let leaves = || blocks.iter().enumerate().filter(|(_, b)| b.head.is_none());
    let Some(at) = from.and_then(|i| blocks.get(i)) else {
        return leaves().next().map(|(i, _)| i);
    };
    let (c, mid) = (at.rect, (at.rect.x + at.rect.w / 2.0, at.rect.y + at.rect.h / 2.0));
    let mut best: Option<(f32, usize)> = None;
    for (i, b) in leaves().filter(|&(i, _)| Some(i) != from) {
        let r = b.rect;
        let gap = match dir {
            Dir::Left => c.x - (r.x + r.w),
            Dir::Right => r.x - (c.x + c.w),
            Dir::Up => c.y - (r.y + r.h),
            Dir::Down => r.y - (c.y + c.h),
        };
        // Blocks beside each other touch; rounding may let them overlap a little.
        if gap < -3.0 {
            continue;
        }
        let (at, lo, hi) = match dir {
            Dir::Left | Dir::Right => (mid.1, r.y, r.y + r.h),
            Dir::Up | Dir::Down => (mid.0, r.x, r.x + r.w),
        };
        let off = (lo - at).max(at - hi).max(0.0);
        let far = gap + off * 2.0;
        if best.is_none_or(|(d, _)| far < d) {
            best = Some((far, i));
        }
    }
    best.map(|(_, i)| i)
}

/// The folder block that `i` lies in.
pub fn around(blocks: &[Nested], i: usize) -> Option<usize> {
    let depth = blocks.get(i)?.depth;
    // A folder comes right before what is in it.
    blocks[..i].iter().rposition(|b| b.depth < depth)
}

/// The biggest block inside folder block `i`.
pub fn within(blocks: &[Nested], i: usize) -> Option<usize> {
    let depth = blocks.get(i)?.depth;
    blocks.get(i + 1).filter(|b| b.depth > depth).map(|_| i + 1)
}

/// Where going out of `focus` leads: the folder around it, past folders that hold nothing else.
pub fn out_of(tree: &Tree, focus: NodeId, vis: Option<&[u64]>) -> Option<NodeId> {
    let mut to = tree.ancestors(focus).next()?;
    while to != tree.root() && tree.shown_children(to, vis.is_none()).take(2).count() == 1 {
        to = tree.ancestors(to).next()?;
    }
    Some(to)
}

/// Whether block `b` is the one of `id`: its own, or a run of folders that `id` is part of.
pub fn stands_for(tree: &Tree, b: &Nested, id: NodeId) -> bool {
    b.rest == 0 && (b.node == id || b.end == id || (b.end != b.node && tree.ancestors(b.end).take_while(|&a| a != b.node).any(|a| a == id)))
}

/// The block of `id`, if it has one.
pub fn block_of(tree: &Tree, blocks: &[Nested], id: NodeId) -> Option<usize> {
    blocks.iter().position(|b| stands_for(tree, b, id))
}

/// The block of `id`, or of the innermost folder around it that has one.
pub fn block_near(tree: &Tree, blocks: &[Nested], id: NodeId) -> Option<usize> {
    std::iter::once(id).chain(tree.ancestors(id)).find_map(|a| block_of(tree, blocks, a))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::tests::entry;
    use lostbyte_core::tree::NO_PARENT;
    use lostbyte_core::treemap::{Nest, Rect, layout_nested};

    fn tree() -> Tree {
        let v = vec![
            entry("C:\\", NO_PARENT, 0, true, false),
            entry("Videos", 0, 0, true, false),
            entry("Steam", 0, 0, true, false),
            entry("common", 2, 0, true, false),
            entry("a.mp4", 1, 500, false, false),
            entry("b.mp4", 1, 300, false, false),
            entry("x.pak", 3, 400, false, false),
            entry("y.pak", 3, 200, false, false),
        ];
        Tree::build(v, 0)
    }

    fn id(t: &Tree, name: &str) -> NodeId {
        (0..t.len() as NodeId).find(|&i| t.name(i) == name).unwrap()
    }

    fn blocks(t: &Tree) -> Vec<Nested> {
        let nest = Nest { gap_top: 3.0, gap: 1.0, head_top: 30.0, head: 22.0, inset: 2.0, open_w: 96.0, open_h: 62.0, min_area: 1.0 };
        layout_nested(t, t.root(), Rect { x: 0.0, y: 0.0, w: 1000.0, h: 500.0 }, &nest, None)
    }

    #[test]
    fn arrows_reach_every_file_and_come_back() {
        let t = tree();
        let b = blocks(&t);
        let first = next(&b, None, Dir::Right).unwrap();
        assert_eq!(t.name(b[first].node), "a.mp4");
        let mut seen = std::collections::HashSet::from([first]);
        let mut todo = vec![first];
        while let Some(i) = todo.pop() {
            for d in [Dir::Left, Dir::Right, Dir::Up, Dir::Down] {
                let Some(n) = next(&b, Some(i), d) else { continue };
                assert!(b[n].head.is_none() && n != i);
                if seen.insert(n) {
                    todo.push(n);
                }
            }
        }
        assert_eq!(seen.len(), 4, "every file");
        assert_eq!(next(&b, Some(first), Dir::Left), None, "nothing left of the first one");
        assert_eq!(next(&[], None, Dir::Up), None);
    }

    #[test]
    fn folders_around_and_within() {
        let t = tree();
        let b = blocks(&t);
        let file = block_of(&t, &b, id(&t, "x.pak")).unwrap();
        let folder = around(&b, file).unwrap();
        assert_eq!(t.name(b[folder].node), "Steam");
        assert_eq!(around(&b, folder), None);
        assert_eq!(within(&b, folder), Some(folder + 1));
        assert_eq!(within(&b, file), None);
    }

    #[test]
    fn a_run_of_folders_is_one_block_and_one_step() {
        let t = tree();
        let b = blocks(&t);
        let (steam, common) = (id(&t, "Steam"), id(&t, "common"));
        assert_eq!(block_of(&t, &b, steam), block_of(&t, &b, common));
        assert_eq!(out_of(&t, common, None), Some(t.root()), "not to Steam, which holds only this");
        assert_eq!(out_of(&t, t.root(), None), None);
        assert_eq!(block_near(&t, &b, id(&t, "y.pak")), block_of(&t, &b, id(&t, "y.pak")));
    }
}
