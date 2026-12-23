//! The running queue: worker threads, pause/resume/cancel, snapshots and events.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

use super::confirm::open_journal;
use super::registry::{Action, PlannedJob};
use super::saved::{self, LoggedSession, RunSession, SavedRun, SavedState, SessionEnd};
use super::status::{JobId, JobState, JobStatus, QueueEvent, QueueStatus, Stage, Totals};
use crate::cpu::{self, CpuLimit};
use crate::journal::Journal;
use crate::pipeline::{self, OriginalFate, Recycler, Status, TrashRecycler};
use crate::journal::now_unix;
use crate::video::{Progress, VideoShrinker, segments};
use crate::{Candidate, Shrinker, Skip};

/// Settings for [`Queue::start`].
#[derive(Debug, Clone)]
pub struct QueueOptions {
    /// Workers for everything but video; 0 = one per logical processor. How many of them
    /// work at once is up to `cpu`. Videos always run one at a time on their own worker.
    pub workers: usize,
    /// The live CPU limit (default 100%); keep a clone, or use [`QueueHandle::cpu`], to change
    /// it while the queue runs. Image and PDF jobs run [`CpuLimit::slots`] at a time
    /// inside a rayon pool of that size (so oxipng's own parallelism stays inside it), and
    /// rest between files below one processor's worth; child processes (ffmpeg, qpdf) are
    /// hard-capped by a Job Object. Below 100% videos start only after the other jobs are
    /// done, so both never add up. 0% pauses: no new file starts and child processes are
    /// suspended.
    pub cpu: CpuLimit,
    /// Nearly-full disk: run lossless jobs first, smallest first, so each frees room for the
    /// next; lossless originals are deleted instead of recycled (see `pipeline::Options`).
    pub tight_disk: bool,
    /// Skip results that save less than this fraction (0.10 = 10%).
    pub min_saving: f64,
    /// When true (default), lossless results keep any strictly smaller output regardless of `min_saving`.
    pub keep_any_lossless: bool,
    /// Bytes to keep free beyond what a job needs.
    pub free_space_margin: u64,
    /// The crash journal; shared with `confirm`/`undo` through `open_journal`.
    pub journal_path: PathBuf,
    /// Where originals go. Default: the system Recycle Bin.
    pub recycler: Arc<dyn Recycler>,
    /// Keep the run's queue on disk next to the journal (`saved-run.json`), with these
    /// settings of the caller, so it can be stopped and resumed after a restart
    /// ([`QueueHandle::stop`], [`Queue::resume`]); each session is added to `runs.jsonl`
    /// when it ends, and long videos encode in segments kept under `work/`. `None`: no
    /// saved run; stop then works like cancel for what is left.
    pub save: Option<serde_json::Value>,
}

impl QueueOptions {
    pub fn new(journal_path: impl Into<PathBuf>) -> QueueOptions {
        let p = pipeline::Options::default();
        QueueOptions {
            workers: 0,
            cpu: CpuLimit::default(),
            tight_disk: false,
            min_saving: p.min_saving,
            keep_any_lossless: p.keep_any_lossless,
            free_space_margin: p.free_space_margin,
            journal_path: journal_path.into(),
            recycler: Arc::new(TrashRecycler),
            save: None,
        }
    }
}

/// Why [`Queue::start`] refused to run.
#[derive(Debug)]
pub enum StartError {
    /// The biggest job that does not fit: its temp copy (plus the margin) needs `needed` bytes
    /// on the volume of `path`, which has `available`. Free some space or use tight-disk mode.
    NotEnoughSpace { path: PathBuf, needed: u64, available: u64 },
    /// The journal could not be opened.
    Journal(io::Error),
    /// A worker thread could not be started.
    Thread(io::Error),
    /// The saved run could not be written, or does not match the jobs given to resume it.
    SavedRun(io::Error),
    /// Another LostByte instance is already running a shrink queue on this journal.
    AlreadyRunning,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::NotEnoughSpace { path, needed, available } => write!(
                f,
                "not enough free space to shrink {}: needs {needed} bytes, {available} available",
                path.display()
            ),
            StartError::Journal(e) => write!(f, "cannot open the journal: {e}"),
            StartError::Thread(e) => write!(f, "cannot start a worker thread: {e}"),
            StartError::SavedRun(e) => write!(f, "cannot keep the run's queue on disk: {e}"),
            StartError::AlreadyRunning => write!(f, "another LostByte instance is already shrinking files"),
        }
    }
}

impl std::error::Error for StartError {}

/// Entry point: `Queue::start(jobs, options)`.
pub struct Queue;

const POOL_GENERAL: usize = 0;
const POOL_VIDEO: usize = 1;

struct Job {
    status: JobStatus,
    action: Action,
    pool: usize,
    cancel: Arc<AtomicBool>,
    /// Set with `cancel` by `stop`: the job ends as `Stopped` and keeps its segments.
    stop: Arc<AtomicBool>,
}

struct State {
    jobs: Vec<Job>,
    pending: [VecDeque<JobId>; 2],
    paused: bool,
    cancelled: bool,
    /// `stop()` was called: no new job starts, and what is left stays in the saved run.
    stopping: bool,
    /// Jobs that may still start before the run stops on its own (`stop_after`).
    starts_left: Option<usize>,
    finished: bool,
    live_workers: usize,
    paused_since: Option<Instant>,
    /// Sleep-safe active elapsed seconds (excludes pauses and sleep jumps >= 15 s).
    active_elapsed_secs: f64,
    /// Per-pool active busy seconds (only advances while that pool actually has running jobs).
    pool_active_secs: [f64; 2],
    last_clock: Instant,
    /// Input bytes of finished jobs per pool, for the ETA.
    done_bytes: [u64; 2],
    /// Jobs running now, per pool.
    running: [usize; 2],
    /// General workers resting after a file to keep to the CPU limit; they hold their slot.
    resting: usize,
}

