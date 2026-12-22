//! Append-only crash journal for file swaps.
//!
//! One JSON object per line. Each swap gets an id and moves through these steps:
//! `planned` -> `swapped` -> (`original_recycled` | `original_deleted`) -> `confirmed`,
//! or `undone` / `aborted` at any point it is still possible. Every record is flushed with
//! `sync_all` before the file operation it allows, so after a crash the journal never claims
//! less than what happened on disk. [`crate::pipeline::recover`] reads it on startup.
//!
//! A torn last line (crash mid-write) is ignored when reading, and so is any line of a kind
//! this version no longer writes (the removed compress-in-place steps): their ids still count,
//! so new ids never reuse them.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Identifies one swap within a journal.
pub type SwapId = u64;

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Record {
    /// Written after the candidate is verified and fsynced, before anything is renamed.
    Planned {
        id: SwapId,
        /// Unix seconds.
        time: u64,
        shrinker: String,
        original: PathBuf,
        candidate: PathBuf,
        /// Where the original is renamed to (same folder) before it goes to the Recycle Bin.
        backup: PathBuf,
        /// Destination path when the container extension changes (e.g. `.avi` → `.mp4`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<PathBuf>,
        size_before: u64,
        size_after: u64,
        lossy: bool,
    },
    /// The candidate now has the original's name; the original sits at `backup`.
    Swapped { id: SwapId },
    /// The original (at its backup name) was moved to the Recycle Bin.
    OriginalRecycled { id: SwapId },
    /// The original was deleted outright (tight-disk mode, lossless candidates only).
    OriginalDeleted { id: SwapId },
    /// The user accepted the result; the original is gone for good.
    Confirmed { id: SwapId },
    /// The original was put back.
    Undone { id: SwapId },
    /// The swap was rolled back before it completed (failure or crash recovery).
    Aborted {
        id: SwapId,
        reason: String,
        /// Why it was rolled back. Missing in journals written before this field existed;
        /// [`AbortInfo::from_record`] then infers it from `reason`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<AbortKind>,
    },
}

/// Why a swap was rolled back, so the History view can tell a crash rollback from a real
/// failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbortKind {
    /// Rolled back by [`crate::pipeline::recover`] after LostByte stopped mid-swap.
    Crash,
    /// A step of the swap failed (rename, journal write...); the original was put back.
    Failure,
    /// The user undid a swap that had not finished; the original was put back.
    Cancelled,
}

/// The `aborted` record of one swap, as shown in the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbortInfo {
    pub kind: AbortKind,
    /// The human-readable reason written with the record.
    pub message: String,
}

impl AbortInfo {
    /// Prefix [`crate::pipeline::recover`] puts on crash rollbacks; used to classify old
    /// records that have no `kind`.
    pub const CRASH_PREFIX: &'static str = "recovered after crash";

    /// The abort info of an `aborted` record (`None` for any other step).
    pub fn from_record(record: &Record) -> Option<AbortInfo> {
        let Record::Aborted { reason, kind, .. } = record else { return None };
        let kind = kind.unwrap_or(if reason.starts_with(Self::CRASH_PREFIX) {
            AbortKind::Crash
        } else {
            AbortKind::Failure
        });
        Some(AbortInfo { kind, message: reason.clone() })
    }
}

impl Record {
    pub fn id(&self) -> SwapId {
        match self {
            Record::Planned { id, .. }
            | Record::Swapped { id }
            | Record::OriginalRecycled { id }
            | Record::OriginalDeleted { id }
            | Record::Confirmed { id }
            | Record::Undone { id }
            | Record::Aborted { id, .. } => *id,
        }
    }

    /// An `aborted` record with its kind.
    pub fn aborted(id: SwapId, kind: AbortKind, reason: impl Into<String>) -> Record {
        Record::Aborted { id, reason: reason.into(), kind: Some(kind) }
    }
}

