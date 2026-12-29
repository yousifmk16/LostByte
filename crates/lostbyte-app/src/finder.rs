//! Analyze's Biggest files list and the search box (Ctrl+K): finding nodes in the scanned
//! tree by size or by name, and turning them into `FileItem` rows.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use lostbyte_core::format;
use lostbyte_core::tree::{NO_PARENT, Node, NodeId, Tree};
use rayon::prelude::*;

use crate::FileItem;

/// How many files Biggest files lists.
pub const BIGGEST: usize = 60;
/// How many matches the search shows.
pub const MATCHES: usize = 12;
/// Searches shorter than this find nothing (too many matches to be useful).
pub const MIN_QUERY: usize = 2;

/// Whether `id` is shown with the Show hidden and Windows files switch as given: it and every folder
/// above it are not marked hidden.
pub fn shown(tree: &Tree, id: NodeId, show_hidden: bool) -> bool {
    show_hidden || (!tree.node(id).hidden && tree.ancestors(id).all(|a| !tree.node(a).hidden))
}

/// The `n` biggest files of the scan, biggest first.
pub fn biggest_files(tree: &Tree, n: usize, show_hidden: bool) -> Vec<NodeId> {
    biggest_where(tree, n, show_hidden, |_, node| !node.is_dir && node.size > 0)
}

/// Files and folders whose name contains `query` (ASCII letters in any case), biggest first.
pub fn search(tree: &Tree, query: &str, n: usize, show_hidden: bool) -> Vec<NodeId> {
    let needle: Vec<u8> = query.trim().bytes().map(|b| b.to_ascii_lowercase()).collect();
    if needle.len() < MIN_QUERY {
        return Vec::new();
    }
    biggest_where(tree, n, show_hidden, |id, node| {
        node.parent != NO_PARENT && tree.with_name(id, |nm| contains_ci(nm.as_bytes(), &needle))
    })
}

/// The smallest of the kept entries is on top.
type Heap = BinaryHeap<Reverse<(u64, NodeId)>>;

/// The `n` biggest shown entries that `wanted` accepts, biggest first.
pub fn biggest_where(tree: &Tree, n: usize, show_hidden: bool, wanted: impl Fn(NodeId, &Node) -> bool + Sync) -> Vec<NodeId> {
    if tree.is_empty() || n == 0 {
        return Vec::new();
    }
    let range = |start: usize, end: usize| {
        let mut heap = Heap::with_capacity(n + 1);
        for id in start as NodeId..end as NodeId {
            let node = tree.node(id);
            if !show_hidden && node.hidden {
                continue;
            }
            // Too small for a full heap: skipped before the costly name and folder checks.
            if heap.len() == n && heap.peek().is_some_and(|Reverse((s, _))| node.size <= *s) {
                continue;
            }
            if !wanted(id, &node) || !shown(tree, id, show_hidden) {
                continue;
            }
            if heap.len() == n {
                heap.pop();
            }
            heap.push(Reverse((node.size, id)));
        }
        heap
    };
    let len = tree.len();
    let heap = if len < 16_384 {
        range(0, len)
    } else {
        const CHUNK: usize = 32_768;
        let parts: Vec<Heap> =
            (0..len.div_ceil(CHUNK)).into_par_iter().map(|c| range(c * CHUNK, ((c + 1) * CHUNK).min(len))).collect();
        merge_heaps(parts, n)
    };
    let mut out: Vec<(u64, NodeId)> = heap.into_iter().map(|Reverse(e)| e).collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out.into_iter().map(|(_, id)| id).collect()
}

fn merge_heaps(parts: Vec<Heap>, n: usize) -> Heap {
    let mut heap = Heap::with_capacity(n + 1);
    for part in parts {
        for Reverse((size, id)) in part {
            if heap.len() == n {
                if heap.peek().is_some_and(|Reverse((s, _))| size <= *s) {
                    continue;
                }
                heap.pop();
            }
            heap.push(Reverse((size, id)));
        }
    }
    heap
}

/// `hay` contains `needle` (already lowercase), ignoring ASCII case.
#[inline]
fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    let nlen = needle.len();
    if nlen == 0 {
        return true;
    }
    if nlen > hay.len() {
        return false;
    }
    let first_lo = needle[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let rest = &needle[1..];
    let limit = hay.len() - nlen;
    for i in 0..=limit {
        let b = hay[i];
        if (b == first_lo || b == first_hi)
            && hay[i + 1..i + nlen]
                .iter()
                .zip(rest)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return true;
        }
    }
    false
}

