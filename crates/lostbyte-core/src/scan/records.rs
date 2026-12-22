//! A volume as a table of file records keyed by NTFS record number: the form the cache stores
//! and USN journal changes are applied to. [`RecordTable::build`] turns it into a [`Tree`].
//!
//! [`Tree`] is a flat, size-sorted array that is cheap to build but awkward to edit, so edits
//! go to this table (create, delete, rename, move, resize are single-slot updates: a folder
//! move carries its subtree because children point at their parent's record number) and the
//! tree is rebuilt afterwards. Builds everywhere; only the MFT scanner and the USN reader that
//! fill it are Windows-only.

use std::sync::atomic::{AtomicU64, Ordering};

use rayon::prelude::*;

use crate::tree::{NO_PARENT, NodeId, RawEntry, Tree};

/// The low 48 bits of an NTFS file reference are the record number; the top 16 are the
/// sequence number that changes when a record is reused.
pub const RECORD_NUMBER_MASK: u64 = (1 << 48) - 1;

/// Record numbers at or above this are refused: the table is indexed by record number, and a
/// tree node id is a `u32`, so no real volume gets near it.
pub const MAX_RECORD_NUMBER: u64 = NodeId::MAX as u64 - 1;

/// One file or folder as the volume knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub name: Box<str>,
    /// Record number of the parent folder. The root is its own parent.
    pub parent: u64,
    /// Logical size of the unnamed data stream; 0 for folders.
    pub size: u64,
    pub is_dir: bool,
    /// Windows marks it hidden (`FILE_ATTRIBUTE_HIDDEN`).
    pub hidden: bool,
    /// Last modification time as seconds since the Unix epoch, 0 when unknown.
    pub modified: i64,
}

/// File records indexed by record number. Record numbers on NTFS are dense
/// (`0..record_count`), so a flat vector beats a hash map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordTable {
    slots: Vec<Option<FileRecord>>,
    root: u64,
    live: usize,
}

/// The result of [`RecordTable::build`].
#[derive(Debug)]
pub struct BuiltTree {
    pub tree: Tree,
    /// Records whose parent is not in the table (or is themselves), left out of the tree.
    pub skipped: u64,
    /// Record number of each tree node: `records[node_id]`.
    pub records: Vec<u64>,
}

impl RecordTable {
    /// A table holding only the root folder, record `root`, named `root_name` (like `C:\`).
    pub fn new(root: u64, root_name: &str) -> Self {
        Self::with_capacity(0, root, root_name)
    }

    pub fn with_capacity(capacity: usize, root: u64, root_name: &str) -> Self {
        assert!(root <= MAX_RECORD_NUMBER, "root record number out of range");
        let mut t = RecordTable { slots: Vec::with_capacity(capacity), root, live: 0 };
        let _ = t.insert(root, FileRecord { name: root_name.into(), parent: root, size: 0, is_dir: true, hidden: false, modified: 0 });
        t
    }