impl State {
    fn advance_clock(&mut self, now: Instant, cpu_paused: bool) {
        let dt = now.saturating_duration_since(self.last_clock).as_secs_f64();
        self.last_clock = now;
        let held = self.paused || cpu_paused || self.finished;
        if !held && dt > 0.0 && dt < 15.0 {
            self.active_elapsed_secs += dt;
            for pool in [POOL_GENERAL, POOL_VIDEO] {
                if self.running[pool] > 0 {
                    self.pool_active_secs[pool] += dt;
                }
            }
        }
    }

    fn totals(&self) -> Totals {
        let mut t = Totals {
            files_total: self.jobs.len(),
            elapsed: Duration::from_secs_f64(self.active_elapsed_secs),
            ..Totals::default()
        };
        let mut remaining = [0f64; 2];
        let mut in_progress = [0f64; 2];
        for j in &self.jobs {
            t.bytes_estimated += j.status.estimated_saving;
            match &j.status.state {
                JobState::Pending => remaining[j.pool] += j.status.size as f64,
                // Past the shrink step only the quick checks and the swap are left.
                JobState::Running { stage: Stage::Shrinking, fraction, .. } => {
                    let f = f64::from(fraction.unwrap_or(0.0)).clamp(0.0, 1.0);
                    remaining[j.pool] += j.status.size as f64 * (1.0 - f);
                    in_progress[j.pool] += j.status.size as f64 * f;
                }
                JobState::Running { .. } => {}
                JobState::Done { saved, .. } => {
                    t.files_done += 1;
                    t.bytes_saved += saved;
                }
                JobState::Skipped { .. } => t.files_skipped += 1,
                JobState::Failed { .. } => t.files_failed += 1,
                JobState::Cancelled => t.files_cancelled += 1,
                JobState::Stopped => {}
            }
        }
        t.files_finished = t.files_done + t.files_skipped + t.files_failed + t.files_cancelled;
        if !self.finished && !self.cancelled && !self.stopping {
            let mut eta = Some(0f64);
            for pool in [POOL_GENERAL, POOL_VIDEO] {
                if remaining[pool] <= 0.0 {
                    continue;
                }
                // Videos run one at a time: go by how fast the current one is going now.
                let current = self.jobs.iter().filter(|j| j.pool == POOL_VIDEO).find_map(|j| match j.status.state {
                    JobState::Running { stage: Stage::Shrinking, fraction, eta, .. } => Some((j.status.size as f64, fraction, eta)),
                    _ => None,
                });
                if pool == POOL_VIDEO && let Some((size, fraction, left)) = current {
                    let bytes = size * (1.0 - f64::from(fraction.unwrap_or(0.0)).clamp(0.0, 1.0));
                    eta = match (eta, left) {
                        (Some(e), Some(left)) if bytes > 0.0 => Some(e.max(left.as_secs_f64() * remaining[pool] / bytes)),
                        _ => None,
                    };
                    continue;
                }
                let done = self.done_bytes[pool] as f64 + in_progress[pool];
                let pool_secs = self.pool_active_secs[pool];
                eta = match eta {
                    Some(e) if done > 0.0 && pool_secs >= 0.5 => Some(e.max(remaining[pool] / (done / pool_secs))),
                    _ => None,
                };
            }
            t.eta = eta.map(Duration::from_secs_f64);
        }
        t
    }

    fn running_total(&self) -> usize {
        self.running[POOL_GENERAL] + self.running[POOL_VIDEO]
    }

    /// Files still to finish before the run stops on its own: those running plus those that
    /// may still start.
    fn stop_after_left(&self) -> Option<usize> {
        let pending = self.pending[POOL_GENERAL].len() + self.pending[POOL_VIDEO].len();
        self.starts_left.map(|n| n.min(pending) + self.running_total())
    }
}

/// The saved run of a queue started with `QueueOptions::save`.
struct Saving {
    path: PathBuf,
    log: PathBuf,
    run: SavedRun,
    /// Files done and bytes saved when this session began, so the session counts its own.
    base: (usize, u64),
    written: Instant,
    dirty: bool,
}

impl Saving {
    /// Writes the run now, or within a second when `soon` (many quick files in a row).
    fn write(&mut self, soon: bool) {
        self.dirty = true;
        if soon && self.written.elapsed() < SAVE_EVERY {
            return;
        }
        if self.run.save(&self.path).is_ok() {
            self.dirty = false;
            self.written = Instant::now();
        }
    }

    fn session(&mut self) -> Option<&mut RunSession> {
        self.run.sessions.last_mut()
    }

    fn count(&mut self) {
        let (files, bytes) = (self.run.files_done(), self.run.bytes_saved());
        let base = self.base;
        if let Some(s) = self.session() {
            s.files_done = files.saturating_sub(base.0);
            s.bytes_saved = bytes.saturating_sub(base.1);
        }
    }
}

