//! Fast scanner: reads the NTFS master file table ($MFT) of a whole drive. Needs an elevated
//! (administrator) process. LostByte's own single-pass reader ([`super::ntfs`]) runs first;
//! the `ntfs-reader` crate below is the fallback when it fails (or when the environment
//! variable `LOSTBYTE_MFT_READER=ntfs-reader` asks for it).
//!
//! Each MFT record gives a file's name, parent folder record and size, so the whole tree
//! is rebuilt from records without asking Windows about each folder.
//!
//! What counts, and how:
//! - Every live file once, under one name (`best_name`, a Win32 name): a file with several
//!   hard links is counted once, in one of its folders, as Explorer's "size on disk" of the
//!   drive would. WizTree does the same.
//! - Size is the logical size of the unnamed `$DATA` stream. Alternate data streams are
//!   ignored, folders report 0 and get the sum of their contents.
//! - NTFS's own metadata files below record 24 (`$MFT`, `$LogFile`, `$Bitmap`, `$Extend`...)
//!   are listed under the root like ordinary files, because `$MFT` alone can be gigabytes.
//!   `MftChunk::files()` leaves them out, so they are added from the first chunk.
//! - A record whose parent folder is not among the scanned records (on a live volume, a folder
//!   deleted between ntfs-reader's two passes) is counted in `ScanResult::skipped` and left out.
//!
//! Not available: the allocated size ("size on disk"). ntfs-reader 0.6 keeps the non-resident
//! header (`allocated_size`, `compressed_size`) crate-private, and `open_stream` fails on
//! compressed streams, so it cannot be had cheaply here.
//!
//! The scan itself runs on any OS against a flat NTFS image (ntfs-reader's `internals` feature
//! off Windows), which is how the tests below exercise it.

use std::path::Path;

#[cfg(any(windows, test))]
use std::sync::atomic::Ordering;

#[cfg(any(windows, test))]
use rayon::prelude::*;

#[cfg(any(windows, test))]
use ntfs_reader::{FIRST_NORMAL_RECORD, MftScan, NtfsFile, ROOT_RECORD, Volume};

#[cfg(any(windows, test))]
use super::{Method, Progress, ScanError, ScanResult};
#[cfg(any(windows, test))]
use super::records::{FileRecord, RecordTable};

/// Returns the drive letter if `path` is the root of a drive, like `C:\` or `C:`.
pub fn drive_root_letter(path: &Path) -> Option<char> {
    let s = path.to_str()?.trim_end_matches(['\\', '/']);
    let mut chars = s.chars();
    let letter = chars.next()?;
    (letter.is_ascii_alphabetic() && chars.next() == Some(':') && chars.next().is_none())
        .then(|| letter.to_ascii_uppercase())
}

/// Scans the whole volume `letter:`.
#[cfg(windows)]
pub fn scan(letter: char, progress: &Progress) -> Result<ScanResult, ScanError> {
    let built = scan_records(letter, progress)?.into_built();
    Ok(ScanResult { tree: built.tree, method: Method::Mft, skipped: built.skipped })
}

/// Reads the whole volume `letter:` as a record table, for the cache and USN rescans.
#[cfg(windows)]
pub fn scan_records(letter: char, progress: &Progress) -> Result<RecordTable, ScanError> {
    let (device, root) = (format!(r"\\.\{letter}:"), format!("{letter}:\\"));
    if std::env::var("LOSTBYTE_MFT_READER").as_deref() != Ok("ntfs-reader") {
        let opts = super::ntfs::scan_options();
        match super::ntfs::scan_volume(Path::new(&device), &root, progress, &opts) {
            Ok((table, _)) => {
                set_fallback_note(None);
                return Ok(table);
            }
            Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
            Err(e) => {
                progress.found.store(0, Ordering::Relaxed);
                set_fallback_note(Some(format!("LostByte's MFT reader failed ({e}); used ntfs-reader")));
            }
        }
    }
    scan_volume_records(&device, &root, progress)
}

/// Reads the whole volume `letter:` with ntfs-reader only, to compare against.
#[cfg(windows)]
pub fn scan_records_ntfs_reader(letter: char, progress: &Progress) -> Result<RecordTable, ScanError> {
    scan_volume_records(&format!(r"\\.\{letter}:"), &format!("{letter}:\\"), progress)
}

