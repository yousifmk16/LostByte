//! Finding things in a scanned [`Tree`]: a general [`Query`] (size, date, extension, name)
//! and size parsing for user input.

use rayon::prelude::*;

use crate::tree::{Node, NodeId, Tree, extension_of};

/// A search over a scanned tree. The default matches every file.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Smallest size in bytes, inclusive.
    pub min_size: u64,
    /// Largest size in bytes, inclusive.
    pub max_size: Option<u64>,
    /// Only items modified strictly before this time (seconds since the Unix epoch).
    /// Items with an unknown date never match.
    pub modified_before: Option<i64>,
    /// Only items modified at or after this time. Items with an unknown date never match.
    pub modified_after: Option<i64>,
    /// File extensions to keep, without the dot, any case. Empty: any extension.
    /// `"(none)"` matches files without one. Folders never match a non-empty list.
    pub extensions: Vec<String>,
    /// Only names containing this text, ignoring case.
    pub name_contains: Option<String>,
    /// Also return folders (sizes and dates are their rolled-up totals).
    pub include_dirs: bool,
    /// Return at most this many results (the largest). `None`: all.
    pub limit: Option<usize>,
}

impl Query {
    /// Whether one node passes every filter. Does not look at where the node is in the tree.
    pub fn matches(&self, node: &Node, name: &str) -> bool {
        if node.is_dir && !self.include_dirs {
            return false;
        }
        if node.size < self.min_size || self.max_size.is_some_and(|m| node.size > m) {
            return false;
        }
        if self.modified_before.is_some_and(|t| node.modified == 0 || node.modified >= t) {
            return false;
        }
        if self.modified_after.is_some_and(|t| node.modified == 0 || node.modified < t) {
            return false;
        }
        if !self.extensions.is_empty() {
            if node.is_dir {
                return false;
            }
            let ext = extension_of(name).unwrap_or("(none)");
            if !self.extensions.iter().any(|e| e.trim_start_matches('.').eq_ignore_ascii_case(ext)) {
                return false;
            }
        }
        if let Some(needle) = &self.name_contains
            && !contains_ignore_case(name, needle)
        {
            return false;
        }
        true
    }

    /// All matching nodes under the root (the root itself excluded), largest first, cut to
    /// [`Query::limit`]. Runs in parallel.
    pub fn run(&self, tree: &Tree) -> Vec<NodeId> {
        if tree.is_empty() {
            return Vec::new();
        }
        let root = tree.root();
        // Orphans (entries whose parents never reach the root) are left out. Their parent chains
        // may loop, so reachability is worked out from the root down rather than walked up.
        let reachable = (tree.orphans > 0).then(|| reachable_from_root(tree));
        let mut out: Vec<NodeId> = (0..tree.len() as NodeId)
            .into_par_iter()
            .filter(|&id| {
                id != root
                    && tree.with_name(id, |n| self.matches(&tree.node(id), n))
                    && reachable.as_ref().is_none_or(|r| r[id as usize])
            })
            .collect();
        sort_by_size(tree, &mut out);
        if let Some(limit) = self.limit {
            out.truncate(limit);
        }
        out
    }
}

fn reachable_from_root(tree: &Tree) -> Vec<bool> {
    let mut seen = vec![false; tree.len()];
    let mut stack = vec![tree.root()];
    while let Some(id) = stack.pop() {
        if !std::mem::replace(&mut seen[id as usize], true) {
            stack.extend(tree.children(id));
        }
    }
    seen
}