/// How often the saved run is written at most while files finish quickly one after another.
const SAVE_EVERY: Duration = Duration::from_secs(1);

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    subscribers: Mutex<Vec<Sender<QueueEvent>>>,
    journal: Arc<Journal>,
    options: pipeline::Options,
    cpu: CpuLimit,
    /// Active rayon pool for in-process jobs, sized to the CPU limit's slots; replaced on resize.
    pool: Mutex<Option<(usize, Arc<rayon::ThreadPool>)>>,
    /// The saved run, when the queue keeps one.
    saving: Mutex<Option<Saving>>,
    /// Exclusive OS lock held until `finish_queue` settles the saved run.
    run_lock: Mutex<Option<saved::RunLock>>,
    /// Where videos keep their segments between sessions (with a saved run only).
    work_root: Option<PathBuf>,
}

impl Shared {
    fn sync_pause(&self, st: &mut State) {
        if st.finished {
            return;
        }
        st.advance_clock(Instant::now(), self.cpu.is_paused());
        let held = st.paused || self.cpu.is_paused();
        if held && st.paused_since.is_none() {
            st.paused_since = Some(Instant::now());
        } else if !held {
            st.paused_since = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The rayon pool of `n` threads (made on first use or size change); `None` if it cannot be built.
    fn pool(&self, n: usize) -> Option<Arc<rayon::ThreadPool>> {
        let mut slot = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((size, p)) = slot.as_ref()
            && *size == n
        {
            return Some(Arc::clone(p));
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(move |i| format!("lostbyte-cpu{n}-{i}"))
            .start_handler(|_| lower_thread_priority())
            .build()
            .ok()?;
        let pool = Arc::new(pool);
        *slot = Some((n, Arc::clone(&pool)));
        Some(pool)
    }

    fn saving(&self) -> MutexGuard<'_, Option<Saving>> {
        self.saving.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records job `id`'s state in the saved run.
    fn save_job(&self, id: JobId, state: &JobState) {
        let mut guard = self.saving();
        let Some(sv) = guard.as_mut() else { return };
        let Some(job) = sv.run.jobs.get_mut(id) else { return };
        job.state = SavedState::from_job(state);
        if job.state.is_final() {
            job.segments = None;
        }
        sv.count();
        sv.write(true);
    }

    fn save_segments(&self, id: JobId, kept: usize, total: usize) {
        let mut guard = self.saving();
        let Some(sv) = guard.as_mut() else { return };
        if let Some(job) = sv.run.jobs.get_mut(id) {
            job.segments = (total > 0).then_some((kept, total));
            sv.write(false);
        }
    }

    fn emit(&self, event: QueueEvent) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.send(event.clone()).is_ok());
    }
}

/// Controls a running queue. Cheap to clone; all methods can be called from any thread.
/// Dropping every handle does not stop the queue (call [`QueueHandle::cancel`] for that).
#[derive(Clone)]
pub struct QueueHandle {
    shared: Arc<Shared>,
}

impl Queue {
    /// Starts shrinking `jobs` on background worker threads and returns at once.
    ///
    /// Job ids are the indexes into `jobs`. Each shrink goes through `pipeline::run` (checked,
    /// journaled, original to the Recycle Bin). Refuses to start if the biggest job cannot fit its temp copy
    /// on its volume.
    pub fn start(jobs: Vec<PlannedJob>, opts: QueueOptions) -> Result<QueueHandle, StartError> {
        let saved = opts.save.clone().map(|settings| SavedRun::new(&jobs, settings));
        Queue::launch(jobs, opts, saved)
    }

    /// Picks up a saved run (from [`saved::load_saved_run`]) as a new session. `jobs` are
    /// the run's files rebuilt by the caller (from each [`saved::SavedJob::tag`] and
    /// [`SavedRun::settings`]), in the saved order: files that ended in an earlier session
    /// keep that state, the rest run again, a video from its kept segments. The run stays
    /// saved (`opts.save` is not needed).
    pub fn resume(saved: SavedRun, jobs: Vec<PlannedJob>, opts: QueueOptions) -> Result<QueueHandle, StartError> {
        let matches = saved.jobs.len() == jobs.len() && saved.jobs.iter().zip(&jobs).all(|(s, j)| s.path == j.path);
        if !matches {
            return Err(StartError::SavedRun(io::Error::new(io::ErrorKind::InvalidInput, "the files do not match the saved run")));
        }
        Queue::launch(jobs, opts, Some(saved))
    }

