//! The safe replace pipeline: shrink to a temp copy, verify, journal, swap, recycle.
//!
//! Order of operations for one file (see [`run`]):
//!
//! 1. free-space check
//! 2. `Shrinker::shrink` to [`temp_output_for`]
//! 3. `Shrinker::verify`
//! 4. skip if the saving is under `min_saving`
//! 5. copy timestamps and attributes, fsync
//! 6. journal `planned`
//! 7. rename original -> `.name.lostbyte-orig-<id>`, rename candidate -> original name,
//!    journal `swapped`
//! 8. recycle the backup (or delete it in tight-disk mode for lossless candidates), journal it
//!
//! At every point either the original or the verified candidate is at the original path,
//! except between the two renames; [`recover`] repairs that window after a crash.

pub(crate) mod meta;
mod recycler;
#[cfg(test)]
mod states;
#[cfg(test)]
mod tests;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use recycler::{FolderRecycler, Recycler, TrashRecycler};

use crate::journal::{AbortInfo, AbortKind, Entry, Journal, Record, SwapId, SwapState, now_unix};
use crate::{Shrinker, Skip, temp_output_for};

/// Settings for [`run`].
#[derive(Debug, Clone)]
pub struct Options {
    /// Minimum saving as a fraction of the original size (0.10 = 10%). Smaller wins are skipped.
    pub min_saving: f64,
    /// When true (default), lossless results keep any strictly smaller output regardless of `min_saving`.
    pub keep_any_lossless: bool,
    /// Nearly-full-disk mode: lossless results delete the original outright instead of
    /// recycling it (the Recycle Bin lives on the same volume, so recycling frees nothing),
    /// and the free-space check asks only for the estimated output size. Lossy results are
    /// always recycled.
    pub tight_disk: bool,
    /// Bytes that must stay free on the volume beyond what the shrink needs, so the journal
    /// and the system can still write.
    pub free_space_margin: u64,
    /// Where originals go. Default: [`TrashRecycler`].
    pub recycler: Arc<dyn Recycler>,
    #[cfg(test)]
    pub(crate) crash_at: Option<tests::CrashPoint>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            min_saving: 0.10,
            keep_any_lossless: true,
            tight_disk: false,
            free_space_margin: 64 * 1024 * 1024,
            recycler: Arc::new(TrashRecycler),
            #[cfg(test)]
            crash_at: None,
        }
    }
}

/// What happened to the original after a successful swap.
#[derive(Debug, Clone, PartialEq)]
pub enum OriginalFate {
    /// In the Recycle Bin, restorable with [`undo`] until [`confirm`].
    Recycled,
    /// Deleted outright (tight-disk mode, lossless only).
    Deleted,
    /// Recycling failed; the original is still at this backup path next to the new file.
    /// [`undo`] and [`confirm`] still work.
    KeptAt { backup: PathBuf, error: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Replaced { id: SwapId, lossy: bool, original: OriginalFate },
    /// Nothing changed (not worth it, not enough space, below threshold, ...).
    Skipped(String),
    /// Nothing changed; something went wrong.
    Failed(String),
}

/// Result of [`run`] for one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub path: PathBuf,
    pub shrinker: &'static str,
    pub bytes_before: u64,
    /// Equals `bytes_before` unless the file was replaced.
    pub bytes_after: u64,
    pub status: Status,
}

