//! Instant rescans from the NTFS USN change journal (Windows, administrator).
//!
//! A full MFT scan saves its records together with the journal's id and next USN
//! (`cache::JournalState`, taken *before* the scan, so changes made during it are replayed).
//! [`rescan`] then reads only the journal records written since, applies them to the cached
//! records (`changes::apply`), reads the size of each created or changed file by its id, and
//! rebuilds the tree. When the journal cannot vouch for the gap (it was recreated, it wrapped
//! past the saved USN, it is off, or the process is not elevated) it says so with
//! [`RescanOutcome::NeedsFullScan`] and the caller scans again.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ntfs_reader::{HistorySize, Journal, JournalOptions, JournalPosition, NextUsn, NtfsReaderError, Reason, Volume};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_STANDARD_INFO, FileBasicInfo, FileIdType, FileStandardInfo, GetFileInformationByHandleEx,
    GetVolumeInformationW, OPEN_EXISTING, OpenFileById,
};

use super::changes::{self, ApplyStats, Change, FileStat};
use super::{Method, Progress, ScanError, ScanResult};
use crate::cache::{JournalState, VolumeCache};

/// More journal records than this and a full MFT scan is about as fast: give up.
pub const MAX_CHANGES: usize = 4_000_000;

/// Bytes per journal read; bigger means fewer system calls.
const READ_BUFFER: usize = 1 << 20;

/// The result of [`rescan`].
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum RescanOutcome {
    /// The cache was brought up to date; its header holds the new journal position.
    Updated(Rescanned),
    /// The journal cannot be used; the reason is for the status line.
    NeedsFullScan(String),
}

#[derive(Debug)]
pub struct Rescanned {
    pub result: ScanResult,
    pub stats: ApplyStats,
    /// Time spent reading the journal and sizing files.
    pub journal_time: Duration,
    /// Time spent rebuilding the tree.
    pub build_time: Duration,
}

/// Brings `cache` (a cached MFT scan of `letter:`) up to date from the USN journal and
/// rebuilds the tree. On [`RescanOutcome::Updated`], `cache` holds the new records and journal
/// position; save it. On `NeedsFullScan`, `cache` is unchanged.
pub fn rescan(letter: char, cache: &mut VolumeCache, progress: &Progress) -> Result<RescanOutcome, ScanError> {
    let need = |why: &str| Ok(RescanOutcome::NeedsFullScan(why.to_string()));
    let letter = letter.to_ascii_uppercase();
    if cache.header.method != Method::Mft {
        return need("the cached scan was a folder walk");
    }
    let Some(saved) = cache.header.journal else { return need("the cache has no journal position") };
    if !crate::elevation::is_elevated() {
        return need("not running as administrator");
    }
    let serial = volume_serial(letter);
    if cache.header.volume_serial != 0 && serial.is_some_and(|s| s != cache.header.volume_serial) {
        return need("a different volume is mounted at this letter");
    }
    let Some(opener) = VolumeHint::open(letter) else {
        return need("cannot open the volume handle to read file sizes");
    };

    let start = Instant::now();
    let volume = match Volume::new(device(letter)) {
        Ok(v) => v,
        Err(e) => return need(&format!("cannot open the volume: {e}")),
    };
    let options = JournalOptions {
        reason_mask: Reason::ALL,
        next_usn: NextUsn::Custom(JournalPosition { journal_id: saved.journal_id, usn: saved.next_usn }),
        max_history_size: HistorySize::Limited(0),
    };
    let mut journal = match Journal::new(volume, options) {
        Ok(j) => j,
        Err(e) => return need(&journal_error(&e)),
    };
    if saved.next_usn < journal.first_usn() {
        return need("the change journal has wrapped since the last scan");
    }

    let mut list: Vec<Change> = Vec::new();
    loop {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let page = match journal.read_sized(READ_BUFFER) {
            Ok(p) => p,
            Err(e) => return need(&journal_error(&e)),
        };
        list.extend(page.records.iter().map(|r| Change {
            usn: r.usn,
            file_ref: r.file_id.as_reference().unwrap_or(u64::MAX),
            parent_ref: r.parent_id.as_reference().unwrap_or(u64::MAX),
            reason: r.reason.bits(),
            attributes: r.file_attributes,
            name: r.name.to_string_lossy().into(),
            timestamp: r.timestamp.unix_timestamp(),
        }));
        if list.len() > MAX_CHANGES {
            return need("too many changes since the last scan");
        }
        if page.caught_up {
            break;
        }
    }
    if progress.cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    let position = journal.position();

    let stats = changes::apply(&mut cache.table, &list, &mut |file_ref| opener.stat(file_ref));
    let journal_time = start.elapsed();

    let build_start = Instant::now();
    let built = cache.table.build();
    let build_time = build_start.elapsed();

    cache.header.journal = Some(JournalState { journal_id: position.journal_id, next_usn: position.usn });
    cache.header.saved_at = crate::cache::now();
    cache.header.skipped = built.skipped;
    if let Some(s) = serial {
        cache.header.volume_serial = s;
    }
    let result = ScanResult { tree: built.tree, method: Method::Mft, skipped: built.skipped };
    Ok(RescanOutcome::Updated(Rescanned { result, stats, journal_time, build_time }))
}