    fn launch(jobs: Vec<PlannedJob>, opts: QueueOptions, mut saved: Option<SavedRun>) -> Result<QueueHandle, StartError> {
        let run_lock = saved::RunLock::try_acquire(&opts.journal_path)
            .map_err(StartError::SavedRun)?
            .ok_or(StartError::AlreadyRunning)?;
        let prior: Vec<JobState> = match &saved {
            Some(run) => run.jobs.iter().map(|j| j.state.to_job()).collect(),
            None => vec![JobState::Pending; jobs.len()],
        };
        let to_do: Vec<PlannedJob> = jobs.iter().zip(&prior).filter(|(_, p)| **p == JobState::Pending).map(|(j, _)| j.clone()).collect();
        check_free_space(&to_do, &opts)?;
        let journal = open_journal(&opts.journal_path).map_err(StartError::Journal)?;

        let saving = match saved.as_mut() {
            Some(run) => {
                let base = (run.files_done(), run.bytes_saved());
                run.sessions.push(RunSession { started: now_unix(), stopped: None, files_done: 0, bytes_saved: 0, end: None });
                let path = saved::saved_run_path(&opts.journal_path);
                run.save(&path).map_err(StartError::SavedRun)?;
                Some(Saving { path, log: saved::run_log_path(&opts.journal_path), run: saved.take().expect("saved run"), base, written: Instant::now(), dirty: false })
            }
            None => None,
        };
        let work_root = saving.as_ref().map(|_| saved::work_root(&opts.journal_path));
        let kept: Vec<Option<(usize, usize)>> = match &saving {
            Some(sv) => sv.run.jobs.iter().map(|j| j.segments).collect(),
            None => vec![None; jobs.len()],
        };

        let mut order: Vec<JobId> = (0..jobs.len()).filter(|&i| prior[i] == JobState::Pending).collect();
        if opts.tight_disk {
            order.sort_by_key(|&i| (jobs[i].lossy, jobs[i].size));
        }
        let mut pending = [VecDeque::new(), VecDeque::new()];
        let jobs: Vec<Job> = jobs
            .into_iter()
            .zip(prior)
            .zip(kept)
            .enumerate()
            .map(|(id, ((p, state), segments))| Job {
                pool: if p.action.is_video() { POOL_VIDEO } else { POOL_GENERAL },
                status: JobStatus {
                    id,
                    path: p.path,
                    label: p.label,
                    lossy: p.lossy,
                    size: p.size,
                    estimated_saving: p.estimated_saving,
                    state,
                    segments,
                },
                action: p.action,
                cancel: Arc::new(AtomicBool::new(false)),
                stop: Arc::new(AtomicBool::new(false)),
            })
            .collect();
        for id in order {
            pending[jobs[id].pool].push_back(id);
        }

        let general = match opts.workers {
            0 => opts.cpu.cores(),
            w => w,
        };
        let cpu = opts.cpu.clone();
        let counts = [general.min(pending[POOL_GENERAL].len()), 1.min(pending[POOL_VIDEO].len())];
        let total_workers = counts[0] + counts[1];

        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                jobs,
                pending,
                paused: false,
                cancelled: false,
                stopping: false,
                starts_left: None,
                finished: false,
                live_workers: total_workers,
                paused_since: None,
                active_elapsed_secs: 0.0,
                pool_active_secs: [0.0, 0.0],
                last_clock: Instant::now(),
                done_bytes: [0, 0],
                running: [0, 0],
                resting: 0,
            }),
            changed: Condvar::new(),
            subscribers: Mutex::new(Vec::new()),
            journal,
            options: pipeline_options(opts),
            cpu,
            pool: Mutex::new(None),
            saving: Mutex::new(saving),
            run_lock: Mutex::new(Some(run_lock)),
            work_root,
        });
        if total_workers == 0 {
            finish_queue(&shared);
            return Ok(QueueHandle { shared });
        }

        let mut spawned = 0;
        for (pool, &n) in counts.iter().enumerate() {
            for i in 0..n {
                let s = Arc::clone(&shared);
                let name = format!("lostbyte-{}-{i}", if pool == POOL_VIDEO { "video" } else { "shrink" });
                if let Err(e) = std::thread::Builder::new().name(name).spawn(move || worker(&s, pool)) {
                    if spawned == 0 {
                        return Err(StartError::Thread(e));
                    }
                    let h = QueueHandle { shared: Arc::clone(&shared) };
                    let has_saving = shared.saving.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                    if has_saving {
                        h.stop();
                    } else {
                        h.cancel();
                    }
                    let mut st = shared.lock();
                    st.live_workers -= total_workers - spawned;
                    let last = st.live_workers == 0;
                    drop(st);
                    if last {
                        finish_queue(&shared);
                    }
                    return Ok(h);
                }
                spawned += 1;
            }
        }
        Ok(QueueHandle { shared })
    }
}

impl QueueHandle {
    /// Stops taking new jobs; running ones finish (a video encode cannot be paused).
    pub fn pause(&self) {
        let mut st = self.shared.lock();
        if st.paused || st.finished {
            return;
        }
        st.paused = true;
        self.shared.sync_pause(&mut st);
        drop(st);
        self.shared.emit(QueueEvent::Paused);
    }

    pub fn resume(&self) {
        let mut st = self.shared.lock();
        if !st.paused {
            return;
        }
        st.paused = false;
        self.shared.sync_pause(&mut st);
        drop(st);
        self.shared.changed.notify_all();
        self.shared.emit(QueueEvent::Resumed);
    }

    /// Cancels the whole queue: pending jobs become `Cancelled`, the running video encode is
    /// killed (its file left unchanged), other running jobs finish their current file.
    pub fn cancel(&self) {
        let mut st = self.shared.lock();
        if st.cancelled || st.finished {
            return;
        }
        st.cancelled = true;
        let pending: Vec<JobId> = st.pending.iter_mut().flat_map(|q| q.drain(..)).collect();
        for &id in &pending {
            st.jobs[id].status.state = JobState::Cancelled;
        }
        for j in &st.jobs {
            if j.action.is_video() && matches!(j.status.state, JobState::Running { .. }) {
                j.cancel.store(true, Ordering::Relaxed);
            }
        }
        drop(st);
        self.shared.cpu.release_for_shutdown();
        self.shared.changed.notify_all();
        self.shared.emit(QueueEvent::Cancelling);
        for id in pending {
            self.shared.emit(QueueEvent::JobFinished { id, state: JobState::Cancelled });
        }
    }