impl Outcome {
    pub fn bytes_saved(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
    pub fn is_replaced(&self) -> bool {
        matches!(self.status, Status::Replaced { .. })
    }
}

/// Why a journal entry cannot be trusted: its side paths are not the ones [`run`] derives from
/// the original, so a damaged or edited journal can never make undo, confirm or recover touch
/// an unrelated file.
pub fn entry_problem(entry: &Entry) -> Option<String> {
    let o = &entry.original;
    if !o.is_absolute() || o.parent().is_none() || o.file_name().is_none() {
        return Some(format!("journal entry {} has an invalid path", entry.id));
    }
    if o.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Some(format!("journal entry {} has an invalid path", entry.id));
    }
    if crate::is_protected_path(o) {
        return Some(format!("journal entry {} points into a system folder; left alone", entry.id));
    }
    if has_symlink_ancestor_existing(o) {
        return Some(format!("journal entry {} traverses a symbolic link or junction; left alone", entry.id));
    }
    if entry.backup != backup_path_for(o, entry.id) || entry.candidate != temp_output_for(o) {
        return Some(format!("journal entry {} does not match its file; left alone", entry.id));
    }
    if let Some(t) = &entry.target {
        if !t.is_absolute()
            || t.components().any(|c| matches!(c, std::path::Component::ParentDir))
            || t.parent() != o.parent()
            || t.file_stem() != o.file_stem()
            || t.extension().is_none_or(|e| e.is_empty())
        {
            return Some(format!("journal entry {} has an invalid target path", entry.id));
        }
        if crate::is_protected_path(t) {
            return Some(format!("journal entry {} targets a system folder; left alone", entry.id));
        }
        if has_symlink_ancestor_existing(t) {
            return Some(format!("journal entry {} target traverses a symbolic link or junction; left alone", entry.id));
        }
    }
    None
}

fn checked(entry: &Entry) -> io::Result<()> {
    match entry_problem(entry) {
        Some(why) => Err(err(io::ErrorKind::InvalidData, why)),
        None => Ok(()),
    }
}

/// Name the original gets while it waits to be recycled: hidden-style, unique per swap.
pub fn backup_path_for(original: &Path, id: SwapId) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(original.file_name().unwrap_or_default());
    name.push(format!(".lostbyte-orig-{id}"));
    original.with_file_name(name)
}

/// Where [`run_staged`] is in one file, for a progress display. Photos, PDFs and the like
/// have no percent; the stage is what there is to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// `Shrinker::shrink` is writing the smaller copy (encoding, optimizing, compressing).
    Shrinking,
    /// `Shrinker::verify` is checking the copy against the original.
    Verifying,
    /// Copying timestamps, journaling and swapping the copy in for the original.
    SwappingIn,
}

/// Shrinks one file safely. Never leaves temp files behind on failure, and never leaves the
/// original path empty except across a crash, which [`recover`] repairs.
///
/// Takes `&Journal` (appends are internally locked), so one journal can serve parallel workers;
/// `&mut Journal` coerces.
pub fn run(shrinker: &dyn Shrinker, input: &Path, opts: &Options, journal: &Journal) -> Outcome {
    run_staged(shrinker, input, opts, journal, &|_| {})
}

