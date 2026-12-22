//! Applying USN change-journal records to a [`RecordTable`]. Portable, so the logic is tested
//! on Linux with synthetic records; `usn.rs` (Windows) reads the real journal into [`Change`]s.
//!
//! Records are read as statements about the file's state at that moment, not as events:
//! "record R is now called N inside folder P", or "record R is gone". Applying them in USN
//! order therefore gives the current state even when NTFS writes several records for one
//! operation, merges reasons into its close record, or when a record is replayed twice
//! (changes that happened during a full scan are replayed on the next rescan).
//!
//! - `FILE_DELETE` removes the record (also for a file created and deleted through one handle).
//! - A record with `RENAME_OLD_NAME` but not `RENAME_NEW_NAME` names where the file *was*:
//!   ignored; the new-name record that follows says where it is.
//! - `HARD_LINK_CHANGE` names the link that was added or removed, not necessarily the one the
//!   table shows (a file is counted once, under one name): it does not move a known file.
//! - Anything else upserts name, parent and the directory flag. A folder move is one update:
//!   its children point at its record number and follow it.
//! - Files that were created or had their default data stream changed are marked, and after
//!   all records are applied their size and time are asked for once each through a callback
//!   (on Windows, `OpenFileById` + `GetFileInformationByHandleEx`).

use std::collections::BTreeMap;

use super::records::{FileRecord, MAX_RECORD_NUMBER, RECORD_NUMBER_MASK, RecordTable};

/// `USN_REASON_*` bits, as in the journal (and `ntfs_reader::Reason`).
pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x0000_0001;
    pub const DATA_EXTEND: u32 = 0x0000_0002;
    pub const DATA_TRUNCATION: u32 = 0x0000_0004;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const BASIC_INFO_CHANGE: u32 = 0x0000_8000;
    pub const HARD_LINK_CHANGE: u32 = 0x0001_0000;
    pub const COMPRESSION_CHANGE: u32 = 0x0002_0000;
    pub const CLOSE: u32 = 0x8000_0000;
    /// Changes after which a file's size has to be read again.
    pub const DATA: u32 = DATA_OVERWRITE | DATA_EXTEND | DATA_TRUNCATION;
}

/// `FILE_ATTRIBUTE_DIRECTORY`.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// `FILE_ATTRIBUTE_HIDDEN`.
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;

/// One journal record, reduced to what the table needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub usn: i64,
    /// File reference of the file (record number in the low 48 bits, sequence above).
    pub file_ref: u64,
    /// File reference of the folder that held the file at the change.
    pub parent_ref: u64,
    /// `reason::*` bits.
    pub reason: u32,
    /// `FILE_ATTRIBUTE_*` bits at the change.
    pub attributes: u32,
    /// The file's own name, without its folder.
    pub name: Box<str>,
    /// When the change happened, seconds since the Unix epoch.
    pub timestamp: i64,
}

/// Size and time of a file, as read from the live volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub size: u64,
    pub modified: i64,
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyStats {
    /// Journal records looked at.
    pub records: u64,
    pub created: u64,
    pub deleted: u64,
    /// Renamed or moved (one count per record that changed name or folder).
    pub moved: u64,
    /// Files whose size was read again.
    pub refreshed: u64,
    /// Files whose size could not be read (gone again, access denied): they keep their old size.
    pub refresh_failed: u64,
    /// Records ignored: record number out of range, or the root itself.
    pub ignored: u64,
}