    /// Stops the run now, to be resumed later: no new file starts, a running video encode is
    /// stopped at once (keeping its finished segments, so it picks up there), other running
    /// files finish (they take seconds). Files left stay in the saved run with their state;
    /// nothing is ever left half swapped, since only the encode is interrupted.
    pub fn stop(&self) {
        let mut st = self.shared.lock();
        if st.stopping || st.cancelled || st.finished {
            return;
        }
        st.stopping = true;
        for j in &st.jobs {
            if j.action.is_video() && matches!(j.status.state, JobState::Running { .. }) {
                j.stop.store(true, Ordering::Relaxed);
                j.cancel.store(true, Ordering::Relaxed);
            }
        }
        drop(st);
        self.shared.cpu.release_for_shutdown();
        self.shared.changed.notify_all();
        self.shared.emit(QueueEvent::Stopping);
    }

    /// Stops the run on its own once `files` more files have finished (those running now
    /// count first), the same way as [`QueueHandle::stop`]. `None` turns it off. Can be
    /// changed at any time while the run goes.
    pub fn stop_after(&self, files: Option<usize>) {
        let mut st = self.shared.lock();
        if st.finished {
            return;
        }
        st.starts_left = files.map(|n| n.saturating_sub(st.running_total()));
        drop(st);
        self.shared.changed.notify_all();
    }

    /// Files still to finish before the run stops on its own, if `stop_after` is set.
    pub fn stop_after_left(&self) -> Option<usize> {
        self.shared.lock().stop_after_left()
    }

    /// Cancels one job. A pending job is dropped; a running video encode is killed; a running
    /// image or PDF job cannot be interrupted and finishes. Returns whether anything changed.
    pub fn cancel_job(&self, id: JobId) -> bool {
        let mut st = self.shared.lock();
        let Some(job) = st.jobs.get(id) else { return false };
        match job.status.state {
            JobState::Pending => {
                let pool = job.pool;
                st.pending[pool].retain(|&j| j != id);
                st.jobs[id].status.state = JobState::Cancelled;
                drop(st);
                self.shared.save_job(id, &JobState::Cancelled);
                self.shared.emit(QueueEvent::JobFinished { id, state: JobState::Cancelled });
                true
            }
            JobState::Running { .. } if job.action.is_video() => {
                job.cancel.store(true, Ordering::Relaxed);
                drop(st);
                self.shared.cpu.resume_children();
                self.shared.changed.notify_all();
                true
            }
            _ => false,
        }
    }

    /// A full copy of every job and the totals. O(jobs); for a frequent refresh of a big
    /// queue prefer [`QueueHandle::totals`] plus [`QueueHandle::job`].
    pub fn snapshot(&self) -> QueueStatus {
        let mut st = self.shared.lock();
        self.shared.sync_pause(&mut st);
        QueueStatus {
            jobs: st.jobs.iter().map(|j| j.status.clone()).collect(),
            totals: st.totals(),
            paused: st.paused,
            cancelling: st.cancelled && !st.finished,
            stopping: st.stopping && !st.cancelled && !st.finished,
            stop_after: st.stop_after_left(),
            finished: st.finished,
        }
    }

    pub fn totals(&self) -> Totals {
        let mut st = self.shared.lock();
        self.shared.sync_pause(&mut st);
        st.totals()
    }

    pub fn job(&self, id: JobId) -> Option<JobStatus> {
        self.shared.lock().jobs.get(id).map(|j| j.status.clone())
    }

    pub fn is_finished(&self) -> bool {
        self.shared.lock().finished
    }

    /// A new event stream. Events from before the call are not replayed (take a
    /// [`QueueHandle::snapshot`] first); if the queue has already finished, the stream gets
    /// `QueueFinished` at once. Drop the receiver to unsubscribe.
    pub fn subscribe(&self) -> Receiver<QueueEvent> {
        let (tx, rx) = crossbeam_channel::unbounded();
        // Hold the state lock so `QueueFinished` cannot slip between the check and the push.
        let st = self.shared.lock();
        if st.finished {
            let _ = tx.send(QueueEvent::QueueFinished { totals: st.totals(), stopped: stopped_with_files_left(&st) });
        } else {
            self.shared.subscribers.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
        }
        rx
    }