#[cfg(windows)]
static FALLBACK_NOTE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(windows)]
fn set_fallback_note(note: Option<String>) {
    *FALLBACK_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = note;
}

/// Why the last MFT scan fell back to `ntfs-reader`, if it did.
pub fn fallback_note() -> Option<String> {
    #[cfg(windows)]
    return FALLBACK_NOTE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    #[cfg(not(windows))]
    None
}

/// Scans the volume or flat NTFS image at `device` with ntfs-reader; the root is `root_name`.
#[cfg(test)]
fn scan_volume(device: &str, root_name: &str, progress: &Progress) -> Result<ScanResult, ScanError> {
    let built = scan_volume_records(device, root_name, progress)?.into_built();
    Ok(ScanResult { tree: built.tree, method: Method::Mft, skipped: built.skipped })
}

/// Reads every live record of the volume or image at `device` into a [`RecordTable`].
/// A record whose parent folder is not among them is kept; [`RecordTable::build`] skips it.
#[cfg(any(windows, test))]
fn scan_volume_records(device: &str, root_name: &str, progress: &Progress) -> Result<RecordTable, ScanError> {
    let err = |e: ntfs_reader::NtfsReaderError| ScanError::Mft(e.to_string());
    let volume = Volume::new(device).map_err(err)?;
    // Pass 1 (reads the whole $MFT once, indexing folder names) happens here, with no progress.
    let mut scan = MftScan::with_chunk_records(volume, CHUNK_RECORDS).map_err(err)?;

    // Collected by record number, linked when built: a parent can come after its children.
    let mut records = RecordTable::with_capacity(scan.record_count() as usize, ROOT_RECORD, root_name);

    while let Some(chunk) = scan.next_chunk().map_err(err)? {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        // Metadata files below record 24, except the root (already there) and extension records.
        let reserved = chunk.records().start..chunk.records().end.min(FIRST_NORMAL_RECORD);
        let files: Vec<NtfsFile> = reserved
            .filter(|&n| n != ROOT_RECORD)
            .filter_map(|n| chunk.record(n).filter(|f| f.is_used() && !f.is_extension()))
            .chain(chunk.files())
            .collect();
        let parsed: Vec<(u64, FileRecord)> = files.par_iter().filter_map(to_record).collect();
        for (number, record) in parsed {
            // Numbers past MAX_RECORD_NUMBER cannot occur on a real volume; such a record is dropped.
            let _ = records.insert(number, record);
        }
        progress.found.store(records.len() as u64, Ordering::Relaxed);
    }
    Ok(records)
}

/// Records per read: 16 MiB of 1 KiB records, parsed in parallel.
#[cfg(any(windows, test))]
const CHUNK_RECORDS: u64 = 16 * 1024;