/// Applies `changes` (oldest first) to `table`. `stat` is asked once per created or changed
/// file, with the file's full reference, after all changes are in.
pub fn apply(
    table: &mut RecordTable,
    changes: &[Change],
    stat: &mut dyn FnMut(u64) -> Option<FileStat>,
) -> ApplyStats {
    let mut stats = ApplyStats::default();
    // record number -> latest full reference, for files whose size has to be read again.
    let mut dirty: BTreeMap<u64, u64> = BTreeMap::new();

    for c in changes {
        stats.records += 1;
        let number = c.file_ref & RECORD_NUMBER_MASK;
        let parent = c.parent_ref & RECORD_NUMBER_MASK;
        if number > MAX_RECORD_NUMBER || number == table.root() {
            stats.ignored += 1;
            continue;
        }
        if c.reason & reason::FILE_DELETE != 0 {
            if table.remove(number).is_some() {
                stats.deleted += 1;
            }
            dirty.remove(&number);
            continue;
        }
        if c.reason & reason::RENAME_OLD_NAME != 0 && c.reason & reason::RENAME_NEW_NAME == 0 {
            continue;
        }

        let is_dir = c.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let created = c.reason & reason::FILE_CREATE != 0;
        let data_changed = c.reason & reason::DATA != 0;
        match table.get_mut(number) {
            Some(r) => {
                let link_only = c.reason & reason::HARD_LINK_CHANGE != 0
                    && c.reason & (reason::RENAME_NEW_NAME | reason::FILE_CREATE) == 0;
                if !link_only && (*r.name != *c.name || r.parent != parent) {
                    r.name = c.name.clone();
                    r.parent = parent;
                    stats.moved += 1;
                }
                r.is_dir = is_dir;
                r.hidden = c.attributes & FILE_ATTRIBUTE_HIDDEN != 0;
                if is_dir {
                    r.size = 0;
                } else if created || data_changed {
                    r.modified = c.timestamp;
                    if created {
                        // A reused record whose delete was missed: the old size means nothing.
                        r.size = 0;
                    }
                    dirty.insert(number, c.file_ref);
                }
            }
            None => {
                let record = FileRecord { name: c.name.clone(), parent, size: 0, is_dir, hidden: c.attributes & FILE_ATTRIBUTE_HIDDEN != 0, modified: c.timestamp };
                if table.insert(number, record).is_ok() {
                    stats.created += 1;
                    if !is_dir {
                        dirty.insert(number, c.file_ref);
                    }
                }
            }
        }
    }

    for (number, file_ref) in dirty {
        let Some(r) = table.get_mut(number) else { continue };
        if r.is_dir {
            continue;
        }
        match stat(file_ref) {
            Some(s) => {
                r.size = s.size;
                if s.modified != 0 {
                    r.modified = s.modified;
                }
                stats.refreshed += 1;
            }
            None => stats.refresh_failed += 1,
        }
    }
    stats
}

#[cfg(test)]
pub(crate) mod tests {
    use super::reason::*;
    use super::*;
    use crate::scan::records::tests::rec;
    use crate::tree::{NodeId, Tree};
    use std::collections::HashMap;

    /// A tree as a sorted list of (path, size, files, is_dir), for comparing two builds.
    pub(crate) fn shape(t: &Tree) -> Vec<(String, u64, u64, bool)> {
        let mut v: Vec<_> = (0..t.len() as NodeId)
            .filter(|&i| i == t.root() || t.ancestors(i).last() == Some(t.root()))
            .map(|i| {
                let n = t.node(i);
                (t.path(i), n.size, u64::from(n.files), n.is_dir)
            })
            .collect();
        v.sort();
        v
    }

    const SEQ: u64 = 3 << 48;

    fn ch(file: u64, parent: u64, reason: u32, dir: bool, name: &str) -> Change {
        Change {
            usn: 0,
            file_ref: SEQ | file,
            parent_ref: SEQ | parent,
            reason,
            attributes: if dir { FILE_ATTRIBUTE_DIRECTORY } else { 0x20 },
            name: name.into(),
            timestamp: 1_700_000_000,
        }
    }

    /// X:\ (5) with docs (30) > deep (31) > a.bin (40, 100); docs\b.txt (41, 20); top.txt (42, 5).
    fn sample() -> RecordTable {
        let mut t = RecordTable::new(5, "X:\\");
        for (n, r) in [
            (30, rec("docs", 5, 0, true)),
            (31, rec("deep", 30, 0, true)),
            (40, rec("a.bin", 31, 100, false)),
            (41, rec("b.txt", 30, 20, false)),
            (42, rec("top.txt", 5, 5, false)),
        ] {
            t.insert(n, r).unwrap();
        }
        t
    }