/// Where a swap stands, folded from all its records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapState {
    Planned,
    Swapped,
    OriginalRecycled,
    OriginalDeleted,
    Confirmed,
    Undone,
    Aborted,
}

impl SwapState {
    /// No further action is possible or needed.
    pub fn is_final(self) -> bool {
        matches!(self, SwapState::Confirmed | SwapState::Undone | SwapState::Aborted)
    }
}

/// The current view of one swap.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: SwapId,
    pub time: u64,
    pub shrinker: String,
    pub original: PathBuf,
    pub candidate: PathBuf,
    pub backup: PathBuf,
    pub target: Option<PathBuf>,
    pub size_before: u64,
    pub size_after: u64,
    pub lossy: bool,
    pub state: SwapState,
}

/// An [`Entry`] plus, when its state is [`SwapState::Aborted`], why it was rolled back.
/// Returned by [`Journal::history`].
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub entry: Entry,
    pub abort: Option<AbortInfo>,
}

impl Entry {
    pub fn bytes_saved(&self) -> u64 {
        self.size_before.saturating_sub(self.size_after)
    }
    /// The path holding the shrunk file (`target` when the extension changed, else `original`).
    pub fn dest(&self) -> &Path {
        self.target.as_deref().unwrap_or(&self.original)
    }
}

/// An open journal file. Appends are serialized internally, so `&Journal` can be shared
/// between worker threads.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    file: File,
    next_id: SwapId,
}

