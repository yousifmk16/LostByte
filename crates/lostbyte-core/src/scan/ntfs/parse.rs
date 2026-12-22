//! Turns raw `$MFT` records into [`FileRecord`]s: one piece of records at a time (pieces are
//! parsed in parallel), then extension records are merged into their base records.

use std::collections::HashMap;

use super::format::*;
use crate::scan::records::{FileRecord, RECORD_NUMBER_MASK};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    rank: u8,
    parent: u64,
    name: Box<str>,
}

/// A base record with an `$ATTRIBUTE_LIST`: its name or data may be in extension records.
#[derive(Debug)]
pub(super) struct Partial {
    seq: u16,
    is_dir: bool,
    hidden: bool,
    modified: i64,
    name: Option<Candidate>,
    size: Option<u64>,
}

/// What an extension record adds to its base record.
#[derive(Debug)]
pub(super) struct Fragment {
    base: u64,
    base_seq: u16,
    name: Option<Candidate>,
    size: Option<u64>,
}

#[derive(Debug, Default)]
pub(super) struct PieceOut {
    pub partials: Vec<(u64, Partial)>,
    pub fragments: Vec<Fragment>,
    pub live: u64,
    pub corrupt: u64,
}

#[derive(Debug)]
enum Parsed {
    Skip,
    Corrupt,
    File(FileRecord),
    Partial(Partial),
    Fragment(Fragment),
}

fn candidate(n: &FileName<'_>) -> Candidate {
    let mut buf = [0u8; 1024];
    Candidate { rank: n.rank(), parent: n.parent_ref & RECORD_NUMBER_MASK, name: decode_name(n.name, &mut buf).into() }
}

#[inline]
fn parse_record(number: u64, rec: &mut [u8]) -> Parsed {
    let Some(h) = record_header(rec) else { return Parsed::Skip };
    if h.flags & RECORD_IN_USE == 0 {
        return Parsed::Skip;
    }
    if !apply_fixups(rec) {
        return Parsed::Corrupt;
    }
    if number == ROOT_RECORD {
        return Parsed::Skip;
    }
    let mut best: Option<FileName<'_>> = None;
    let mut size = None;
    let mut modified = None;
    let mut hidden = false;
    let mut has_list = false;
    for a in attributes(rec, &h) {
        match a.kind {
            ATTR_FILE_NAME => {
                if let Some(n) = a.value().and_then(file_name)
                    && best.is_none_or(|b| n.rank() < b.rank())
                {
                    best = Some(n);
                }
            }
            ATTR_DATA if a.is_unnamed() && size.is_none() => {
                size = if a.non_resident() {
                    a.non_resident_sizes().filter(|&(vcn, _)| vcn == 0).map(|(_, s)| s)
                } else {
                    a.value().map(|v| v.len() as u64)
                };
            }
            ATTR_STANDARD_INFORMATION if modified.is_none() => {
                modified = a.value().and_then(modified_time);
                hidden = a.value().is_some_and(si_hidden);
            }
            ATTR_ATTRIBUTE_LIST => has_list = true,
            _ => {}
        }
    }
    let is_dir = h.flags & RECORD_IS_DIRECTORY != 0;
    if is_dir {
        size = Some(0);
    }
    let name = best.as_ref().map(candidate);
    if h.base_ref != 0 {
        if name.is_none() && size.is_none() {
            return Parsed::Skip;
        }
        let base = h.base_ref & RECORD_NUMBER_MASK;
        return Parsed::Fragment(Fragment { base, base_seq: (h.base_ref >> 48) as u16, name, size });
    }
    let modified = modified.unwrap_or(0);
    if has_list {
        return Parsed::Partial(Partial { seq: h.sequence, is_dir, hidden, modified, name, size });
    }
    match name {
        Some(c) => Parsed::File(FileRecord { name: c.name, parent: c.parent, size: size.unwrap_or(0), is_dir, hidden, modified }),
        None => Parsed::Skip,
    }
}

/// Parses the records in `buf` (record `first` onwards) into `slots`, one slot per record.
pub(super) fn parse_piece(first: u64, buf: &mut [u8], record_size: usize, slots: &mut [Option<FileRecord>]) -> PieceOut {
    let mut out = PieceOut::default();
    for (i, (rec, slot)) in buf.chunks_exact_mut(record_size).zip(slots.iter_mut()).enumerate() {
        let number = first + i as u64;
        match parse_record(number, rec) {
            Parsed::Skip => {}
            Parsed::Corrupt => out.corrupt += 1,
            Parsed::File(f) => {
                *slot = Some(f);
                out.live += 1;
            }
            Parsed::Partial(p) => out.partials.push((number, p)),
            Parsed::Fragment(f) => out.fragments.push(f),
        }
    }
    out
}