    /// Blocks until every worker has stopped and returns the final status.
    pub fn wait(&self) -> QueueStatus {
        let mut st = self.shared.lock();
        while !st.finished {
            st = self.shared.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        drop(st);
        self.snapshot()
    }

    /// Like [`QueueHandle::wait`] with a limit; `None` if still running after `timeout`.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<QueueStatus> {
        let deadline = Instant::now() + timeout;
        let mut st = self.shared.lock();
        while !st.finished {
            let left = deadline.checked_duration_since(Instant::now())?;
            st = self.shared.changed.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(st);
        Some(self.snapshot())
    }

    /// The live CPU limit (the one from [`QueueOptions::cpu`]): `cpu().set(p)` takes effect
    /// on running child processes at once and on in-process jobs from the next file.
    pub fn cpu(&self) -> &CpuLimit {
        &self.shared.cpu
    }

    /// The journal this queue writes to, for confirm/undo while it runs.
    pub fn journal(&self) -> &Arc<Journal> {
        &self.shared.journal
    }
}

fn worker(shared: &Arc<Shared>, pool: usize) {
    lower_thread_priority();
    loop {
        let next = {
            let mut st = shared.lock();
            loop {
                if st.cancelled || st.stopping {
                    break None;
                }
                if st.paused {
                    st = shared.changed.wait(st).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if st.pending[pool].is_empty() {
                    break None;
                }
                if st.starts_left == Some(0) {
                    // Stop after N files: once the last of them is done, the run stops.
                    if st.running_total() == 0 {
                        st.stopping = true;
                        drop(st);
                        shared.changed.notify_all();
                        shared.emit(QueueEvent::Stopping);
                        st = shared.lock();
                        continue;
                    }
                    st = shared.changed.wait_timeout(st, CPU_POLL).unwrap_or_else(|e| e.into_inner()).0;
                    continue;
                }
                // The CPU limit is polled: it can change at any time without telling the queue.
                shared.sync_pause(&mut st);
                let held = if pool == POOL_VIDEO {
                    // Below 100% the video encode waits until the other jobs are done.
                    shared.cpu.is_paused()
                        || (shared.cpu.percent() < 100
                            && (!st.pending[POOL_GENERAL].is_empty() || st.running[POOL_GENERAL] + st.resting > 0))
                } else {
                    st.running[POOL_GENERAL] + st.resting >= shared.cpu.slots()
                };
                if held {
                    st = shared.changed.wait_timeout(st, CPU_POLL).unwrap_or_else(|e| e.into_inner()).0;
                    continue;
                }
                let Some(id) = st.pending[pool].pop_front() else { break None };
                st.advance_clock(Instant::now(), shared.cpu.is_paused());
                st.running[pool] += 1;
                if let Some(n) = st.starts_left.as_mut() {
                    *n = n.saturating_sub(1);
                }
                let job = &mut st.jobs[id];
                job.status.state = JobState::started();
                break Some((id, job.status.path.clone(), job.action.clone(), Arc::clone(&job.cancel), Arc::clone(&job.stop)));
            }
        };
        let Some((id, path, action, cancel, stop)) = next else { break };
        shared.emit(QueueEvent::JobStarted { id });

        let began = Instant::now();
        let state = {
            let _awake = cpu::KeepAwake::new();
            run_job(shared, id, &path, &action, &cancel, &stop)
        };
        let worked = began.elapsed();

        let mut st = shared.lock();
        st.advance_clock(Instant::now(), shared.cpu.is_paused());
        st.running[pool] -= 1;
        // Rest only when another file waits; the slot stays taken meanwhile.
        let resting = pool == POOL_GENERAL && !st.pending[POOL_GENERAL].is_empty() && !st.stopping && !st.cancelled;
        if resting {
            st.resting += 1;
        }
        let job = &mut st.jobs[id];
        job.status.state = state.clone();
        if state.is_final() && state != JobState::Stopped {
            job.status.segments = None;
        }
        let size = job.status.size;
        if !matches!(state, JobState::Cancelled | JobState::Stopped) {
            st.done_bytes[pool] += size;
        }
        drop(st);
        shared.save_job(id, &state);
        shared.changed.notify_all();
        shared.emit(QueueEvent::JobFinished { id, state });
        if resting {
            rest(shared, worked);
        }
    }

    let mut st = shared.lock();
    st.live_workers -= 1;
    let last = st.live_workers == 0;
    drop(st);
    if last {
        finish_queue(shared);
    }
}

/// Whether the run ended by a stop with files still to do.
fn stopped_with_files_left(st: &State) -> bool {
    !st.cancelled && st.stopping && st.jobs.iter().any(|j| matches!(j.status.state, JobState::Pending | JobState::Stopped))
}

/// The last worker is done: ends the session in the saved run and tells the subscribers.
fn finish_queue(shared: &Shared) {
    let st = shared.lock();
    let stopped = stopped_with_files_left(&st);
    let end = if st.cancelled {
        SessionEnd::Cancelled
    } else if stopped {
        SessionEnd::Stopped
    } else {
        SessionEnd::Finished
    };
    drop(st);
    // The saved run is settled before the queue reports finished, so whoever waits on it
    // finds the file as it will stay.
    if let Some(mut sv) = shared.saving().take() {
        sv.count();
        if let Some(s) = sv.session() {
            s.stopped = Some(now_unix().max(s.started));
            s.end = Some(end);
        }
        if let Some(session) = sv.run.sessions.last().cloned() {
            let _ = saved::log_session(&sv.log, &LoggedSession::of(&sv.run, &session));
        }
        if end == SessionEnd::Stopped {
            sv.write(false);
        } else {
            let _ = std::fs::remove_file(&sv.path);
            if let Some(root) = &shared.work_root {
                let _ = std::fs::remove_dir_all(root);
            }
        }
    }
    let mut st = shared.lock();
    st.advance_clock(Instant::now(), shared.cpu.is_paused());
    st.finished = true;
    st.paused_since = None;
    st.paused = false;
    let totals = st.totals();
    drop(st);
    // Release the OS run lock after saved-run.json is written/removed and before notifying
    // subscribers, so UI handlers calling load_saved_run() on QueueFinished succeed immediately.
    *shared.run_lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
    shared.changed.notify_all();
    shared.emit(QueueEvent::QueueFinished { totals, stopped });
    shared.subscribers.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// How often held workers look at the CPU limit again.
const CPU_POLL: Duration = Duration::from_millis(200);

/// After a file that took `worked`, holds this worker's slot for as long as the CPU limit
/// asks (none at a whole number of processors, more below one). Follows changes to the
/// limit while resting; cancel ends it at once.
fn rest(shared: &Shared, worked: Duration) {
    let since = Instant::now();
    let mut st = shared.lock();
    while !st.cancelled && !st.stopping {
        let left = match shared.cpu.rest_after(worked) {
            Some(r) => match r.checked_sub(since.elapsed()) {
                Some(left) if !left.is_zero() => left,
                _ => break,
            },
            None => CPU_POLL, // paused: wait for the limit to go up
        };
        st = shared.changed.wait_timeout(st, left.min(CPU_POLL)).unwrap_or_else(|e| e.into_inner()).0;
    }
    st.resting -= 1;
    drop(st);
    shared.changed.notify_all();
}

/// Runs `f` (an in-process job) in the rayon pool sized to the CPU limit's slots now.
fn in_pool<R: Send>(shared: &Shared, f: impl FnOnce() -> R + Send) -> R {
    let f = || cpu::scoped(&shared.cpu, f);
    match shared.pool(shared.cpu.slots().max(1)) {
        Some(pool) => pool.install(f),
        None => f(),
    }
}

fn run_job(shared: &Arc<Shared>, id: JobId, path: &Path, action: &Action, cancel: &AtomicBool, stop: &AtomicBool) -> JobState {
    let on_stage = |stage: Stage| {
        let mut st = shared.lock();
        let state = &mut st.jobs[id].status.state;
        if let JobState::Running { stage: now, .. } = state
            && *now == stage
        {
            return;
        }
        *state = JobState::Running { stage, fraction: None, speed: None, eta: None };
        drop(st);
        shared.emit(QueueEvent::JobStage { id, stage });
    };
    let outcome = match action {
        Action::Shrink(s) => {
            in_pool(shared, || pipeline::run_staged(&**s, path, &shared.options, &shared.journal, &on_stage))
        }
        Action::Video(v) => {
            let began = Instant::now();
            let meter = Mutex::new(SpeedMeter::default());
            let on_progress = |p: &Progress| {
                // ffmpeg's own speed is the average since the start, and the first frames only
                // fill the encoder's queue: at a low CPU limit it promises far too much.
                let p = &Progress { speed: meter.lock().unwrap_or_else(|e| e.into_inner()).add(Instant::now(), p.out_time, shared.cpu.percent()), ..*p };
                let fraction = p.fraction.clamp(0.0, 1.0) as f32;
                let speed = p.speed.filter(|s| s.is_finite() && *s > 0.0).map(|s| s as f32);
                let eta = p.speed.and_then(|_| video_eta(p, began.elapsed()));
                let mut st = shared.lock();
                st.advance_clock(Instant::now(), shared.cpu.is_paused());
                if !matches!(st.jobs[id].status.state, JobState::Running { stage: Stage::Shrinking, .. }) {
                    return;
                }
                st.jobs[id].status.state = JobState::Running { stage: Stage::Shrinking, fraction: Some(fraction), speed, eta };
                drop(st);
                shared.emit(QueueEvent::JobProgress { id, fraction, speed, eta });
            };
            let on_segments = |kept: usize, total: usize| {
                let mut st = shared.lock();
                st.jobs[id].status.segments = (total > 0).then_some((kept, total));
                drop(st);
                shared.save_segments(id, kept, total);
                shared.emit(QueueEvent::JobSegments { id, kept, total });
            };
            let job = VideoJob { video: v, cancel, on_progress: &on_progress, work_root: shared.work_root.as_deref(), on_segments: &on_segments };
            let outcome = cpu::scoped(&shared.cpu, || pipeline::run_staged(&job, path, &shared.options, &shared.journal, &on_stage));
            let was_cancelled = matches!(&outcome.status, Status::Failed(m) if is_cancel_message(m));
            let keep = stop.load(Ordering::Relaxed) && was_cancelled;
            if let Some(root) = &shared.work_root
                && !keep
            {
                let _ = std::fs::remove_dir_all(segments::work_dir(root, path));
            }
            outcome
        }
    };
    let was_cancelled = matches!(&outcome.status, Status::Failed(m) if is_cancel_message(m));
    match outcome.status {
        Status::Replaced { id: swap, original, .. } => {
            let note = match original {
                OriginalFate::KeptAt { backup, error } => {
                    Some(format!("original could not be recycled ({error}); it is at {}", backup.display()))
                }
                OriginalFate::Recycled | OriginalFate::Deleted => None,
            };
            JobState::Done { saved: outcome.bytes_before.saturating_sub(outcome.bytes_after), swap: Some(swap), note }
        }
        _ if stop.load(Ordering::Relaxed) && was_cancelled => JobState::Stopped,
        _ if cancel.load(Ordering::Relaxed) && was_cancelled => JobState::Cancelled,
        Status::Skipped(reason) => JobState::Skipped { reason },
        Status::Failed(error) => JobState::Failed { error },
    }
}

fn is_cancel_message(m: &str) -> bool {
    m == "cancelled" || m == "encode cancelled" || m.ends_with(": cancelled")
}

/// The video shrinker with this job's cancel flag and progress callback, so it can go
/// through `pipeline::run` like any other shrinker.
struct VideoJob<'a> {
    video: &'a VideoShrinker,
    cancel: &'a AtomicBool,
    on_progress: &'a (dyn Fn(&Progress) + Sync),
    /// With a saved run: long encodes run in segments kept under this folder.
    work_root: Option<&'a Path>,
    on_segments: &'a (dyn Fn(usize, usize) + Sync),
}

impl Shrinker for VideoJob<'_> {
    fn name(&self) -> &'static str {
        self.video.name()
    }
    fn accepts(&self, path: &Path) -> bool {
        self.video.accepts(path)
    }
    fn estimate_ratio(&self, path: &Path) -> f64 {
        self.video.estimate_ratio(path)
    }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Skip::Failed("cancelled".into()));
        }
        self.video.shrink_resumable(input, output, self.work_root, &|p| (self.on_progress)(&p), self.on_segments, self.cancel)
    }
    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        self.video.verify_with_cancel(original, candidate, self.cancel)
    }
}