/// [`run`], calling `on_stage` as the file moves from one [`Stage`] to the next
/// (`Shrinking` first, only once the file passed the up-front checks).
pub fn run_staged(
    shrinker: &dyn Shrinker,
    input: &Path,
    opts: &Options,
    journal: &Journal,
    on_stage: &dyn Fn(Stage),
) -> Outcome {
    let name = shrinker.name();
    let mut out = Outcome {
        path: input.to_path_buf(),
        shrinker: name,
        bytes_before: 0,
        bytes_after: 0,
        status: Status::Skipped(String::new()),
    };
    let finish = |mut out: Outcome, status: Status| {
        out.bytes_after = out.bytes_before;
        out.status = status;
        out
    };

    let input = match std::path::absolute(input) {
        Ok(p) => p,
        Err(e) => return finish(out, Status::Failed(format!("bad path: {e}"))),
    };
    out.path = input.clone();
    if crate::is_protected_str(&input) {
        return finish(out, Status::Skipped("system folder; left alone".into()));
    }
    if has_symlink_ancestor_strict(&input) {
        return finish(out, Status::Skipped("path traverses a symbolic link or junction; left alone".into()));
    }
    let Some(dir) = input.parent().map(Path::to_path_buf) else {
        return finish(out, Status::Failed("path has no parent folder".into()));
    };
    let meta = match fs::symlink_metadata(&input) {
        Ok(m) => m,
        Err(e) => return finish(out, Status::Failed(format!("cannot read file: {e}"))),
    };
    out.bytes_before = meta.len();
    if !meta.is_file() {
        return finish(out, Status::Skipped("not a regular file".into()));
    }
    if let Some(why) = meta::unsafe_to_read(&meta) {
        return finish(out, Status::Skipped(why.into()));
    }
    if crate::is_protected_path(&input) {
        return finish(out, Status::Skipped("system folder; left alone".into()));
    }
    let before = meta.len();

    // 1. Free space. The temp copy lives next to the original until the swap.
    let needed_for_output = if opts.tight_disk {
        let est = shrinker.estimate_ratio(&input).clamp(0.0, 1.0) * 1.25;
        ((before as f64) * est.min(1.0)).ceil() as u64
    } else {
        before
    };
    match fs4::available_space(&dir) {
        Ok(avail) if avail < needed_for_output.saturating_add(opts.free_space_margin) => {
            return finish(
                out,
                Status::Skipped(format!(
                    "not enough free space: need {} bytes, {} available",
                    needed_for_output.saturating_add(opts.free_space_margin),
                    avail
                )),
            );
        }
        Ok(_) => {}
        Err(e) => return finish(out, Status::Failed(format!("cannot read free space: {e}"))),
    }

    // 2. Shrink.
    let temp = temp_output_for(&input);
    if fs::symlink_metadata(&temp).is_ok_and(|m| m.is_file()) {
        let _ = meta::remove_file_force(&temp);
    }
    on_stage(Stage::Shrinking);
    let candidate = match shrinker.shrink(&input, &temp) {
        Ok(c) => c,
        Err(skip) => {
            cleanup(&[&temp]);
            let status = match skip {
                Skip::NotWorthIt(s) => Status::Skipped(s),
                Skip::Failed(s) => Status::Failed(s),
            };
            return finish(out, status);
        }
    };
    let cand = std::path::absolute(&candidate.output).unwrap_or(candidate.output.clone());
    if cand != temp {
        cleanup(&[&temp]);
        return finish(out, Status::Failed("shrinker wrote its output outside the expected temp path".into()));
    }
    let fail = |out: Outcome, status: Status| {
        cleanup(&[&temp, &cand]);
        finish(out, status)
    };

    // 3. Verify.
    on_stage(Stage::Verifying);
    if let Err(e) = shrinker.verify(&input, &cand) {
        return fail(out, Status::Failed(format!("verification failed: {e}")));
    }

    // 4. Threshold.
    let after = match fs::symlink_metadata(&cand) {
        Ok(m) if m.is_file() && m.len() > 0 => m.len(),
        Ok(_) => return fail(out, Status::Failed("shrinker produced an empty output".into())),
        Err(e) => return fail(out, Status::Failed(format!("shrinker output missing: {e}"))),
    };
    if after >= before {
        return fail(out, Status::Skipped("output was not smaller than the original".into()));
    }
    let saving = if before == 0 { 0.0 } else { 1.0 - after as f64 / before as f64 };
    let threshold = if !candidate.lossy && opts.keep_any_lossless { 0.0 } else { opts.min_saving };
    if threshold > 0.0 && saving < threshold {
        return fail(
            out,
            Status::Skipped(format!(
                "saving {:.1}% is below the {:.0}% threshold",
                saving * 100.0,
                threshold * 100.0
            )),
        );
    }

    // 5. Timestamps, attributes, fsync.
    on_stage(Stage::SwappingIn);
    if let Err(e) = meta::copy_metadata(&input, &cand) {
        return fail(out, Status::Failed(format!("cannot copy timestamps/attributes: {e}")));
    }
    // The original must not have changed while we worked on it (long video encodes).
    match fs::symlink_metadata(&input) {
        Ok(now) if meta::unchanged(&meta, &now) => {}
        _ => return fail(out, Status::Skipped("file changed while it was being shrunk".into())),
    }

    // 6. Journal.
    let dest = match candidate.target_extension {
        Some(ext) => input.with_extension(ext),
        None => input.clone(),
    };
    let target = (dest != input).then(|| dest.clone());
    if target.is_some() && fs::symlink_metadata(&dest).is_ok() {
        return fail(out, Status::Failed(format!("destination {} already exists; not overwriting", dest.display())));
    }
    let id = journal.next_id();
    let backup = backup_path_for(&input, id);
    if fs::symlink_metadata(&backup).is_ok() {
        return fail(out, Status::Failed(format!("backup name {} already exists", backup.display())));
    }
    let planned = Record::Planned {
        id,
        time: now_unix(),
        shrinker: name.to_string(),
        original: input.clone(),
        candidate: cand.clone(),
        backup: backup.clone(),
        target: target.clone(),
        size_before: before,
        size_after: after,
        lossy: candidate.lossy,
    };
    if let Err(e) = journal.append(&planned) {
        return fail(out, Status::Failed(format!("cannot write journal: {e}")));
    }
    #[cfg(test)]
    if opts.crash_at == Some(tests::CrashPoint::AfterPlanned) {
        return finish(out, Status::Failed("simulated crash".into()));
    }

    // 7. Swap.
    let abort = |out: Outcome, reason: String| {
        let _ = journal.append(&Record::aborted(id, AbortKind::Failure, reason.clone()));
        fail(out, Status::Failed(reason))
    };
    if let Err(e) = fs::rename(&input, &backup) {
        return abort(out, format!("cannot rename original: {e}"));
    }
    #[cfg(test)]
    if opts.crash_at == Some(tests::CrashPoint::BetweenRenames) {
        return finish(out, Status::Failed("simulated crash".into()));
    }
    if let Err(e) = fs::rename(&cand, &dest) {
        return match fs::rename(&backup, &input) {
            Ok(()) => abort(out, format!("cannot move new file into place: {e}")),
            Err(e2) => {
                // Leave the journal entry in Planned so startup recovery rescues `backup`.
                cleanup(&[&temp, &cand]);
                finish(
                    out,
                    Status::Failed(format!(
                        "cannot move new file into place ({e}) nor put the original back ({e2}); \
                         the original is at {}",
                        backup.display()
                    )),
                )
            }
        };
    }
    meta::sync_dir(&dir);
    #[cfg(test)]
    if opts.crash_at == Some(tests::CrashPoint::AfterRenames) {
        return finish(out, Status::Failed("simulated crash".into()));
    }
    if let Err(e) = journal.append(&Record::Swapped { id }) {
        // Without a record the swap could not be undone later; roll it back now.
        let rolled = if dest != input {
            let _ = meta::remove_file_force(&dest);
            fs::rename(&backup, &input)
        } else {
            meta::rename_replace(&backup, &input)
        };
        return match rolled {
            Ok(()) => abort(out, format!("cannot write journal after swap, rolled back: {e}")),
            Err(e2) => {
                cleanup(&[&temp, &cand]);
                finish(
                    out,
                    Status::Failed(format!(
                        "cannot write journal after swap ({e}) nor put the original back ({e2}); \
                         the original is at {}",
                        backup.display()
                    )),
                )
            }
        };
    }
    #[cfg(test)]
    if opts.crash_at == Some(tests::CrashPoint::AfterSwapped) {
        out.bytes_after = after;
        out.status = Status::Failed("simulated crash".into());
        return out;
    }

    // 8. Dispose of the original.
    let original = if opts.tight_disk && !candidate.lossy {
        match meta::remove_file_force(&backup) {
            Ok(()) => {
                if journal.append(&Record::OriginalDeleted { id }).is_err() {
                    let _ = journal.append(&Record::OriginalDeleted { id });
                }
                OriginalFate::Deleted
            }
            Err(e) => OriginalFate::KeptAt { backup: backup.clone(), error: e.to_string() },
        }
    } else {
        match opts.recycler.recycle(&backup) {
            Ok(()) => {
                if journal.append(&Record::OriginalRecycled { id }).is_err() {
                    let _ = journal.append(&Record::OriginalRecycled { id });
                }
                OriginalFate::Recycled
            }
            Err(e) => OriginalFate::KeptAt { backup: backup.clone(), error: e.to_string() },
        }
    };

    out.bytes_after = after;
    out.status = Status::Replaced { id, lossy: candidate.lossy, original };
    out
}

