//! Analyze's Biggest files list and the search box (Ctrl+K): finding nodes in the scanned
//! tree by size or by name, and turning them into `FileItem` rows.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use lostbyte_core::format;
use lostbyte_core::tree::{NO_PARENT, NodeId, Tree};
use rayon::prelude::*;

use crate::FileItem;

/// How many files Biggest files lists.
pub const BIGGEST: usize = 60;
/// How many matches the search shows.
pub const MATCHES: usize = 12;
/// Searches shorter than this find nothing (too many matches to be useful).
pub const MIN_QUERY: usize = 2;

/// Whether `id` is shown with the Show hidden files switch as given: it and every folder
/// above it are not marked hidden.
pub fn shown(tree: &Tree, id: NodeId, show_hidden: bool) -> bool {
    show_hidden || (!tree.node(id).hidden && tree.ancestors(id).all(|a| !tree.node(a).hidden))
}

/// The `n` biggest files of the scan, biggest first.
pub fn biggest_files(tree: &Tree, n: usize, show_hidden: bool) -> Vec<NodeId> {
    if tree.is_empty() || n == 0 {
        return Vec::new();
    }
    let len = tree.len();
    let heap = if len < 16_384 {
        biggest_range(tree, 0, len, n, show_hidden)
    } else {
        const CHUNK: usize = 32_768;
        let chunks = len.div_ceil(CHUNK);
        let parts: Vec<BinaryHeap<Reverse<(u64, NodeId)>>> = (0..chunks)
            .into_par_iter()
            .map(|c| {
                let start = c * CHUNK;
                let end = (start + CHUNK).min(len);
                biggest_range(tree, start, end, n, show_hidden)
            })
            .collect();
        merge_heaps(parts, n)
    };
    finish_heap(heap)
}

fn biggest_range(
    tree: &Tree,
    start: usize,
    end: usize,
    n: usize,
    show_hidden: bool,
) -> BinaryHeap<Reverse<(u64, NodeId)>> {
    let mut heap: BinaryHeap<Reverse<(u64, NodeId)>> = BinaryHeap::with_capacity(n + 1);
    for id in start as NodeId..end as NodeId {
        let node = tree.node(id);
        if node.is_dir || node.size == 0 || (!show_hidden && node.hidden) {
            continue;
        }
        if heap.len() == n && heap.peek().is_some_and(|Reverse((s, _))| node.size <= *s) {
            continue;
        }
        if !shown(tree, id, show_hidden) {
            continue;
        }
        if heap.len() == n {
            heap.pop();
        }
        heap.push(Reverse((node.size, id)));
    }
    heap
}

/// Files and folders whose name contains `query` (ASCII letters in any case), biggest first.
pub fn search(tree: &Tree, query: &str, n: usize, show_hidden: bool) -> Vec<NodeId> {
    let needle: Vec<u8> = query.trim().bytes().map(|b| b.to_ascii_lowercase()).collect();
    if tree.is_empty() || needle.len() < MIN_QUERY || n == 0 {
        return Vec::new();
    }
    let len = tree.len();
    let heap = if len < 16_384 {
        search_range(tree, 0, len, &needle, n, show_hidden)
    } else {
        const CHUNK: usize = 32_768;
        let chunks = len.div_ceil(CHUNK);
        let parts: Vec<BinaryHeap<Reverse<(u64, NodeId)>>> = (0..chunks)
            .into_par_iter()
            .map(|c| {
                let start = c * CHUNK;
                let end = (start + CHUNK).min(len);
                search_range(tree, start, end, &needle, n, show_hidden)
            })
            .collect();
        merge_heaps(parts, n)
    };
    finish_heap(heap)
}

fn search_range(
    tree: &Tree,
    start: usize,
    end: usize,
    needle: &[u8],
    n: usize,
    show_hidden: bool,
) -> BinaryHeap<Reverse<(u64, NodeId)>> {
    let mut heap: BinaryHeap<Reverse<(u64, NodeId)>> = BinaryHeap::with_capacity(n + 1);
    for id in start as NodeId..end as NodeId {
        let node = tree.node(id);
        if node.parent == NO_PARENT || (!show_hidden && node.hidden) {
            continue;
        }
        if heap.len() == n && heap.peek().is_some_and(|Reverse((s, _))| node.size <= *s) {
            continue;
        }
        if !tree.with_name(id, |nm| contains_ci(nm.as_bytes(), needle)) || !shown(tree, id, show_hidden) {
            continue;
        }
        if heap.len() == n {
            heap.pop();
        }
        heap.push(Reverse((node.size, id)));
    }
    heap
}

fn merge_heaps(parts: Vec<BinaryHeap<Reverse<(u64, NodeId)>>>, n: usize) -> BinaryHeap<Reverse<(u64, NodeId)>> {
    let mut heap: BinaryHeap<Reverse<(u64, NodeId)>> = BinaryHeap::with_capacity(n + 1);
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

fn finish_heap(heap: BinaryHeap<Reverse<(u64, NodeId)>>) -> Vec<NodeId> {
    let mut out: Vec<(u64, NodeId)> = heap.into_iter().map(|Reverse(e)| e).collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out.into_iter().map(|(_, id)| id).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::tests::sample;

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
        use lostbyte_core::tree::RawEntry;
        let e = |name: &str, parent, size, is_dir, hidden| RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden,
            modified: 0,
        };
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