    fn sizes(map: &[(u64, u64)]) -> impl FnMut(u64) -> Option<FileStat> + '_ {
        let m: HashMap<u64, u64> = map.iter().copied().collect();
        move |r| m.get(&(r & RECORD_NUMBER_MASK)).map(|&size| FileStat { size, modified: 0 })
    }

    /// (path, size) of every node, with paths spelled the Windows way on every OS.
    fn paths(t: &RecordTable) -> Vec<(String, u64)> {
        shape(&t.build().tree)
            .into_iter()
            .map(|(p, s, _, _)| (p.replace(std::path::MAIN_SEPARATOR, "\\"), s))
            .collect()
    }

    #[test]
    fn create_then_size_is_read() {
        let mut t = sample();
        let changes = [
            ch(50, 31, FILE_CREATE, false, "new.mkv"),
            ch(50, 31, FILE_CREATE | DATA_EXTEND, false, "new.mkv"),
            ch(50, 31, FILE_CREATE | DATA_EXTEND | CLOSE, false, "new.mkv"),
            ch(51, 5, FILE_CREATE | CLOSE, true, "newdir"),
        ];
        let mut calls = 0;
        let mut stat = |r: u64| {
            calls += 1;
            assert_eq!(r, SEQ | 50, "full reference is passed");
            Some(FileStat { size: 1000, modified: 42 })
        };
        let s = apply(&mut t, &changes, &mut stat);
        assert_eq!(calls, 1, "one lookup per file however many records");
        assert_eq!((s.created, s.refreshed, s.records), (2, 1, 4));
        assert_eq!(t.get(50).unwrap().modified, 42);
        let b = t.build();
        assert_eq!(b.tree.node(0).size, 1125);
        assert!(paths(&t).contains(&("X:\\docs\\deep\\new.mkv".into(), 1000)));
        assert!(paths(&t).contains(&("X:\\newdir".into(), 0)));
    }

    #[test]
    fn delete_including_create_and_delete_in_one_handle() {
        let mut t = sample();
        let changes = [
            ch(42, 5, FILE_DELETE | CLOSE, false, "top.txt"),
            ch(60, 5, FILE_CREATE, false, "tmp"),
            ch(60, 5, FILE_CREATE | DATA_EXTEND | FILE_DELETE | CLOSE, false, "tmp"),
            ch(99, 5, FILE_DELETE | CLOSE, false, "never-seen"),
        ];
        let s = apply(&mut t, &changes, &mut |_| panic!("nothing left to size"));
        assert_eq!((s.created, s.deleted), (1, 2));
        assert!(t.get(42).is_none() && t.get(60).is_none());
        assert_eq!(t.build().tree.node(0).size, 120);
    }

    #[test]
    fn rename_and_move_of_a_file() {
        let mut t = sample();
        let changes = [
            ch(41, 30, RENAME_OLD_NAME, false, "b.txt"),
            ch(41, 31, RENAME_NEW_NAME, false, "c.txt"),
            ch(41, 31, RENAME_NEW_NAME | CLOSE, false, "c.txt"),
        ];
        let s = apply(&mut t, &changes, &mut |_| panic!("a rename does not resize"));
        assert_eq!(s.moved, 1);
        let p = paths(&t);
        assert!(p.contains(&("X:\\docs\\deep\\c.txt".into(), 20)));
        assert!(p.contains(&("X:\\docs\\deep".into(), 120)));
        assert!(!p.iter().any(|(p, _)| p.ends_with("b.txt")));
    }

    #[test]
    fn directory_move_carries_children() {
        let mut t = sample();
        let changes = [
            ch(52, 5, FILE_CREATE | CLOSE, true, "archive"),
            ch(31, 30, RENAME_OLD_NAME, true, "deep"),
            ch(31, 52, RENAME_NEW_NAME | CLOSE, true, "deep-moved"),
        ];
        apply(&mut t, &changes, &mut |_| None);
        let p = paths(&t);
        assert!(p.contains(&("X:\\archive\\deep-moved\\a.bin".into(), 100)));
        assert!(p.contains(&("X:\\archive".into(), 100)));
        assert!(p.contains(&("X:\\docs".into(), 20)));
    }

    #[test]
    fn resize_reads_the_new_size_and_failures_keep_the_old() {
        let mut t = sample();
        let changes = [
            ch(40, 31, DATA_TRUNCATION | DATA_EXTEND | CLOSE, false, "a.bin"),
            ch(41, 30, DATA_OVERWRITE | CLOSE, false, "b.txt"),
            ch(42, 5, BASIC_INFO_CHANGE | CLOSE, false, "top.txt"),
        ];
        let lookup = [(40, 7)];
        let s = apply(&mut t, &changes, &mut sizes(&lookup));
        assert_eq!((s.refreshed, s.refresh_failed), (1, 1));
        assert_eq!(t.get(40).unwrap().size, 7);
        assert_eq!(t.get(41).unwrap().size, 20);
        assert_eq!(t.build().tree.node(0).size, 32);
    }

    #[test]
    fn remove_dir_all_through_deleted_folder() {
        // Windows renames a directory being removed into $Extend\$Deleted (record 11 here),
        // deletes its children, then the directory under a random name.
        let mut t = sample();
        t.insert(11, rec("$Extend", 5, 0, true)).unwrap();
        t.insert(12, rec("$Deleted", 11, 0, true)).unwrap();
        let changes = [
            ch(31, 30, RENAME_OLD_NAME, true, "deep"),
            ch(31, 12, RENAME_NEW_NAME, true, "02BD0000000002033008E7C5"),
            ch(40, 31, FILE_DELETE | CLOSE, false, "a.bin"),
            ch(31, 12, FILE_DELETE | CLOSE, true, "02BD0000000002033008E7C5"),
        ];
        apply(&mut t, &changes, &mut |_| None);
        let b = t.build();
        assert_eq!((b.skipped, b.tree.orphans), (0, 0));
        assert_eq!(b.tree.node(0).size, 25);
    }

    #[test]
    fn hard_link_change_does_not_move_a_known_file() {
        let mut t = sample();
        apply(&mut t, &[ch(41, 5, HARD_LINK_CHANGE | CLOSE, false, "other-link.txt")], &mut |_| None);
        assert_eq!(&*t.get(41).unwrap().name, "b.txt");
    }

    #[test]
    fn root_and_out_of_range_records_are_ignored() {
        let mut t = sample();
        let s = apply(
            &mut t,
            &[ch(5, 5, FILE_DELETE | CLOSE, true, "."), ch(MAX_RECORD_NUMBER + 1, 5, FILE_CREATE, false, "x")],
            &mut |_| None,
        );
        assert_eq!(s.ignored, 2);
        assert_eq!(t.len(), 6);
    }

    #[test]
    fn replaying_changes_is_harmless() {
        let changes = [
            ch(52, 5, FILE_CREATE | CLOSE, true, "archive"),
            ch(31, 52, RENAME_NEW_NAME | CLOSE, true, "deep"),
            ch(53, 52, FILE_CREATE | DATA_EXTEND | CLOSE, false, "z.zip"),
            ch(42, 5, FILE_DELETE | CLOSE, false, "top.txt"),
        ];
        let lookup = [(53, 9)];
        let mut once = sample();
        apply(&mut once, &changes, &mut sizes(&lookup));
        let mut twice = once.clone();
        apply(&mut twice, &changes, &mut sizes(&lookup));
        assert_eq!(paths(&once), paths(&twice));
    }

    /// Applying changes and rebuilding gives the same tree as building the final state fresh.
    #[test]
    fn rebuild_matches_fresh_build() {
        let mut t = sample();
        let changes = [
            ch(52, 5, FILE_CREATE | CLOSE, true, "archive"),
            ch(31, 52, RENAME_NEW_NAME | CLOSE, true, "deep"),
            ch(53, 52, FILE_CREATE | DATA_EXTEND | CLOSE, false, "z.zip"),
            ch(41, 30, RENAME_NEW_NAME | CLOSE, false, "renamed.txt"),
            ch(42, 5, FILE_DELETE | CLOSE, false, "top.txt"),
            ch(40, 31, DATA_EXTEND | CLOSE, false, "a.bin"),
        ];
        let lookup = [(53, 9), (40, 1000)];
        apply(&mut t, &changes, &mut sizes(&lookup));

        let mut fresh = RecordTable::new(5, "X:\\");
        for (n, r) in [
            (52, rec("archive", 5, 0, true)),
            (30, rec("docs", 5, 0, true)),
            (31, rec("deep", 52, 0, true)),
            (40, rec("a.bin", 31, 1000, false)),
            (41, rec("renamed.txt", 30, 20, false)),
            (53, rec("z.zip", 52, 9, false)),
        ] {
            fresh.insert(n, r).unwrap();
        }
        assert_eq!(shape(&t.build().tree), shape(&fresh.build().tree));
        assert_eq!(t.build().tree.node(0).size, 1029);
    }
}