pub(crate) fn has_symlink_ancestor_strict(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .filter(|a| a.parent().is_some())
        .any(|a| fs::symlink_metadata(a).map_or(true, |m| m.file_type().is_symlink()))
}

fn has_symlink_ancestor_existing(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .filter(|a| a.parent().is_some())
        .any(|a| fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
}

fn cleanup(paths: &[&Path]) {
    for p in paths {
        if fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) {
            let _ = meta::remove_file_force(p);
        }
    }
}

fn err(kind: io::ErrorKind, msg: impl Into<String>) -> io::Error {
    io::Error::new(kind, msg.into())
}

/// The file at the destination path is still the one the swap put there, and the original's
/// name is free when the swap left it so (it changed the extension): something there now is a
/// newer file, which putting the original back would overwrite.
fn current_is_ours(entry: &Entry) -> io::Result<()> {
    let dest = entry.dest();
    if dest != entry.original && fs::symlink_metadata(&entry.original).is_ok() {
        return Err(err(
            io::ErrorKind::AlreadyExists,
            format!("another file is at {} now; not overwriting it", entry.original.display()),
        ));
    }
    let m = fs::symlink_metadata(dest)?;
    if !m.is_file() || m.len() != entry.size_after {
        return Err(err(
            io::ErrorKind::InvalidData,
            format!("{} was changed after shrinking; not overwriting it", dest.display()),
        ));
    }
    Ok(())
}