#[cfg(any(windows, test))]
fn to_record(file: &NtfsFile) -> Option<(u64, FileRecord)> {
    // One name per file: hard links are counted once, under a Win32 name.
    let name = file.best_name()?;
    if file.number() == ROOT_RECORD {
        return None;
    }
    let is_dir = file.is_directory();
    let size = if is_dir {
        0
    } else {
        // The unnamed stream only: alternate data streams are not counted.
        file.data_streams().find(|s| s.name.is_none()).map_or(0, |s| s.size)
    };
    let si = file.standard_information();
    let modified = si.as_ref().map_or(0, |si| si.modified().unix_timestamp());
    let hidden = si.as_ref().is_some_and(|si| si.file_attributes() & 2 != 0);
    Some((file.number(), FileRecord { name: name.to_string().into(), parent: name.parent_number(), size, is_dir, hidden, modified }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_roots() {
        assert_eq!(drive_root_letter(Path::new("C:\\")), Some('C'));
        assert_eq!(drive_root_letter(Path::new("d:")), Some('D'));
        assert_eq!(drive_root_letter(Path::new("C:\\Users")), None);
        assert_eq!(drive_root_letter(Path::new("")), None);
    }

    #[test]
    fn records_link_children_of_root_and_out_of_order_parents() {
        use super::super::records::tests::rec;
        let mut r = RecordTable::new(ROOT_RECORD, "X:\\");
        r.insert(40, rec("child.txt", 30, 7, false)).unwrap(); // parent comes later
        r.insert(30, rec("dir", ROOT_RECORD, 0, true)).unwrap();
        r.insert(41, rec("top.txt", ROOT_RECORD, 5, false)).unwrap();
        r.insert(42, rec("lost.txt", 999, 3, false)).unwrap(); // parent never seen
        r.insert(43, rec("self", 43, 0, true)).unwrap(); // own parent
        let built = r.build();
        assert_eq!(built.skipped, 2);
        let tree = built.tree;
        assert_eq!(tree.node(tree.root()).size, 12);
        assert_eq!(tree.orphans, 2);
    }

    /// Scans a flat NTFS image named by `LOSTBYTE_NTFS_IMAGE`, made by
    /// `crates/lostbyte-core/tests/make-ntfs-image.sh` (Linux, root, mkntfs + ntfs-3g).
    /// Skipped (passes) when the variable is not set.
    #[test]
    fn scan_ntfs_image() {
        let Ok(image) = std::env::var("LOSTBYTE_NTFS_IMAGE") else {
            eprintln!("LOSTBYTE_NTFS_IMAGE not set; skipping the NTFS image test");
            return;
        };
        let progress = Progress::default();
        let r = scan_volume(&image, "T:\\", &progress).unwrap();
        let t = &r.tree;
        let root = t.root();
        let find = |parent, name: &str| {
            t.children(parent).find(|&c| t.name(c) == name)
                .unwrap_or_else(|| panic!("{name} not found"))
        };
        assert_eq!(r.skipped, 0);
        assert_eq!(t.orphans, 0);
        assert_eq!(progress.found.load(Ordering::Relaxed), t.len() as u64);

        // Files directly in the root (parent record 5) attach.
        assert_eq!(t.node(find(root, "root.txt")).size, 1000);
        // The alternate data stream (50000 bytes) is not counted.
        assert_eq!(t.node(find(root, "ads.txt")).size, 100);
        // Nested folders roll up.
        let docs = find(root, "docs");
        let deep = find(docs, "deep");
        assert_eq!(t.node(deep).size, 2_000_000 + 300);
        assert_eq!(t.node(find(find(deep, "deeper"), "tiny.txt")).size, 300);
        assert!(t.node(find(root, "empty")).is_dir);
        // A file with two hard links is counted once, in one of its folders.
        let links = find(root, "links");
        let in_links = t.children(links).len();
        let in_docs = t.children(docs).filter(|&c| t.name(c) == "shared-hardlink.bin").count();
        assert_eq!(in_links + in_docs, 1);
        assert_eq!(t.node(docs).size + t.node(links).size, 5000 + 2_000_300 + 70_000);
        // NTFS metadata files show up under the root.
        assert!(t.node(find(root, "$MFT")).size > 0);
        let extend = find(root, "$Extend");
        assert!(t.node(extend).is_dir && !t.children(extend).is_empty());

        // The records survive the cache round trip and rebuild to the same tree.
        let table = scan_volume_records(&image, "T:\\", &Progress::default()).unwrap();
        let cache = crate::cache::VolumeCache {
            header: crate::cache::CacheHeader {
                path: "T:\\".into(),
                volume_serial: 0,
                method: Method::Mft,
                saved_at: 0,
                journal: None,
                skipped: 0,
            },
            table,
            links: Vec::new(),
        };
        let back = crate::cache::VolumeCache::decode(&cache.encode()).unwrap();
        let shape = super::super::changes::tests::shape;
        assert_eq!(shape(&back.table.build().tree), shape(t));

        // LostByte's own reader gives the same tree.
        let (own, stats) =
            super::super::ntfs::scan_volume(Path::new(&image), "T:\\", &Progress::default(), &Default::default()).unwrap();
        assert_eq!(stats.corrupt, 0);
        assert_eq!(shape(&own.build().tree), shape(t));

        // Cancelling stops the scan with an error.
        let cancelled = Progress::default();
        cancelled.cancel.store(true, Ordering::Relaxed);
        assert!(matches!(scan_volume(&image, "T:\\", &cancelled), Err(ScanError::Cancelled)));
    }
}
