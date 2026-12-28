//! The change journal of an NTFS drive as every user may read it: without administrator rights
//! Windows leaves out the names, but tells which folder each change was in.
//! [`rescan`] lists those folders again instead of walking the whole drive.
//!
//! A file that a program keeps open while it grows gets its new size once it is closed: the
//! journal has one record for all that is written until then.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::records::RECORD_NUMBER_MASK;
use super::usn::{RescanOutcome, Rescanned, volume_serial};
use super::{Method, Progress, ScanError, ScanResult, relist, walk};
use crate::cache::{JournalState, VolumeCache};

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
const FSCTL_READ_UNPRIVILEGED_USN_JOURNAL: u32 = 0x0009_03ab;
const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;
const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
const ERROR_JOURNAL_ENTRY_DELETED: u32 = 1181;

/// Changes that a scan does not show: named streams, rights, extended attributes, object ids.
const UNSEEN: u32 = 0x10 | 0x20 | 0x40 | 0x400 | 0x800 | 0x4000 | 0x8_0000 | 0x20_0000 | 0x8000_0000;

/// With more changed folders than this, walking the whole drive is about as fast.
const MAX_FOLDERS: usize = 60_000;

struct Volume(HANDLE);

impl Drop for Volume {
    fn drop(&mut self) {
        // SAFETY: opened in `open` and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn why(code: u32) -> String {
    match code {
        ERROR_JOURNAL_NOT_ACTIVE | ERROR_JOURNAL_DELETE_IN_PROGRESS => "the volume has no change journal".into(),
        ERROR_JOURNAL_ENTRY_DELETED => "the change journal has wrapped since the last scan".into(),
        c => format!("change journal: error {c}"),
    }
}

impl Volume {
    fn open(letter: char) -> Result<Volume, String> {
        let path: Vec<u16> = format!(r"\\.\{letter}:").encode_utf16().chain([0]).collect();
        // SAFETY: `path` is NUL-terminated. The right to pass through is all that is asked for.
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_TRAVERSE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE { Err(why(unsafe { GetLastError() })) } else { Ok(Volume(h)) }
    }

    /// Sends `code` with `input` and returns how many bytes of `out` were filled.
    fn ask(&self, code: u32, input: &[u64], out: &mut [u64]) -> Result<usize, String> {
        let mut got = 0u32;
        // SAFETY: both buffers are given with their size in bytes.
        let ok = unsafe {
            DeviceIoControl(
                self.0,
                code,
                input.as_ptr().cast(),
                size_of_val(input) as u32,
                out.as_mut_ptr().cast(),
                size_of_val(out) as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { Err(why(unsafe { GetLastError() })) } else { Ok((got as usize).min(size_of_val(out))) }
    }

    /// The oldest record still there, and where the journal ends now.
    fn journal(&self) -> Result<(i64, JournalState), String> {
        // USN_JOURNAL_DATA_V0: id, first USN, next USN, and four fields that are not needed.
        let mut d = [0u64; 8];
        if self.ask(FSCTL_QUERY_USN_JOURNAL, &[], &mut d)? < 24 {
            return Err("change journal: short answer".into());
        }
        Ok((d[1] as i64, JournalState { journal_id: d[0], next_usn: d[2] as i64 }))
    }
}

/// Where the journal of `letter:` ends now. Taken before a walk, so that the next [`rescan`]
/// also sees what changed while the walk ran.
pub fn current_position(letter: char) -> Result<JournalState, String> {
    Ok(Volume::open(letter)?.journal()?.1)
}

/// Goes through one answer of the journal: hands the folder of each change that a scan shows to
/// `changed` and returns the USN to go on from with the number of records. `None` when the
/// answer makes no sense.
fn read_page(page: &[u8], changed: &mut dyn FnMut(u64)) -> Option<(i64, u64)> {
    let word = |at: usize| Some(u32::from_le_bytes(page.get(at..at + 4)?.try_into().ok()?));
    let long = |at: usize| Some(u64::from_le_bytes(page.get(at..at + 8)?.try_into().ok()?));
    let next = long(0)? as i64;
    let (mut at, mut count) = (8, 0);
    while at < page.len() {
        // USN_RECORD_V2: length 0, major version 4, file 8, folder 16, reason 40.
        let len = word(at)? as usize;
        if len < 60 || !len.is_multiple_of(8) || at + len > page.len() || word(at + 4)? & 0xffff != 2 {
            return None;
        }
        if word(at + 40)? & !UNSEEN != 0 {
            changed(long(at + 16)? & RECORD_NUMBER_MASK);
        }
        count += 1;
        at += len;
    }
    Some((next, count))
}

/// The folders in which something changed since `from`, the number of records, and where the
/// journal ends.
fn changed_since(letter: char, from: JournalState, progress: &Progress) -> Result<(HashSet<u64>, u64, JournalState), String> {
    let volume = Volume::open(letter)?;
    let (first, end) = volume.journal()?;
    if end.journal_id != from.journal_id {
        return Err("the change journal was recreated since the last scan".into());
    }
    if from.next_usn < first || from.next_usn > end.next_usn {
        return Err("the change journal has wrapped since the last scan".into());
    }
    let mut buffer = vec![0u64; 1 << 17];
    let (mut folders, mut records, mut at) = (HashSet::new(), 0, from.next_usn);
    let mut last = u64::MAX;
    while at < end.next_usn && !progress.cancel.load(std::sync::atomic::Ordering::Relaxed) {
        // READ_USN_JOURNAL_DATA_V0: start, all reasons and not only on close, no waiting, id.
        let got = volume.ask(FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, &[at as u64, 0xffff_ffff, 0, 0, from.journal_id], &mut buffer)?;
        // SAFETY: any bytes are valid u8, and `got` is at most the size of the buffer.
        let page = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), got) };
        let read = read_page(page, &mut |folder| {
            if folder != last {
                folders.insert(folder);
                last = folder;
            }
        });
        let Some((next, count)) = read.filter(|&(next, _)| next > at) else {
            return Err("change journal: unknown records".into());
        };
        records += count;
        at = next;
        if folders.len() > MAX_FOLDERS {
            return Err("too many changes since the last scan".into());
        }
    }
    Ok((folders, records, JournalState { journal_id: from.journal_id, next_usn: at }))
}