/// The list row for `id`: name, the folder it is in, size and swatch.
pub fn item(tree: &Tree, kinds: &[u8], id: NodeId) -> FileItem {
    let node = tree.node(id);
    let folder = if node.parent == NO_PARENT { String::new() } else { tree.path(node.parent) };
    let name = tree.name(id);
    let [r, g, b] = if node.is_dir {
        crate::filetype::folder_rgb(tree, kinds, id)
    } else {
        crate::filetype::file_rgb(name.as_ref())
    };
    FileItem {
        name: name.as_ref().into(),
        folder: folder.into(),
        size: format::bytes(node.size).into(),
        swatch: slint::Color::from_rgb_u8(r, g, b),
        is_dir: node.is_dir,
        selected: false,
    }
}

/// The row of a file made on another thread, which does not know whether the window is dark.
pub fn colored(mut item: FileItem) -> FileItem {
    let [r, g, b] = crate::filetype::file_rgb(&item.name);
    item.swatch = slint::Color::from_rgb_u8(r, g, b);
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::tests::{entry, sample};

    #[test]
    fn biggest_files_are_files_biggest_first() {
        let t = sample();
        let names: Vec<_> = biggest_files(&t, 3, true).iter().map(|&id| t.name(id).to_string()).collect();
        assert_eq!(names, ["b.mp4", "c.jpg", "top.bin"]);
        assert_eq!(biggest_files(&t, 0, true), Vec::<NodeId>::new());
    }

    #[test]
    fn search_ignores_case_and_ranks_by_size() {
        let t = sample();
        let found: Vec<_> = search(&t, "TXT", 10, true).iter().map(|&id| t.name(id).to_string()).collect();
        assert_eq!(found, ["a.txt", "d.txt"]);
        let dirs: Vec<_> = search(&t, "ee", 10, true).iter().map(|&id| t.name(id).to_string()).collect();
        assert_eq!(dirs, ["deep"]);
        assert!(search(&t, "x", 10, true).is_empty(), "one letter finds nothing");
        assert!(contains_ci(b"Hello.MP4", b"mp4"));
        assert!(!contains_ci(b"mp", b"mp4"));
    }

    /// The biggest files that are wanted, for every row of five sizes and every length of list,
    /// are the ones that sorting them all gives.
    #[test]
    fn the_biggest_are_what_sorting_gives() {
        for code in 0..4u32.pow(5) {
            let sizes: Vec<u64> = (0..5).map(|i| u64::from(code / 4u32.pow(i) % 4)).collect();
            let mut all = vec![entry("root", NO_PARENT, 0, true, false)];
            all.extend(sizes.iter().enumerate().map(|(i, &s)| entry(&format!("{i}"), 0, s, false, i == 4)));
            let t = Tree::build(all, 0);
            for n in 0..=6 {
                for hidden in [false, true] {
                    let wanted = |id: NodeId, node: &Node| !node.is_dir && id != 2;
                    let mut sorted: Vec<(u64, NodeId)> = (0..t.len() as NodeId)
                        .filter(|&id| wanted(id, &t.node(id)) && (hidden || !t.node(id).hidden))
                        .map(|id| (t.node(id).size, id))
                        .collect();
                    sorted.sort_unstable_by(|a, b| b.cmp(a));
                    sorted.truncate(n);
                    let found = biggest_where(&t, n, hidden, wanted);
                    let found_sizes: Vec<u64> = found.iter().map(|&id| t.node(id).size).collect();
                    assert_eq!(found_sizes, sorted.iter().map(|s| s.0).collect::<Vec<_>>(), "{sizes:?} {n}");
                    assert!(found.iter().all(|&id| wanted(id, &t.node(id)) && (hidden || !t.node(id).hidden)));
                }
            }
        }
    }

    #[test]
    fn item_names_the_folder() {
        let t = sample();
        let id = biggest_files(&t, 1, true)[0];
        let it = item(&t, &[], id);
        assert_eq!(it.name.as_str(), "b.mp4");
        assert!(it.folder.ends_with("big"), "{}", it.folder);
        assert!(!it.is_dir);
    }

    #[test]
    fn hidden_files_and_hidden_folder_contents_stay_out_when_hidden_off() {
        let e = entry;
        let t = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),      // 0
                e("secret.bin", 0, 900, false, true),      // 1 (directly hidden)
                e("AppData", 0, 0, true, true),            // 2 (hidden parent folder)
                e("inside.bin", 2, 800, false, false),     // 3 (inside hidden parent)
                e("visible.bin", 0, 100, false, false),    // 4 (visible)
            ],
            0,
        );
        let names = |ids: Vec<NodeId>| ids.into_iter().map(|id| t.name(id).to_string()).collect::<Vec<_>>();
        assert_eq!(names(biggest_files(&t, 10, false)), ["visible.bin"]);
        assert_eq!(names(biggest_files(&t, 10, true)), ["secret.bin", "inside.bin", "visible.bin"]);
        assert_eq!(names(search(&t, "bin", 10, false)), ["visible.bin"]);
        assert_eq!(names(search(&t, "bin", 10, true)), ["secret.bin", "inside.bin", "visible.bin"]);
    }
}
