//! The shrink queue: the one API the app's Shrink screen calls. UI-agnostic and thread-safe.
//!
//! 1. On startup: [`recover_on_startup`] settles swaps a crash left half done.
//! 2. [`Registry::plan`] picks an [`Action`] per file (PNG, JPEG, PDF or video)
//!    and estimates the saving, in parallel and without encoding anything.
//! 3. [`Queue::start`] runs the chosen [`PlannedJob`]s on low-priority worker threads: images
//!    up to the live CPU limit ([`CpuLimit`], 0% = paused), videos one at a time. Every shrink goes through
//!    [`crate::pipeline::run`] (verified, journaled, original to the Recycle Bin); the queue
//!    never touches files itself.
//! 4. The returned [`QueueHandle`] pauses, resumes and cancels, and reports progress by
//!    polling ([`QueueHandle::snapshot`]) or push ([`QueueHandle::subscribe`]).
//! 5. Afterwards: [`pending_confirmations`], [`confirm`], [`confirm_all`] (or [`confirm_lossy`] /
//!    [`confirm_all_where`]), [`undo`], and [`history`] for the History view.
//!
//! ```no_run
//! use lostbyte_shrink::queue::{Queue, QueueOptions, Registry};
//! let jobs = Registry::default().plan(&["C:/photos/a.png", "C:/videos/b.mp4"]);
//! let queue = Queue::start(jobs, QueueOptions::new("C:/ProgramData/LostByte/journal.jsonl"))?;
//! let events = queue.subscribe();
//! for event in events.iter() {
//!     println!("{event:?}"); // ends with QueueEvent::QueueFinished
//! }
//! # Ok::<(), lostbyte_shrink::queue::StartError>(())
//! ```

mod confirm;
mod registry;
mod runner;
mod saved;
mod status;
#[cfg(test)]
mod tests;

pub use confirm::{
    ConfirmReport, confirm, confirm_all, confirm_all_where, confirm_lossy, history, open_journal, pending_confirmations,
    recover_on_startup, undo, undo_batch,
};
/// The channel types [`QueueHandle::subscribe`] hands out, so callers need no direct
/// `crossbeam-channel` dependency.
pub use crossbeam_channel::{Receiver, RecvError, RecvTimeoutError, TryRecvError};
pub use crate::journal::{AbortInfo, AbortKind, HistoryEntry};
/// The live CPU limit a queue runs under ([`QueueOptions::cpu`]).
pub use crate::cpu::CpuLimit;
pub use registry::{Action, Lossy, PlannedJob, Registry};
pub use runner::{Queue, QueueHandle, QueueOptions, StartError};
pub use saved::{
    LoggedSession, RUN_LOCK, RUN_LOG, RunLock, RunSession, SAVED_RUN, SavedJob, SavedRun, SavedState, SessionEnd,
    WORK_DIR, discard_saved_run, is_run_locked, load_saved_run, log_session, run_lock_path, run_log, run_log_path,
    saved_run_path, work_root,
};
pub use status::{JobId, JobState, JobStatus, QueueEvent, QueueStatus, Stage, Totals};