/// Puts the original back (replacing the shrunk file). Possible until [`confirm`], unless the
/// original was deleted in tight-disk mode.
pub fn undo(entry: &Entry, journal: &Journal, recycler: &dyn Recycler) -> io::Result<()> {
    checked(entry)?;
    match entry.state {
        SwapState::Planned => {
            let mut report = RecoveryReport::default();
            recover_entry(entry, journal, recycler, AbortKind::Cancelled, &mut report)?;
            match report.needs_attention.pop() {
                Some((_, why)) => Err(err(io::ErrorKind::Other, why)),
                None => Ok(()),
            }
        }
        SwapState::Swapped | SwapState::OriginalRecycled => {
            current_is_ours(entry)?;
            if fs::symlink_metadata(&entry.backup).is_err() {
                if entry.state == SwapState::OriginalRecycled {
                    recycler.restore(&entry.backup)?;
                } else {
                    return Err(err(io::ErrorKind::NotFound, "the original is gone"));
                }
            }
            let dest = entry.dest();
            if dest != entry.original {
                // Extension changed: restore original name and remove the converted file.
                meta::rename_replace(&entry.backup, &entry.original)?;
                let _ = meta::remove_file_force(dest);
            } else {
                // Replaces the shrunk file in one step (MoveFileEx REPLACE_EXISTING / rename(2)).
                meta::rename_replace(&entry.backup, &entry.original)?;
            }
            if let Some(dir) = entry.original.parent() {
                meta::sync_dir(dir);
            }
            journal.append(&Record::Undone { id: entry.id })
        }
        SwapState::OriginalDeleted => {
            Err(err(io::ErrorKind::Unsupported, "the original was deleted (tight-disk mode); cannot undo"))
        }
        SwapState::Confirmed => Err(err(io::ErrorKind::Unsupported, "already confirmed; the original is gone")),
        SwapState::Undone | SwapState::Aborted => {
            Err(err(io::ErrorKind::Unsupported, "nothing to undo"))
        }
    }
}

/// [`undo`] for many swaps at once, one result per entry in order. Originals in the Recycle Bin
/// come back with a single [`Recycler::restore_many`] call; each file is then put in place by
/// [`undo`], with all its checks. If that stops part-way, the originals already out of the bin
/// wait next to their files, where [`undo`] finds them.
pub fn undo_many(entries: &[Entry], journal: &Journal, recycler: &dyn Recycler) -> Vec<io::Result<()>> {
    let in_bin: Vec<bool> = entries
        .iter()
        .map(|e| {
            e.state == SwapState::OriginalRecycled
                && checked(e).is_ok()
                && current_is_ours(e).is_ok()
                && fs::symlink_metadata(&e.backup).is_err()
        })
        .collect();
    let batch: Vec<&Path> =
        entries.iter().zip(&in_bin).filter(|(_, bin)| **bin).map(|(e, _)| e.backup.as_path()).collect();
    let mut restored = if batch.is_empty() { Vec::new() } else { recycler.restore_many(&batch) }.into_iter();
    entries
        .iter()
        .zip(in_bin)
        .map(|(e, bin)| {
            if bin {
                restored
                    .next()
                    .unwrap_or_else(|| Err(err(io::ErrorKind::Other, "recycler returned too few results")))?;
            }
            undo(e, journal, recycler)
        })
        .collect()
}