/// Merges extension records into their base records and stores the bases that end up with a
/// name. An extension whose base reference names an older use of the record is ignored.
/// Returns how many files were added.
pub(super) fn merge(slots: &mut [Option<FileRecord>], partials: Vec<(u64, Partial)>, fragments: Vec<Fragment>) -> u64 {
    let mut map: HashMap<u64, Partial> = partials.into_iter().collect();
    for f in fragments {
        let Some(p) = map.get_mut(&f.base) else { continue };
        if p.seq != f.base_seq {
            continue;
        }
        if let Some(c) = f.name
            && p.name.as_ref().is_none_or(|b| c.rank < b.rank)
        {
            p.name = Some(c);
        }
        if p.size.is_none() {
            p.size = f.size;
        }
    }
    let mut added = 0;
    for (number, p) in map {
        let (Some(c), Some(slot)) = (p.name, slots.get_mut(number as usize)) else { continue };
        let size = if p.is_dir { 0 } else { p.size.unwrap_or(0) };
        *slot = Some(FileRecord { name: c.name, parent: c.parent, size, is_dir: p.is_dir, hidden: p.hidden, modified: p.modified });
        added += 1;
    }
    added
}

#[cfg(test)]
mod tests {
    use super::super::synth::*;
    use super::*;

    const RS: usize = 1024;
    const T: u64 = UNIX_EPOCH_FILETIME + 1_000 * 10_000_000;

    fn parse_one(number: u64, mut rec: Vec<u8>) -> Parsed {
        parse_record(number, &mut rec)
    }

    fn file(rec: Parsed) -> FileRecord {
        match rec {
            Parsed::File(f) => f,
            other => panic!("not a file: {other:?}"),
        }
    }

    #[test]
    fn valid_record_with_names_and_data() {
        let rec = RecordBuilder::new(RS, 40, 3, RECORD_IN_USE, 0)
            .std_info(T)
            .file_name(file_ref(30, 1), "PROGRA~1.TXT", NS_DOS)
            .file_name(file_ref(30, 1), "Program file.txt", NS_WIN32)
            .file_name(file_ref(31, 1), "hard link.txt", NS_POSIX)
            .data_resident("ads", 200)
            .data_non_resident(123_456)
            .finish();
        let f = file(parse_one(40, rec));
        assert_eq!(f, FileRecord { name: "Program file.txt".into(), parent: 30, size: 123_456, is_dir: false, hidden: false, modified: 1000 });
    }

    #[test]
    fn hidden_attribute_is_read() {
        let rec = RecordBuilder::new(RS, 41, 1, RECORD_IN_USE, 0)
            .std_info_with(T, 0x2 | 0x4)
            .file_name(file_ref(5, 5), "pagefile.sys", NS_WIN32)
            .data_non_resident(4096)
            .finish();
        assert!(file(parse_one(41, rec)).hidden);
        let rec = RecordBuilder::new(RS, 42, 1, RECORD_IN_USE, 0)
            .std_info_with(T, 0x4)
            .file_name(file_ref(5, 5), "system only", NS_WIN32)
            .finish();
        assert!(!file(parse_one(42, rec)).hidden);
    }

    #[test]
    fn posix_beats_dos_and_resident_data_counts() {
        let rec = RecordBuilder::new(RS, 40, 3, RECORD_IN_USE, 0)
            .file_name(file_ref(30, 1), "A~1", NS_DOS)
            .file_name(file_ref(32, 1), "posix", NS_POSIX)
            .data_resident("", 77)
            .finish();
        let f = file(parse_one(40, rec));
        assert_eq!((&*f.name, f.parent, f.size, f.modified), ("posix", 32, 77, 0));
    }

    #[test]
    fn directories_have_no_size_and_later_extents_are_ignored() {
        let dir = RecordBuilder::new(RS, 40, 1, RECORD_IN_USE | RECORD_IS_DIRECTORY, 0)
            .file_name(file_ref(5, 5), "dir", NS_WIN32)
            .data_resident("", 10)
            .finish();
        assert_eq!(file(parse_one(40, dir)).size, 0);
        let later = RecordBuilder::new(RS, 41, 1, RECORD_IN_USE, 0)
            .file_name(file_ref(5, 5), "f", NS_WIN32)
            .non_resident(ATTR_DATA, "", 16, 999, &[0x11, 1, 1])
            .finish();
        assert_eq!(file(parse_one(41, later)).size, 0);
    }