impl Journal {
    /// Opens (or creates) the journal at `path`.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Journal> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let next_id = max_id(&path)?.map_or(1, |m| m + 1);
        #[cfg(windows)]
        let mut file = OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
        #[cfg(not(windows))]
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        // If the last line was torn by a crash, start on a fresh line so the next record parses.
        if needs_newline(&path) {
            file.seek(SeekFrom::End(0))?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        Ok(Journal { path, inner: Mutex::new(Inner { file, next_id }) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reserves a new swap id.
    pub fn next_id(&self) -> SwapId {
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id += 1;
        id
    }

    /// Appends one record and fsyncs it before returning.
    pub fn append(&self, record: &Record) -> io::Result<()> {
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut inner = self.lock();
        let before_len = inner.file.seek(SeekFrom::End(0))?;
        let res = inner.file.write_all(&line).and_then(|()| inner.file.sync_all());
        if let Err(e) = res {
            if inner.file.set_len(before_len).is_err() {
                let _ = inner.file.write_all(b"\n");
            }
            return Err(e);
        }
        Ok(())
    }

    /// All records in order (torn or unreadable lines skipped).
    pub fn records(&self) -> io::Result<Vec<Record>> {
        let _guard = self.lock();
        read_records(&self.path)
    }

    /// Current state of every swap, ordered by id.
    pub fn entries(&self) -> io::Result<Vec<Entry>> {
        Ok(fold(self.records()?))
    }

    /// Current state of one swap.
    pub fn entry(&self, id: SwapId) -> io::Result<Option<Entry>> {
        Ok(self.entries()?.into_iter().find(|e| e.id == id))
    }

    /// Why each aborted swap was rolled back, keyed by swap id (the last `aborted` record wins).
    /// Pair with [`Journal::entries`]: entries in [`SwapState::Aborted`] have a value here.
    pub fn abort_infos(&self) -> io::Result<BTreeMap<SwapId, AbortInfo>> {
        Ok(abort_infos_of(&self.records()?))
    }

    /// Why one swap was rolled back, if it was.
    pub fn abort_info(&self, id: SwapId) -> io::Result<Option<AbortInfo>> {
        Ok(self.abort_infos()?.remove(&id))
    }

    /// Every swap with its abort info, ordered by id; one read of the journal.
    pub fn history(&self) -> io::Result<Vec<HistoryEntry>> {
        let records = self.records()?;
        let mut aborts = abort_infos_of(&records);
        Ok(fold(records)
            .into_iter()
            .map(|entry| {
                let abort = if entry.state == SwapState::Aborted { aborts.remove(&entry.id) } else { None };
                HistoryEntry { entry, abort }
            })
            .collect())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock cannot leave the file half-updated in a way we track
        // in memory, so recovering the guard is fine.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn needs_newline(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if len == 0 || f.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    f.read_exact(&mut b).is_ok() && b[0] != b'\n'
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_records(path: &Path) -> io::Result<Vec<Record>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Ok(rec) = serde_json::from_slice::<Record>(&line) {
            out.push(rec);
        }
    }
    Ok(out)
}

/// The highest id on any line, including lines of kinds this version no longer reads.
fn max_id(path: &Path) -> io::Result<Option<SwapId>> {
    #[derive(Deserialize)]
    struct IdOnly {
        id: SwapId,
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut max = None;
    for line in BufReader::new(file).split(b'\n') {
        if let Ok(r) = serde_json::from_slice::<IdOnly>(&line?) {
            max = max.max(Some(r.id));
        }
    }
    Ok(max)
}

fn abort_infos_of(records: &[Record]) -> BTreeMap<SwapId, AbortInfo> {
    records.iter().filter_map(|r| Some((r.id(), AbortInfo::from_record(r)?))).collect()
}

fn fold(records: Vec<Record>) -> Vec<Entry> {
    let mut map: BTreeMap<SwapId, Entry> = BTreeMap::new();
    for rec in records {
        let state = match rec {
            Record::Planned {
                id,
                time,
                shrinker,
                original,
                candidate,
                backup,
                target,
                size_before,
                size_after,
                lossy,
            } => {
                map.insert(
                    id,
                    Entry {
                        id,
                        time,
                        shrinker,
                        original,
                        candidate,
                        backup,
                        target,
                        size_before,
                        size_after,
                        lossy,
                        state: SwapState::Planned,
                    },
                );
                continue;
            }
            Record::Swapped { id } => (id, SwapState::Swapped),
            Record::OriginalRecycled { id } => (id, SwapState::OriginalRecycled),
            Record::OriginalDeleted { id } => (id, SwapState::OriginalDeleted),
            Record::Confirmed { id } => (id, SwapState::Confirmed),
            Record::Undone { id } => (id, SwapState::Undone),
            Record::Aborted { id, .. } => (id, SwapState::Aborted),
        };
        if let Some(e) = map.get_mut(&state.0) {
            e.state = state.1;
        }
    }
    map.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(id: SwapId) -> Record {
        Record::Planned {
            id,
            time: 1,
            shrinker: "fake".into(),
            original: "a".into(),
            candidate: "a.lostbyte-tmp".into(),
            backup: ".a.lostbyte-orig-1".into(),
            target: None,
            size_before: 100,
            size_after: 50,
            lossy: false,
        }
    }

    #[test]
    fn roundtrip_and_fold() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(dir.path().join("j.jsonl")).unwrap();
        let id = j.next_id();
        assert_eq!(id, 1);
        j.append(&planned(id)).unwrap();
        j.append(&Record::Swapped { id }).unwrap();
        let e = j.entry(id).unwrap().unwrap();
        assert_eq!(e.state, SwapState::Swapped);
        assert_eq!(e.bytes_saved(), 50);
        drop(j);
        // Ids continue after reopen.
        let j = Journal::open(dir.path().join("j.jsonl")).unwrap();
        assert_eq!(j.next_id(), 2);
    }

    #[test]
    fn abort_kind_roundtrip_and_old_records() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        // Old journals have no `kind`; it is inferred from the reason.
        let old = [
            serde_json::to_string(&planned(1)).unwrap(),
            r#"{"step":"aborted","id":1,"reason":"recovered after crash: swap never started"}"#.into(),
            serde_json::to_string(&planned(2)).unwrap(),
            r#"{"step":"aborted","id":2,"reason":"cannot rename original: denied"}"#.into(),
            serde_json::to_string(&planned(3)).unwrap(),
            serde_json::to_string(&planned(4)).unwrap(),
        ];
        std::fs::write(&p, old.join("\n") + "\n").unwrap();
        let j = Journal::open(&p).unwrap();
        j.append(&Record::aborted(3, AbortKind::Cancelled, "rolled back by the user")).unwrap();
        let line = std::fs::read_to_string(&p).unwrap();
        assert!(line.trim_end().ends_with(r#""kind":"cancelled"}"#), "{line}");

        let infos = j.abort_infos().unwrap();
        assert_eq!(infos[&1].kind, AbortKind::Crash);
        assert_eq!(infos[&2].kind, AbortKind::Failure);
        assert_eq!(infos[&2].message, "cannot rename original: denied");
        assert_eq!(infos[&3].kind, AbortKind::Cancelled);
        assert_eq!(j.abort_info(4).unwrap(), None);

        let h = j.history().unwrap();
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].entry.state, SwapState::Aborted);
        assert_eq!(h[0].abort.as_ref().unwrap().kind, AbortKind::Crash);
        assert_eq!(h[3].entry.state, SwapState::Planned);
        assert!(h[3].abort.is_none());
        // Records without a kind serialize without the field (old readers keep working).
        let r = Record::Aborted { id: 9, reason: "x".into(), kind: None };
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"step":"aborted","id":9,"reason":"x"}"#);
    }

    #[test]
    fn torn_last_line_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        let mut s = serde_json::to_string(&planned(1)).unwrap();
        s.push_str("\n{\"step\":\"swapped\",\"i");
        std::fs::write(&p, s).unwrap();
        let j = Journal::open(&p).unwrap();
        assert_eq!(j.entries().unwrap()[0].state, SwapState::Planned);
        j.append(&Record::Swapped { id: 1 }).unwrap();
        assert_eq!(j.entries().unwrap()[0].state, SwapState::Swapped);
    }