/// Accepts a swap: the original is deleted for good (purged from the Recycle Bin), freeing its
/// space. After this, [`undo`] is impossible.
pub fn confirm(entry: &Entry, journal: &Journal, recycler: &dyn Recycler) -> io::Result<()> {
    checked(entry)?;
    match entry.state {
        SwapState::Swapped => {
            if fs::symlink_metadata(&entry.backup).is_ok() {
                meta::remove_file_force(&entry.backup)?;
            }
        }
        SwapState::OriginalRecycled => {
            if fs::symlink_metadata(&entry.backup).is_ok() {
                // Recycling had failed earlier and the backup stayed next to the file.
                meta::remove_file_force(&entry.backup)?;
            } else {
                match recycler.purge(&entry.backup) {
                    Ok(()) => {}
                    // Already emptied from the bin by the user.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        SwapState::OriginalDeleted => {}
        SwapState::Planned => return Err(err(io::ErrorKind::Unsupported, "swap did not finish; run recover()")),
        SwapState::Confirmed | SwapState::Undone | SwapState::Aborted => {
            return Err(err(io::ErrorKind::Unsupported, "nothing to confirm"));
        }
    }
    journal.append(&Record::Confirmed { id: entry.id })
}

/// [`confirm`] for many swaps at once, one result per entry in order. Originals waiting in the
/// Recycle Bin are purged with a single [`Recycler::purge_many`] call (one listing of the bin
/// instead of one per file); everything else goes through [`confirm`].
pub fn confirm_many(entries: &[Entry], journal: &Journal, recycler: &dyn Recycler) -> Vec<io::Result<()>> {
    let in_bin: Vec<bool> = entries
        .iter()
        .map(|e| e.state == SwapState::OriginalRecycled && entry_problem(e).is_none() && fs::symlink_metadata(&e.backup).is_err())
        .collect();
    let batch: Vec<&Path> = entries
        .iter()
        .zip(&in_bin)
        .filter(|(_, bin)| **bin)
        .map(|(e, _)| e.backup.as_path())
        .collect();
    let mut purged = recycler.purge_many(&batch).into_iter();
    entries
        .iter()
        .zip(in_bin)
        .map(|(e, bin)| {
            if !bin {
                return confirm(e, journal, recycler);
            }
            match purged.next().unwrap_or_else(|| Err(err(io::ErrorKind::Other, "recycler returned too few results"))) {
                Ok(()) => {}
                // Already emptied from the bin by the user.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            journal.append(&Record::Confirmed { id: e.id })
        })
        .collect()
}

/// What [`recover`] did.
#[derive(Debug, Default)]
pub struct RecoveryReport {
    /// Unfinished swaps rolled back: the original is in place again.
    pub rolled_back: Vec<Entry>,
    /// Swaps that had completed on disk; their original has now been recycled.
    pub completed: Vec<Entry>,
    /// Finished swaps whose original still waits in the Recycle Bin (or was deleted)
    /// for the user to [`confirm`] or [`undo`]. Lossy ones need a decision.
    pub pending_confirmation: Vec<Entry>,
    /// Swaps recover could not settle safely, with the reason. Nothing was overwritten.
    pub needs_attention: Vec<(Entry, String)>,
}

/// Run on startup: settles every swap the journal says is unfinished, so that each original
/// path holds either the original or the verified new file.
pub fn recover(journal: &Journal, recycler: &dyn Recycler) -> io::Result<RecoveryReport> {
    let mut report = RecoveryReport::default();
    for entry in journal.entries()? {
        if matches!(entry.state, SwapState::Planned | SwapState::Swapped | SwapState::OriginalRecycled | SwapState::OriginalDeleted)
            && let Some(why) = entry_problem(&entry)
        {
            report.needs_attention.push((entry, why));
            continue;
        }
        match entry.state {
            SwapState::Planned | SwapState::Swapped => {
                if let Err(e) = recover_entry(&entry, journal, recycler, AbortKind::Crash, &mut report) {
                    report.needs_attention.push((entry, format!("could not settle this change: {e}")));
                }
            }
            SwapState::OriginalRecycled | SwapState::OriginalDeleted => report.pending_confirmation.push(entry),
            _ => {}
        }
    }
    Ok(report)
}

fn recover_entry(
    entry: &Entry,
    journal: &Journal,
    recycler: &dyn Recycler,
    kind: AbortKind,
    report: &mut RecoveryReport,
) -> io::Result<()> {
    let id = entry.id;
    let exists = |p: &Path| fs::symlink_metadata(p).is_ok();
    let dest = entry.dest();
    let (orig, backup, cand) = (exists(&entry.original), exists(&entry.backup), exists(entry.candidate.as_path()));
    let dest_differs = dest != entry.original;
    let dest_exists = dest_differs && exists(dest);

    if entry.state == SwapState::Swapped {
        // Both renames happened; only the disposal of the original is missing.
        if backup {
            match recycler.recycle(&entry.backup) {
                Ok(()) => {
                    journal.append(&Record::OriginalRecycled { id })?;
                    report.completed.push(entry.clone());
                }
                Err(e) => report
                    .needs_attention
                    .push((entry.clone(), format!("original kept at {}: {e}", entry.backup.display()))),
            }
        } else {
            // Disposal happened but its record was lost; assume the bin (undo will tell).
            journal.append(&Record::OriginalRecycled { id })?;
            report.pending_confirmation.push(entry.clone());
        }
        return Ok(());
    }

    // Planned: roll back to the original.
    let rolled_back = |reason: &str| -> io::Result<()> {
        let prefix = if kind == AbortKind::Crash { AbortInfo::CRASH_PREFIX } else { "undone before it finished" };
        journal.append(&Record::aborted(id, kind, format!("{prefix}: {reason}")))
    };
    match (orig, backup) {
        (true, false) => {
            // Renames never started.
            cleanup(&[&entry.candidate]);
            rolled_back("swap never started")?;
            report.rolled_back.push(entry.clone());
        }
        (false, true) => {
            // Crashed between the two renames (or after renaming candidate to a different target extension).
            if dest_exists {
                if current_is_ours(entry).is_ok() {
                    let _ = meta::remove_file_force(dest);
                    meta::rename_replace(&entry.backup, &entry.original)?;
                    cleanup(&[&entry.candidate]);
                    rolled_back("swap not recorded")?;
                    report.rolled_back.push(entry.clone());
                } else {
                    report.needs_attention.push((
                        entry.clone(),
                        format!(
                            "unexpected file at {}; original kept at {}",
                            dest.display(),
                            entry.backup.display()
                        ),
                    ));
                }
            } else {
                meta::rename_replace(&entry.backup, &entry.original)?;
                cleanup(&[&entry.candidate]);
                rolled_back("crashed between renames")?;
                report.rolled_back.push(entry.clone());
            }
        }
        (true, true) => {
            // Both renames done, `swapped` not recorded. Original path holds the candidate.
            if current_is_ours(entry).is_ok() {
                meta::rename_replace(&entry.backup, &entry.original)?;
                cleanup(&[&entry.candidate]);
                rolled_back("swap not recorded")?;
                report.rolled_back.push(entry.clone());
            } else {
                report.needs_attention.push((
                    entry.clone(),
                    format!(
                        "unexpected file at {}; original kept at {}",
                        entry.original.display(),
                        entry.backup.display()
                    ),
                ));
            }
        }
        (false, false) if cand => {
            // Original gone (should not happen with our ordering); keep the verified copy.
            fs::rename(&entry.candidate, &entry.original)?;
            journal.append(&Record::Swapped { id })?;
            journal.append(&Record::OriginalDeleted { id })?;
            report
                .needs_attention
                .push((entry.clone(), "original was missing; the verified shrunk copy was put in place".into()));
        }
        (false, false) => {
            report
                .needs_attention
                .push((entry.clone(), "neither the original nor the shrunk copy can be found".into()));
        }
    }
    if let Some(dir) = entry.original.parent() {
        meta::sync_dir(dir);
    }
    Ok(())
}