/// Where the journal of `letter:` ends now. Taken just before a full scan, so the next
/// [`rescan`] replays anything that changed while the scan ran.
pub fn current_position(letter: char) -> Result<JournalState, String> {
    let volume = Volume::new(device(letter)).map_err(|e| e.to_string())?;
    let options = JournalOptions { max_history_size: HistorySize::Limited(0), ..JournalOptions::default() };
    let journal = Journal::new(volume, options).map_err(|e| journal_error(&e))?;
    let p = journal.position();
    Ok(JournalState { journal_id: p.journal_id, next_usn: p.usn })
}

/// The serial number of the volume mounted at `letter:`.
pub fn volume_serial(letter: char) -> Option<u64> {
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    let mut serial = 0u32;
    // SAFETY: `root` is NUL-terminated; the buffers we do not want are null with size 0.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    (ok != 0).then_some(u64::from(serial))
}

fn device(letter: char) -> String {
    format!(r"\\.\{letter}:")
}

fn journal_error(e: &NtfsReaderError) -> String {
    match e {
        NtfsReaderError::JournalIdMismatch => "the change journal was recreated since the last scan".into(),
        NtfsReaderError::JournalEntryDeleted => "the change journal has wrapped since the last scan".into(),
        NtfsReaderError::JournalNotActive => "the volume has no change journal".into(),
        NtfsReaderError::AccessDenied => "access to the change journal was denied".into(),
        other => format!("change journal: {other}"),
    }
}

/// An open handle on the volume's root folder, used as the hint for `OpenFileById`.
struct VolumeHint(HANDLE);

impl VolumeHint {
    fn open(letter: char) -> Option<VolumeHint> {
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        // SAFETY: `root` is NUL-terminated; the handle is closed in Drop.
        let h = unsafe {
            CreateFileW(
                root.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        (h != INVALID_HANDLE_VALUE).then_some(VolumeHint(h))
    }

    /// Size and last-write time of the file with reference `file_ref`, read through a handle
    /// opened by id (attributes only, so it works on files others have open).
    fn stat(&self, file_ref: u64) -> Option<FileStat> {
        let desc = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: file_ref as i64 },
        };
        // SAFETY: `desc` is fully initialised; the returned handle is closed below.
        let h = unsafe {
            OpenFileById(
                self.0,
                &desc,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut standard = FILE_STANDARD_INFO::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: each buffer is the struct of the class asked for, with its exact size.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h,
                FileStandardInfo,
                (&raw mut standard).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            ) != 0
        };
        let has_time = unsafe {
            GetFileInformationByHandleEx(h, FileBasicInfo, (&raw mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32)
                != 0
        };
        // SAFETY: `h` is a handle this function opened.
        unsafe { CloseHandle(h) };
        if !ok || standard.Directory {
            return None;
        }
        let modified = if has_time && basic.LastWriteTime > 0 {
            basic.LastWriteTime / 10_000_000 - 11_644_473_600
        } else {
            0
        };
        Some(FileStat { size: standard.EndOfFile.max(0) as u64, modified })
    }
}

impl Drop for VolumeHint {
    fn drop(&mut self) {
        // SAFETY: the handle was opened in `open` and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}