    /// A table from records already placed by number; the root slot is replaced.
    pub(crate) fn from_slots(mut slots: Vec<Option<FileRecord>>, root: u64, root_name: &str) -> Self {
        assert!(root <= MAX_RECORD_NUMBER && slots.len() as u64 <= MAX_RECORD_NUMBER + 1, "record number out of range");
        if slots.len() <= root as usize {
            slots.resize_with(root as usize + 1, || None);
        }
        slots[root as usize] = Some(FileRecord { name: root_name.into(), parent: root, size: 0, is_dir: true, hidden: false, modified: 0 });
        let live = slots.par_iter().with_min_len(1 << 16).filter(|s| s.is_some()).count();
        RecordTable { slots, root, live }
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Number of records held, the root included.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn get(&self, number: u64) -> Option<&FileRecord> {
        self.slots.get(usize::try_from(number).ok()?)?.as_ref()
    }

    pub fn get_mut(&mut self, number: u64) -> Option<&mut FileRecord> {
        self.slots.get_mut(usize::try_from(number).ok()?)?.as_mut()
    }

    /// Puts `record` at `number`, returning what was there. Returns `Err(record)` without
    /// storing it when `number` is above [`MAX_RECORD_NUMBER`].
    pub fn insert(&mut self, number: u64, record: FileRecord) -> Result<Option<FileRecord>, FileRecord> {
        if number > MAX_RECORD_NUMBER {
            return Err(record);
        }
        let i = number as usize;
        if i >= self.slots.len() {
            self.slots.resize_with(i + 1, || None);
        }
        let old = self.slots[i].replace(record);
        if old.is_none() {
            self.live += 1;
        }
        Ok(old)
    }

    /// Removes and returns record `number`. The root cannot be removed (returns `None`).
    pub fn remove(&mut self, number: u64) -> Option<FileRecord> {
        if number == self.root {
            return None;
        }
        let old = self.slots.get_mut(usize::try_from(number).ok()?)?.take();
        if old.is_some() {
            self.live -= 1;
        }
        old
    }

    /// All records with their numbers, in record-number order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &FileRecord)> + '_ {
        self.slots.iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|r| (i as u64, r)))
    }

    /// Builds the size tree. The root becomes node 0; every other record is linked to its
    /// parent's node. Records whose parent is missing (or is themselves) are counted in
    /// [`BuiltTree::skipped`]; parent loops end up in [`Tree::orphans`].
    pub fn build(&self) -> BuiltTree {
        let (entries, skipped, records) = self.entries(true);
        BuiltTree { tree: Tree::build(entries, 0), skipped, records }
    }

    /// [`RecordTable::build`] that moves the names into the tree instead of copying them.
    pub fn into_built(mut self) -> BuiltTree {
        let (mut entries, skipped, records) = self.entries(false);
        for (e, &n) in entries.iter_mut().zip(&records) {
            if let Some(r) = self.slots[n as usize].as_mut() {
                e.name = std::mem::take(&mut r.name);
            }
        }
        BuiltTree { tree: Tree::build(entries, 0), skipped, records }
    }

    /// The tree's entries (names copied, or left empty), the skipped count and the record
    /// number of each entry.
    fn entries(&self, names: bool) -> (Vec<RawEntry>, u64, Vec<u64>) {
        let mut index = vec![NO_PARENT; self.slots.len()];
        let mut records = Vec::with_capacity(self.live);
        records.push(self.root);
        index[self.root as usize] = 0;
        for (n, _) in self.iter().filter(|&(n, _)| n != self.root) {
            index[n as usize] = records.len() as NodeId;
            records.push(n);
        }

        let skipped = AtomicU64::new(0);
        let entries: Vec<RawEntry> = records
            .par_iter()
            .with_min_len(4096)
            .enumerate()
            .map(|(i, &n)| {
                let r = self.slots[n as usize].as_ref().expect("listed records exist");
                let parent = if i == 0 {
                    NO_PARENT
                } else {
                    let p = index.get(r.parent as usize).copied().unwrap_or(NO_PARENT);
                    if p == NO_PARENT || p as usize == i {
                        skipped.fetch_add(1, Ordering::Relaxed);
                        NO_PARENT
                    } else {
                        p
                    }
                };
                let name = if names { r.name.clone() } else { Box::default() };
                RawEntry { name, parent, size: r.size, is_dir: r.is_dir, hidden: r.hidden, modified: r.modified }
            })
            .collect();
        (entries, skipped.into_inner(), records)
    }

    /// A table from a finished tree (a folder walk, which has no record numbers): node ids are
    /// used as record numbers, the tree's root as the table's root. Folder sizes are not kept,
    /// they are rolled up again by [`RecordTable::build`].
    pub fn from_tree(tree: &Tree) -> Self {
        if tree.is_empty() {
            return RecordTable::new(0, "");
        }
        let root = tree.root();
        let mut t = RecordTable::with_capacity(tree.len(), root as u64, &tree.name(root));
        for id in 0..tree.len() as NodeId {
            if id == root {
                continue;
            }
            let n = tree.node(id);
            // An orphan keeps pointing at a missing parent, so it stays out of the next build.
            let parent = if n.parent == NO_PARENT { u64::MAX } else { n.parent as u64 };
            let _ = t.insert(id as u64, FileRecord {
                name: tree.name(id).as_ref().into(),
                parent,
                size: if n.is_dir { 0 } else { n.size },
                is_dir: n.is_dir,
                hidden: n.hidden,
                modified: n.modified,
            });
        }
        t
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn rec(name: &str, parent: u64, size: u64, is_dir: bool) -> FileRecord {
        FileRecord { name: name.into(), parent, size, is_dir, hidden: false, modified: 0 }
    }

    #[test]
    fn links_out_of_order_parents_and_skips_missing() {
        let mut t = RecordTable::new(5, "X:\\");
        t.insert(40, rec("child.txt", 30, 7, false)).unwrap(); // inserted before its parent
        t.insert(30, rec("dir", 5, 0, true)).unwrap();
        t.insert(41, rec("top.txt", 5, 5, false)).unwrap();
        t.insert(42, rec("lost.txt", 999, 3, false)).unwrap(); // parent never seen
        t.insert(43, rec("self", 43, 0, true)).unwrap(); // own parent
        assert_eq!(t.len(), 6);
        let b = t.build();
        assert_eq!(b.skipped, 2);
        assert_eq!(b.records[0], 5);
        let tree = &b.tree;
        assert_eq!(tree.root(), 0);
        assert_eq!(tree.node(0).size, 12);
        assert_eq!(tree.orphans, 2);
        let dir = tree.children(0).find(|&c| tree.name(c) == "dir").unwrap();
        assert_eq!(b.records[dir as usize], 30);
        assert_eq!(tree.path(tree.children(dir).start), format!("X:\\dir{}child.txt", std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn into_built_matches_build() {
        let mut t = RecordTable::new(5, "X:\\");
        for n in 6..2000u64 {
            let parent = if n % 50 == 0 { 7777 } else if n % 4 == 0 { 5 } else { n - n % 4 };
            t.insert(n, rec(&format!("r{n}"), parent, n, n % 4 == 0)).unwrap();
        }
        let a = t.build();
        let b = t.clone().into_built();
        assert_eq!((a.skipped, &a.records), (b.skipped, &b.records));
        assert_eq!(a.tree.len(), b.tree.len());
        for i in 0..a.tree.len() as NodeId {
            let (x, y) = (a.tree.node(i), b.tree.node(i));
            assert_eq!((a.tree.name(i), x.parent, x.size, x.files), (b.tree.name(i), y.parent, y.size, y.files));
            assert_eq!(a.tree.children(i), b.tree.children(i));
        }
        assert!(a.skipped > 0);
    }

    #[test]
    fn root_cannot_be_removed_and_huge_numbers_are_refused() {
        let mut t = RecordTable::new(5, "X:\\");
        assert!(t.remove(5).is_none());
        assert!(t.insert(MAX_RECORD_NUMBER + 1, rec("x", 5, 1, false)).is_err());
        assert!(t.remove(1 << 60).is_none());
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn from_tree_round_trips() {
        let entries = vec![
            RawEntry { name: "/tmp/x".into(), parent: NO_PARENT, size: 0, is_dir: true, hidden: false, modified: 3 },
            RawEntry { name: "a".into(), parent: 0, size: 0, is_dir: true, hidden: false, modified: 9 },
            RawEntry { name: "f".into(), parent: 1, size: 10, is_dir: false, hidden: false, modified: 7 },
            RawEntry { name: "g".into(), parent: 0, size: 4, is_dir: false, hidden: false, modified: 1 },
        ];
        let tree = Tree::build(entries, 0);
        let again = RecordTable::from_tree(&tree).build().tree;
        assert_eq!(super::super::changes::tests::shape(&tree), super::super::changes::tests::shape(&again));
    }
}