/// How fast an encode has been going lately: media seconds per second over the last
/// [`SpeedMeter::WINDOW`] at one CPU limit. Frames come out in bursts, hence the long window.
#[derive(Default)]
pub(super) struct SpeedMeter {
    /// (when, position in the output), oldest first.
    samples: VecDeque<(Instant, f64)>,
    cpu_percent: u8,
}

impl SpeedMeter {
    pub(super) const WINDOW: Duration = Duration::from_secs(60);
    /// Nothing is said before this much was watched.
    const SETTLE: Duration = Duration::from_secs(3);

    pub(super) fn add(&mut self, now: Instant, out_time: f64, cpu_percent: u8) -> Option<f64> {
        // Another limit, paused, asleep, or a new pass over the file: start watching again.
        if std::mem::replace(&mut self.cpu_percent, cpu_percent) != cpu_percent
            || self.samples.back().is_some_and(|&(t, at)| now.duration_since(t) >= Self::WINDOW || out_time < at)
        {
            self.samples.clear();
        }
        if out_time <= 0.0 {
            return None;
        }
        self.samples.push_back((now, out_time));
        // Keep one sample at or beyond the window's edge.
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= Self::WINDOW {
            self.samples.pop_front();
        }
        let &(t0, at0) = self.samples.front()?;
        let secs = now.duration_since(t0);
        let speed = (out_time - at0) / secs.as_secs_f64();
        (secs >= Self::SETTLE && speed > 0.0).then_some(speed)
    }
}