    #[test]
    fn free_unsigned_root_and_torn_records() {
        let rec = || RecordBuilder::new(RS, 40, 1, RECORD_IN_USE, 0).file_name(file_ref(5, 5), "x", NS_WIN32).finish();
        let free = RecordBuilder::new(RS, 40, 1, 0, 0).file_name(file_ref(5, 5), "x", NS_WIN32).finish();
        assert!(matches!(parse_one(40, free), Parsed::Skip));
        assert!(matches!(parse_one(40, vec![0; RS]), Parsed::Skip));
        assert!(matches!(parse_one(ROOT_RECORD, rec()), Parsed::Skip));
        let mut torn = rec();
        torn[1022] ^= 0xFF;
        assert!(matches!(parse_one(40, torn), Parsed::Corrupt));
        let mut bad_usa = rec();
        bad_usa[6] = 9;
        assert!(matches!(parse_one(40, bad_usa), Parsed::Corrupt));
        let mut short = rec();
        short.truncate(600);
        assert!(matches!(parse_one(40, short), Parsed::Corrupt));
    }

    #[test]
    fn truncated_and_huge_attributes_do_not_panic() {
        let base = RecordBuilder::new(RS, 40, 1, RECORD_IN_USE, 0).std_info(T).file_name(file_ref(5, 5), "name", NS_WIN32).finish();
        let first = u16::from_le_bytes([base[20], base[21]]) as usize;
        let edit = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut r = base.clone();
            // Undo the fixups so edits near block ends stay consistent, then reapply.
            assert!(apply_fixups(&mut r));
            f(&mut r);
            protect(&mut r, 9);
            parse_one(40, r)
        };
        // Attribute length past the used size: the walk stops, nothing found.
        assert!(matches!(edit(&|r| r[first + 4..first + 8].copy_from_slice(&u32::MAX.to_le_bytes())), Parsed::Skip));
        // Zero length would loop forever if accepted.
        assert!(matches!(edit(&|r| r[first + 4..first + 8].copy_from_slice(&0u32.to_le_bytes())), Parsed::Skip));
        // Used size bigger than the record, first attribute offset past the end.
        assert!(matches!(edit(&|r| r[24..28].copy_from_slice(&u32::MAX.to_le_bytes())), Parsed::File(_)));
        assert!(matches!(edit(&|r| r[20..22].copy_from_slice(&0xFFF0u16.to_le_bytes())), Parsed::Skip));
        // Value offset and length out of range in $STANDARD_INFORMATION: no time, name still read.
        let f = file(edit(&|r| r[first + 16..first + 20].copy_from_slice(&u32::MAX.to_le_bytes())));
        assert_eq!((&*f.name, f.modified), ("name", 0));
        // A file name length past its value.
        let si_len = u32::from_le_bytes(base[first + 4..first + 8].try_into().unwrap()) as usize;
        let fn_value = first + si_len + 24;
        assert!(matches!(edit(&|r| r[fn_value + 64] = 255), Parsed::Skip));
    }

    #[test]
    fn random_damage_never_panics() {
        let base = RecordBuilder::new(RS, 40, 1, RECORD_IN_USE, 0)
            .std_info(T)
            .file_name(file_ref(5, 5), "some file name.dat", NS_WIN32)
            .attribute_list(file_ref(41, 1))
            .data_non_resident(1 << 30)
            .data_resident("stream", 40)
            .finish();
        let mut rng = Rng::new(7);
        for _ in 0..20_000 {
            let mut r = base.clone();
            apply_fixups(&mut r);
            for _ in 0..1 + rng.below(8) {
                let i = 8 + rng.below(392) as usize;
                r[i] = rng.next_u64() as u8;
            }
            protect(&mut r, 3);
            let _ = parse_one(40, r);
        }
    }

    #[test]
    fn extensions_merge_into_their_base() {
        let stale = RecordBuilder::new(RS, 51, 1, RECORD_IN_USE, file_ref(40, 3))
            .file_name(file_ref(30, 1), "old", NS_WIN32)
            .finish();
        let mut buf = Vec::new();
        buf.extend(RecordBuilder::new(RS, 40, 4, RECORD_IN_USE, 0).std_info(T).attribute_list(file_ref(50, 1)).finish());
        buf.extend(vec![0u8; RS * 9]);
        buf.extend(RecordBuilder::new(RS, 50, 1, RECORD_IN_USE, file_ref(40, 4))
            .file_name(file_ref(30, 1), "big.vhdx", NS_WIN32_AND_DOS)
            .data_non_resident(5 << 30)
            .finish());
        buf.extend(stale);
        buf.extend(RecordBuilder::new(RS, 52, 1, RECORD_IN_USE, file_ref(45, 1)).file_name(file_ref(30, 1), "nobody", NS_WIN32).finish());
        let mut slots = vec![None; 53];
        let out = parse_piece(40, &mut buf, RS, &mut slots[40..]);
        assert_eq!((out.live, out.partials.len(), out.fragments.len()), (0, 1, 3));
        assert_eq!(merge(&mut slots, out.partials, out.fragments), 1);
        assert_eq!(
            slots[40],
            Some(FileRecord { name: "big.vhdx".into(), parent: 30, size: 5 << 30, is_dir: false, hidden: false, modified: 1000 })
        );
        assert_eq!(slots.iter().filter(|s| s.is_some()).count(), 1);
    }
}