/// Brings `cache`, a saved walk of all of `letter:`, up to date. On [`RescanOutcome::Updated`],
/// `cache` holds the new records and journal position; save it. Otherwise it is of no more use.
pub fn rescan(letter: char, cache: &mut VolumeCache, progress: &Progress) -> Result<RescanOutcome, ScanError> {
    let start = Instant::now();
    let need = |why: String| Ok(RescanOutcome::NeedsFullScan(why));
    let Some(from) = cache.header.journal.filter(|_| cache.header.method == Method::Walk) else {
        return need("the cache has no journal position".into());
    };
    if volume_serial(letter) != Some(cache.header.volume_serial) {
        return need("a different volume is mounted at this letter".into());
    }
    let (mut folders, records, position) = match changed_since(letter, from, progress) {
        Ok(c) => c,
        Err(e) => return need(e),
    };
    let root = cache.table.root();
    // The page file is there, and the journal does not tell when Windows changes its size.
    folders.insert(root);
    let list = |path: &str, number: u64| walk::list_again(Path::new(path), number, number == root);
    let stats = relist::apply(&mut cache.table, &mut cache.links, &folders, &list, &progress.cancel);
    let Some(mut stats) = stats else { return Err(ScanError::Cancelled) };
    stats.records = records;
    let journal_time = start.elapsed();

    let build_start = Instant::now();
    let built = cache.table.build();
    cache.header.journal = Some(position);
    cache.header.saved_at = crate::cache::now();
    let result = ScanResult { tree: built.tree, method: Method::Walk, skipped: cache.header.skipped };
    Ok(RescanOutcome::Updated(Rescanned { result, stats, journal_time, build_time: build_start.elapsed() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(folder: u64, reason: u32, name: usize) -> Vec<u8> {
        let len = (60 + name).next_multiple_of(8);
        let mut r = vec![0u8; len];
        r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        r[4..6].copy_from_slice(&2u16.to_le_bytes());
        r[16..24].copy_from_slice(&folder.to_le_bytes());
        r[40..44].copy_from_slice(&reason.to_le_bytes());
        r
    }

    #[test]
    fn a_page_gives_the_folders_of_changes_that_show() {
        let mut page = 900i64.to_le_bytes().to_vec();
        page.extend(record(5 | 3 << 48, 0x100, 10));
        page.extend(record(6, 0x800, 0));
        page.extend(record(7, 0x8000_0001, 0));
        let mut got = Vec::new();
        assert_eq!(read_page(&page, &mut |f| got.push(f)), Some((900, 3)));
        assert_eq!(got, [5, 7]);
        for cut in [0, 7, 9, 60, page.len() - 1] {
            assert_eq!(read_page(&page[..cut], &mut |_| {}), None, "cut at {cut}");
        }
        let mut wrong = page.clone();
        wrong[12] = 3;
        assert_eq!(read_page(&wrong, &mut |_| {}), None, "another version");
        wrong[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(read_page(&wrong, &mut |_| {}), None, "a record without a length");
    }

    #[test]
    fn a_position_that_cannot_be_right_is_refused() {
        let letter = std::env::temp_dir().to_string_lossy().chars().next().unwrap();
        let Ok(now) = current_position(letter) else { return };
        let p = Progress::default();
        assert!(changed_since(letter, now, &p).is_ok());
        assert!(changed_since(letter, JournalState { journal_id: now.journal_id ^ 1, ..now }, &p).is_err());
        assert!(changed_since(letter, JournalState { next_usn: i64::MAX, ..now }, &p).is_err());
        assert!(changed_since(letter, JournalState { next_usn: -1, ..now }, &p).is_err());
    }
}