/// Time left for a video encode: what is left of the media at ffmpeg's reported speed, or
/// failing that the time so far scaled by the fraction still to go. `None` until there is
/// something to go by.
pub(super) fn video_eta(p: &Progress, elapsed: Duration) -> Option<Duration> {
    let f = p.fraction.clamp(0.0, 1.0);
    if f <= 0.0 {
        return None;
    }
    if f >= 1.0 {
        return Some(Duration::ZERO);
    }
    let secs = match p.speed.filter(|s| s.is_finite() && *s > 0.0) {
        Some(speed) if p.out_time > 0.0 => (p.out_time / f - p.out_time) / speed,
        _ => elapsed.as_secs_f64() * (1.0 - f) / f,
    };
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs))
}

// `pipeline::Options` has a test-only field, so the update is needed in test builds.
#[allow(clippy::needless_update)]
fn pipeline_options(opts: QueueOptions) -> pipeline::Options {
    pipeline::Options {
        min_saving: opts.min_saving,
        keep_any_lossless: opts.keep_any_lossless,
        tight_disk: opts.tight_disk,
        free_space_margin: opts.free_space_margin,
        recycler: opts.recycler,
        ..pipeline::Options::default()
    }
}

/// Refuses to start when the biggest job cannot fit its temp copy (same rule as
/// `pipeline::run`'s per-file check).
fn check_free_space(jobs: &[PlannedJob], opts: &QueueOptions) -> Result<(), StartError> {
    let mut avail: HashMap<PathBuf, Option<u64>> = HashMap::new();
    let mut worst: Option<(u64, &PlannedJob, u64)> = None;
    for job in jobs {
        let dir = job.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let free = *avail.entry(dir.to_path_buf()).or_insert_with(|| fs4::available_space(dir).ok());
        let Some(free) = free else { continue };
        let copy = if opts.tight_disk {
            ((job.size as f64) * (job.estimated_ratio.clamp(0.0, 1.0) * 1.25).min(1.0)).ceil() as u64
        } else {
            job.size
        };
        let needed = copy.saturating_add(opts.free_space_margin);
        if needed > free && worst.is_none_or(|(n, _, _)| needed > n) {
            worst = Some((needed, job, free));
        }
    }
    match worst {
        Some((needed, job, available)) => {
            Err(StartError::NotEnoughSpace { path: job.path.clone(), needed, available })
        }
        None => Ok(()),
    }
}

/// Background priority (lower CPU and I/O priority) for the calling worker thread on Windows.
fn lower_thread_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        // SAFETY: GetCurrentThread returns a pseudo-handle that is always valid for the caller.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn clock_ignores_sleep_jump_and_idle_video_pool() {
        let t0 = Instant::now();
        let mut st = State {
            jobs: Vec::new(),
            pending: [VecDeque::new(), VecDeque::new()],
            paused: false,
            cancelled: false,
            stopping: false,
            starts_left: None,
            finished: false,
            live_workers: 1,
            paused_since: None,
            active_elapsed_secs: 0.0,
            pool_active_secs: [0.0, 0.0],
            last_clock: t0,
            done_bytes: [0, 0],
            running: [1, 0], // Only POOL_GENERAL is busy; POOL_VIDEO is waiting.
            resting: 0,
        };
        st.advance_clock(t0 + Duration::from_secs(2), false);
        assert!((st.active_elapsed_secs - 2.0).abs() < 1e-6);
        assert!((st.pool_active_secs[POOL_GENERAL] - 2.0).abs() < 1e-6);
        assert_eq!(st.pool_active_secs[POOL_VIDEO], 0.0);

        // Simulated 60s sleep jump must NOT inflate active elapsed or pool busy time.
        st.advance_clock(t0 + Duration::from_secs(62), false);
        assert!((st.active_elapsed_secs - 2.0).abs() < 1e-6);
        assert!((st.pool_active_secs[POOL_GENERAL] - 2.0).abs() < 1e-6);
        assert_eq!(st.pool_active_secs[POOL_VIDEO], 0.0);
    }
}
