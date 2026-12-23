//! Journal pass-throughs so the UI has one entry point: startup recovery, the list of originals
//! waiting for a decision, and confirm/undo. All of them share one open [`Journal`] per path
//! with any running queue, so ids and appends never race.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use crate::journal::{Entry, HistoryEntry, Journal, SwapId, SwapState};
use crate::pipeline::{self, RecoveryReport, Recycler};

static OPEN: Mutex<Vec<(String, Weak<Journal>)>> = Mutex::new(Vec::new());

fn journal_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        let s = s.replace('/', "\\").to_lowercase();
        if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
            format!(r"\\{rest}")
        } else {
            s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\\.\")).unwrap_or(&s).to_string()
        }
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// The journal at `path`, shared process-wide: every call with the same path (and every queue
/// started with it) gets the same instance while one is alive.
pub fn open_journal(path: &Path) -> io::Result<Arc<Journal>> {
    let abs = std::path::absolute(path)?;
    let key = journal_key(&abs);
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    open.retain(|(_, w)| w.strong_count() > 0);
    if let Some(j) = open.iter().find(|(p, _)| *p == key).and_then(|(_, w)| w.upgrade()) {
        return Ok(j);
    }
    let j = Arc::new(Journal::open(&abs)?);
    open.push((key, Arc::downgrade(&j)));
    Ok(j)
}

/// Run once on startup, before any queue: settles swaps a crash left half done.
/// See [`pipeline::recover`].
pub fn recover_on_startup(journal_path: &Path, recycler: &dyn Recycler) -> io::Result<RecoveryReport> {
    pipeline::recover(&*open_journal(journal_path)?, recycler)
}

/// Finished swaps whose original still waits (in the Recycle Bin, or next to the file if
/// recycling failed) for the user to confirm or undo. Ordered by id (oldest first).
pub fn pending_confirmations(journal_path: &Path) -> io::Result<Vec<Entry>> {
    Ok(open_journal(journal_path)?
        .entries()?
        .into_iter()
        .filter(|e| matches!(e.state, SwapState::Swapped | SwapState::OriginalRecycled))
        .collect())
}

fn entry(journal: &Journal, id: SwapId) -> io::Result<Entry> {
    journal
        .entry(id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no swap {id} in the journal")))
}

/// Keeps the shrunk file and deletes the original for good. See [`pipeline::confirm`].
pub fn confirm(journal_path: &Path, id: SwapId, recycler: &dyn Recycler) -> io::Result<()> {
    let j = open_journal(journal_path)?;
    pipeline::confirm(&entry(&j, id)?, &j, recycler)
}

/// Puts the original back. See [`pipeline::undo`].
pub fn undo(journal_path: &Path, id: SwapId, recycler: &dyn Recycler) -> io::Result<()> {
    let j = open_journal(journal_path)?;
    pipeline::undo(&entry(&j, id)?, &j, recycler)
}

/// [`undo`] for many swaps, one result per id in order. The Recycle Bin is read once for all
/// of them. See [`pipeline::undo_many`].
pub fn undo_batch(journal_path: &Path, ids: &[SwapId], recycler: &dyn Recycler) -> io::Result<Vec<io::Result<()>>> {
    let j = open_journal(journal_path)?;
    let by_id: std::collections::HashMap<SwapId, Entry> = j.entries()?.into_iter().map(|e| (e.id, e)).collect();
    let found: Vec<Entry> = ids.iter().filter_map(|id| by_id.get(id).cloned()).collect();
    let mut results = pipeline::undo_many(&found, &j, recycler).into_iter();
    Ok(ids
        .iter()
        .map(|id| match by_id.contains_key(id) {
            true => results.next().unwrap_or_else(|| Err(io::Error::other("undo returned too few results"))),
            false => Err(io::Error::new(io::ErrorKind::NotFound, format!("no swap {id} in the journal"))),
        })
        .collect())
}

/// What [`confirm_all`] did.
#[derive(Debug, Default)]
pub struct ConfirmReport {
    pub confirmed: Vec<SwapId>,
    /// Space given back by purging originals from the Recycle Bin.
    pub bytes_freed: u64,
    pub failed: Vec<(SwapId, String)>,
}

/// Confirms every pending swap (and closes out tight-disk swaps whose original was deleted).
/// Originals in the Recycle Bin are purged in one batch ([`Recycler::purge_many`]).
pub fn confirm_all(journal_path: &Path, recycler: &dyn Recycler) -> io::Result<ConfirmReport> {
    confirm_all_where(journal_path, recycler, |_| true)
}

/// [`confirm_all`] for lossy swaps only (re-encoded photos and videos), leaving lossless ones
/// pending.
pub fn confirm_lossy(journal_path: &Path, recycler: &dyn Recycler) -> io::Result<ConfirmReport> {
    confirm_all_where(journal_path, recycler, |e| e.lossy)
}

/// [`confirm_all`] limited to the pending swaps `filter` accepts (e.g. `|e| e.lossy`, or a set
/// of ids the user ticked). Swaps it rejects stay pending.
pub fn confirm_all_where(
    journal_path: &Path,
    recycler: &dyn Recycler,
    filter: impl Fn(&Entry) -> bool,
) -> io::Result<ConfirmReport> {
    let j = open_journal(journal_path)?;
    let mut report = ConfirmReport::default();
    let todo: Vec<Entry> = j
        .entries()?
        .into_iter()
        .filter(|e| matches!(e.state, SwapState::Swapped | SwapState::OriginalRecycled | SwapState::OriginalDeleted))
        .filter(|e| filter(e))
        .collect();
    for (e, result) in todo.iter().zip(pipeline::confirm_many(&todo, &j, recycler)) {
        match result {
            Ok(()) => {
                if e.state != SwapState::OriginalDeleted {
                    report.bytes_freed += e.size_before;
                }
                report.confirmed.push(e.id);
            }
            Err(err) => report.failed.push((e.id, err.to_string())),
        }
    }
    Ok(report)
}

/// Every swap with why it was rolled back if it was (crash, failure or cancelled), ordered by
/// id. See [`Journal::history`].
pub fn history(journal_path: &Path) -> io::Result<Vec<HistoryEntry>> {
    open_journal(journal_path)?.history()
}

#[cfg(all(test, windows))]
mod tests {
    use super::journal_key;
    use std::path::Path;

    #[test]
    fn journal_key_normalizes_prefixes_unc_slashes_and_case() {
        assert_eq!(journal_key(Path::new(r"\\?\C:\Data/j.jsonl")), journal_key(Path::new(r"c:\data\j.jsonl")));
        assert_eq!(journal_key(Path::new(r"\\?\UNC\Srv\Share/j.jsonl")), journal_key(Path::new(r"\\srv\share\j.jsonl")));
    }
}