    #[test]
    fn lines_of_removed_kinds_are_skipped_but_keep_their_ids() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        let old = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::to_string(&planned(1)).unwrap(),
            r#"{"step":"compress_planned","id":2,"time":5,"path":"C:/data/a.log","algorithm":"lzx","size":9000,"on_disk_before":8192}"#,
            r#"{"step":"compressed","id":2,"on_disk_after":4096}"#,
            r#"{"step":"discarded","id":3}"#,
        );
        std::fs::write(&p, old).unwrap();
        let j = Journal::open(&p).unwrap();
        let es = j.entries().unwrap();
        assert_eq!(es.iter().map(|e| e.id).collect::<Vec<_>>(), [1]);
        assert_eq!(j.next_id(), 4);
    }

    #[test]
    fn old_journals_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        let old = r#"{"step":"planned","id":1,"time":1,"shrinker":"png (oxipng)","original":"C:\\p\\a.png","candidate":"C:\\p\\a.png.lostbyte-tmp","backup":"C:\\p\\.a.png.lostbyte-orig-1","size_before":10,"size_after":5,"lossy":false}
{"step":"swapped","id":1}
{"step":"original_recycled","id":1}
"#;
        std::fs::write(&p, old).unwrap();
        let es = Journal::open(&p).unwrap().entries().unwrap();
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].state, SwapState::OriginalRecycled);
    }

    #[test]
    fn append_handle_supports_truncation_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        let j = Journal::open(&p).unwrap();
        j.append(&planned(1)).unwrap();
        let good_len = std::fs::metadata(&p).unwrap().len();
        {
            let mut inner = j.lock();
            inner.file.seek(SeekFrom::End(0)).unwrap();
            inner.file.write_all(b"{\"step\":\"torn").unwrap();
            inner.file.set_len(good_len).unwrap();
        }
        j.append(&Record::Swapped { id: 1 }).unwrap();
        assert_eq!(j.entry(1).unwrap().unwrap().state, SwapState::Swapped);
    }
}