fn sort_by_size(tree: &Tree, ids: &mut [NodeId]) {
    ids.par_sort_unstable_by(|&a, &b| {
        let (na, nb) = (tree.node(a), tree.node(b));
        nb.size.cmp(&na.size).then_with(|| a.cmp(&b))
    });
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() {
        let (h, n) = (haystack.as_bytes(), needle.as_bytes());
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Parses a size typed by a user: `"100MB"`, `"1.5 GB"`, `"500k"`, `"4096"`, `"2TiB"`.
/// Units are binary, like [`crate::format::bytes`] and Explorer: 1 KB = 1024 bytes.
/// Accepts B, K/KB/KiB, M/MB/MiB, G/GB/GiB, T/TB/TiB, P/PB/PiB in any case.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
    let (num, unit) = text.split_at(split);
    let value: f64 = num.parse().ok()?;
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" | "bytes" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        "p" | "pb" | "pib" => 50,
        _ => return None,
    };
    let bytes = value * (1u64 << shift) as f64;
    (bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64).then_some(bytes.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NO_PARENT, RawEntry};

    const OLD: i64 = 1_000_000_000; // 2001
    const NEW: i64 = 1_700_000_000; // 2023
    const CUTOFF: i64 = 1_500_000_000; // 2017

    fn e(name: &str, parent: NodeId, size: u64, is_dir: bool, modified: i64) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified }
    }

    fn sample() -> Tree {
        Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, 0),             // 0
                e("Old", 0, 0, true, OLD),                    // 1: stale as a whole
                e("big.iso", 1, 5000, false, OLD),            // 2
                e("small.txt", 1, 10, false, OLD),            // 3
                e("Mixed", 0, 0, true, OLD),                  // 4: has a new file
                e("Ancient Movie.MKV", 4, 3000, false, OLD),  // 5
                e("fresh.docx", 4, 2000, false, NEW),         // 6
                e("tiny-old.log", 4, 5, false, OLD),          // 7
                e("undated.bin", 0, 9000, false, 0),          // 8
                e("Ünïcode Ölder.mkv", 0, 1500, false, OLD),  // 9
                e("noext", 0, 700, false, NEW),               // 10
            ],
            0,
        )
    }

    #[test]
    fn query_filters() {
        let t = sample();
        let names = |ids: Vec<NodeId>| -> Vec<String> {
            ids.into_iter().map(|id| t.name(id).as_ref().to_string()).collect()
        };
        assert_eq!(names(Query::default().run(&t)), vec![
            "undated.bin",
            "big.iso",
            "Ancient Movie.MKV",
            "fresh.docx",
            "Ünïcode Ölder.mkv",
            "noext",
            "small.txt",
            "tiny-old.log",
        ]);

        let q = Query { min_size: 1000, max_size: Some(5000), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["big.iso", "Ancient Movie.MKV", "fresh.docx", "Ünïcode Ölder.mkv"]);

        let q = Query { include_dirs: true, min_size: 5000, ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["undated.bin", "Old", "Mixed", "big.iso"]);

        let q = Query { modified_before: Some(CUTOFF), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["big.iso", "Ancient Movie.MKV", "Ünïcode Ölder.mkv", "small.txt", "tiny-old.log"]);
        let q = Query { modified_after: Some(CUTOFF), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["fresh.docx", "noext"]);

        let q = Query { extensions: vec!["mkv".into(), ".ISO".into()], include_dirs: true, ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["big.iso", "Ancient Movie.MKV", "Ünïcode Ölder.mkv"]);
        let q = Query { extensions: vec!["(none)".into()], ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["noext"]);

        let q = Query { name_contains: Some("MOVIE".into()), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["Ancient Movie.MKV"]);
        let q = Query { name_contains: Some("ölder".into()), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["Ünïcode Ölder.mkv"]);
        let q = Query { name_contains: Some("old".into()), include_dirs: true, ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["Old", "tiny-old.log"]);

        let q = Query { limit: Some(2), ..Default::default() };
        assert_eq!(names(q.run(&t)), vec!["undated.bin", "big.iso"]);
    }

    #[test]
    fn query_skips_orphans() {
        let t = Tree::build(
            vec![
                e("root", NO_PARENT, 0, true, 0),
                e("f", 0, 5, false, 0),
                e("loop-a", 3, 0, true, 0),
                e("loop-b", 2, 0, true, 0),
                e("lost", 2, 50, false, 0),
            ],
            0,
        );
        assert_eq!(t.orphans, 3);
        assert_eq!(Query::default().run(&t), vec![1]);
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("100MB"), Some(100 << 20));
        assert_eq!(parse_size("100 mb"), Some(100 << 20));
        assert_eq!(parse_size("1.5G"), Some(3 << 29));
        assert_eq!(parse_size("500k"), Some(500 << 10));
        assert_eq!(parse_size("2TiB"), Some(2 << 40));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size(" 7 B "), Some(7));
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("MB"), None);
        assert_eq!(parse_size("10 parsecs"), None);
        assert_eq!(parse_size("-5MB"), None);
        assert_eq!(parse_size("1.2.3"), None);
    }
}
