//! Runs that can stop and resume: the saved queue of a run that is going or was stopped
//! (`saved-run.json` next to the journal), and the log of every session of every run
//! (`runs.jsonl`). The queue keeps both up to date when [`super::QueueOptions::save`] is set;
//! the swaps themselves stay in the journal, which is what crash recovery trusts.

use std::fs;
use std::io::{self, BufRead, Seek, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::registry::PlannedJob;
use super::status::JobState;
use crate::journal::{Entry, SwapId, SwapState, now_unix};

/// Saved queue file name, next to the journal.
pub const SAVED_RUN: &str = "saved-run.json";
/// Session log file name, next to the journal.
pub const RUN_LOG: &str = "runs.jsonl";
/// Folder of video segments being kept between sessions, next to the journal.
pub const WORK_DIR: &str = "work";
/// Exclusive OS lock held while a shrink queue is actively running.
pub const RUN_LOCK: &str = "run.lock";

const VERSION: u32 = 1;

fn beside(journal: &Path, name: &str) -> PathBuf {
    journal.with_file_name(name)
}

/// Where the saved queue of the journal at `journal` lives.
pub fn saved_run_path(journal: &Path) -> PathBuf {
    beside(journal, SAVED_RUN)
}

/// Where the session log of the journal at `journal` lives.
pub fn run_log_path(journal: &Path) -> PathBuf {
    beside(journal, RUN_LOG)
}

/// Where video segments of the journal at `journal` are kept.
pub fn work_root(journal: &Path) -> PathBuf {
    beside(journal, WORK_DIR)
}

/// Where the active-run OS lock file of `journal` lives.
pub fn run_lock_path(journal: &Path) -> PathBuf {
    beside(journal, RUN_LOCK)
}

/// Exclusive OS lock held for the lifetime of an active shrink run so a second
/// LostByte instance never settles, rewrites, or deletes files belonging to it.
pub struct RunLock {
    _file: fs::File,
}

impl RunLock {
    /// Tries to acquire the exclusive active-run lock next to `journal`.
    /// Returns `Ok(None)` if another handle currently holds the lock.
    pub fn try_acquire(journal: &Path) -> io::Result<Option<RunLock>> {
        let path = run_lock_path(journal);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = file.seek(io::SeekFrom::Start(0));
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                Ok(Some(RunLock { _file: file }))
            }
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Returns `true` if another active shrink queue currently holds `run.lock`.
pub fn is_run_locked(journal: &Path) -> bool {
    if !run_lock_path(journal).exists() {
        return false;
    }
    match RunLock::try_acquire(journal) {
        Ok(None) => true,
        Ok(Some(_lock)) => false,
        Err(_) => false,
    }
}

fn locked_err() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "another LostByte instance is currently shrinking files",
    )
}

/// One file of a saved run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedJob {
    pub path: PathBuf,
    pub size: u64,
    pub label: String,
    pub lossy: bool,
    pub estimated_ratio: f64,
    pub estimated_saving: u64,
    /// The caller's own note to rebuild the action from ([`PlannedJob::tag`]).
    #[serde(default)]
    pub tag: String,
    pub state: SavedState,
    /// Video segments kept so far, as (kept, total), when the encode runs in segments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<(usize, usize)>,
}

impl SavedJob {
    pub fn from_planned(p: &PlannedJob) -> SavedJob {
        SavedJob {
            path: p.path.clone(),
            size: p.size,
            label: p.label.clone(),
            lossy: p.lossy,
            estimated_ratio: p.estimated_ratio,
            estimated_saving: p.estimated_saving,
            tag: p.tag.clone(),
            state: SavedState::Pending,
            segments: None,
        }
    }
}

/// Where a saved file stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SavedState {
    /// Still to do (or stopped part-way, which picks up from its kept segments).
    Pending,
    Done { saved: u64, swap: Option<SwapId> },
    Skipped { reason: String },
    Failed { error: String },
    Cancelled,
}

impl SavedState {
    pub fn is_final(&self) -> bool {
        !matches!(self, SavedState::Pending)
    }

    /// The saved form of a queue job state; running and stopped jobs are still to do.
    pub fn from_job(state: &JobState) -> SavedState {
        match state {
            JobState::Done { saved, swap, .. } => SavedState::Done { saved: *saved, swap: *swap },
            JobState::Skipped { reason } => SavedState::Skipped { reason: reason.clone() },
            JobState::Failed { error } => SavedState::Failed { error: error.clone() },
            JobState::Cancelled => SavedState::Cancelled,
            JobState::Pending | JobState::Running { .. } | JobState::Stopped => SavedState::Pending,
        }
    }

    /// The queue job state a resumed run starts this file in.
    pub fn to_job(&self) -> JobState {
        match self {
            SavedState::Pending => JobState::Pending,
            SavedState::Done { saved, swap } => JobState::Done { saved: *saved, swap: *swap, note: None },
            SavedState::Skipped { reason } => JobState::Skipped { reason: reason.clone() },
            SavedState::Failed { error } => JobState::Failed { error: error.clone() },
            SavedState::Cancelled => JobState::Cancelled,
        }
    }
}

/// How a session of a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEnd {
    /// Stop was pressed (or a stop rule fired); the run can be resumed.
    Stopped,
    /// Every file was dealt with.
    Finished,
    /// Cancel was pressed; the run is over.
    Cancelled,
    /// The app closed or the PC went off while it ran; the run can be resumed.
    Interrupted,
}

/// One stretch of work on a run, from Start or Resume until it stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSession {
    /// Unix seconds.
    pub started: u64,
    /// Unix seconds; `None` while it runs (or if it never ended cleanly).
    #[serde(default)]
    pub stopped: Option<u64>,
    /// Files made smaller in this session.
    pub files_done: usize,
    pub bytes_saved: u64,
    #[serde(default)]
    pub end: Option<SessionEnd>,
}

/// A run's queue on disk: every file with its state, the caller's settings and the sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRun {
    pub version: u32,
    /// Unix milliseconds when the run first started; identifies it in the session log.
    pub id: u64,
    /// The caller's settings for the run (preset, options...), given back unchanged.
    #[serde(default)]
    pub settings: serde_json::Value,
    pub jobs: Vec<SavedJob>,
    #[serde(default)]
    pub sessions: Vec<RunSession>,
    /// Unix seconds of the last write, the best guess for when an interrupted session ended.
    #[serde(default)]
    pub saved_at: u64,
}

impl SavedRun {
    pub fn new(jobs: &[PlannedJob], settings: serde_json::Value) -> SavedRun {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        SavedRun { version: VERSION, id, settings, jobs: jobs.iter().map(SavedJob::from_planned).collect(), sessions: Vec::new(), saved_at: now_unix() }
    }

    /// Reads the saved run at `path`; `Ok(None)` when there is none.
    pub fn load(path: &Path) -> io::Result<Option<SavedRun>> {
        match fs::read(path) {
            Ok(bytes) => {
                let run: SavedRun = serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if run.version > VERSION {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "saved run from a newer LostByte"));
                }
                Ok(Some(run))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Writes the run to `path` atomically (temp file, fsync, rename).
    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        self.saved_at = now_unix();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec(self).map_err(io::Error::other)?)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    }

    pub fn files_total(&self) -> usize {
        self.jobs.len()
    }

    /// Files still to do.
    pub fn files_left(&self) -> usize {
        self.jobs.iter().filter(|j| !j.state.is_final()).count()
    }

    /// Files made smaller over every session.
    pub fn files_done(&self) -> usize {
        self.jobs.iter().filter(|j| matches!(j.state, SavedState::Done { .. })).count()
    }

    pub fn bytes_saved(&self) -> u64 {
        self.jobs.iter().map(|j| if let SavedState::Done { saved, .. } = j.state { saved } else { 0 }).sum()
    }

    /// The session that did not end cleanly (app closed, PC off), if the last one is open.
    pub fn open_session(&self) -> Option<&RunSession> {
        self.sessions.last().filter(|s| s.end.is_none())
    }

    /// Settles a run whose last session never ended (the app was closed or the PC went off
    /// while it ran): that session ends as [`SessionEnd::Interrupted`] at the last save, and
    /// files the journal shows were swapped in since the run began count as done. Returns
    /// the session it closed, for the log.
    pub fn settle(&mut self, journal: &[Entry]) -> Option<RunSession> {
        let since = self.id / 1000;
        let mut found = 0usize;
        let mut saved = 0u64;
        for job in self.jobs.iter_mut().filter(|j| !j.state.is_final()) {
            let hit = journal.iter().rev().find(|e| {
                same_path(&e.original, &job.path)
                    && e.time + 1 >= since
                    && matches!(e.state, SwapState::Swapped | SwapState::OriginalRecycled | SwapState::OriginalDeleted | SwapState::Confirmed)
            });
            if let Some(e) = hit {
                job.state = SavedState::Done { saved: e.bytes_saved(), swap: Some(e.id) };
                job.segments = None;
                found += 1;
                saved += e.bytes_saved();
            }
        }
        let at = self.saved_at;
        let s = self.sessions.last_mut().filter(|s| s.end.is_none())?;
        s.end = Some(SessionEnd::Interrupted);
        s.stopped = Some(s.stopped.unwrap_or(at).max(s.started));
        s.files_done += found;
        s.bytes_saved += saved;
        Some(s.clone())
    }
}

/// One line of the session log: a session of a run, once it ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoggedSession {
    /// [`SavedRun::id`] of its run.
    pub run: u64,
    /// 1 for the first session of the run.
    pub number: usize,
    #[serde(flatten)]
    pub session: RunSession,
    pub files_total: usize,
    /// Files still to do when it ended.
    pub files_left: usize,
}

impl LoggedSession {
    pub fn of(run: &SavedRun, session: &RunSession) -> LoggedSession {
        let number = run.sessions.iter().position(|s| s == session).map_or(run.sessions.len(), |i| i + 1);
        LoggedSession { run: run.id, number, session: session.clone(), files_total: run.files_total(), files_left: run.files_left() }
    }
}

/// Adds `entry` to the session log at `path`.
pub fn log_session(path: &Path, entry: &LoggedSession) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_vec(entry).map_err(io::Error::other)?;
    line.push(b'\n');
    f.write_all(&line)?;
    f.sync_all()
}

/// Every logged session, oldest first. Lines that do not parse (a torn last line) are skipped.
pub fn run_log(path: &Path) -> io::Result<Vec<LoggedSession>> {
    let f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect())
}

/// The saved run of `journal`, settled (see [`SavedRun::settle`]) and written back, with the
/// interrupted session logged. `Ok(None)` when there is none, or when nothing is left to do
/// (then the file is removed). A damaged file is renamed `saved-run.corrupt.json`.
pub fn load_saved_run(journal: &Path) -> io::Result<Option<SavedRun>> {
    if is_run_locked(journal) {
        return Err(locked_err());
    }
    let path = saved_run_path(journal);
    let mut run = match SavedRun::load(&path) {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let _ = fs::rename(&path, path.with_file_name("saved-run.corrupt.json"));
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if run.open_session().is_some() {
        let entries = super::open_journal(journal).and_then(|j| j.entries()).unwrap_or_default();
        if let Some(s) = run.settle(&entries) {
            let _ = log_session(&run_log_path(journal), &LoggedSession::of(&run, &s));
        }
        let root = work_root(journal);
        for job in run.jobs.iter().filter(|j| matches!(j.state, SavedState::Done { .. })) {
            let _ = fs::remove_dir_all(crate::video::segments::work_dir(&root, &job.path));
        }
        run.save(&path)?;
    }
    if run.files_left() == 0 {
        discard_saved_run(journal)?;
        return Ok(None);
    }
    Ok(Some(run))
}

/// Drops the saved run of `journal`, the video segments kept for it and the half-written
/// copies a killed run left next to its unfinished files.
pub fn discard_saved_run(journal: &Path) -> io::Result<()> {
    if is_run_locked(journal) {
        return Err(locked_err());
    }
    if let Ok(Some(run)) = SavedRun::load(&saved_run_path(journal)) {
        for job in run.jobs.iter().filter(|j| !j.state.is_final()) {
            let temp = crate::temp_output_for(&job.path);
            let is_file = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
            // Without the original in place the copy may be all that is left: keep it.
            // A folder above it may have become a link since the run: the copy is not ours then.
            let ours = !crate::pipeline::has_symlink_ancestor_strict(&job.path) && !crate::is_protected_path(&job.path);
            if ours && is_file(&job.path) && is_file(&temp) {
                let _ = crate::pipeline::meta::remove_file_force(&temp);
            }
        }
    }
    let _ = fs::remove_dir_all(work_root(journal));
    match fs::remove_file(saved_run_path(journal)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
            if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
                format!(r"\\{rest}")
            } else {
                s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\\.\")).unwrap_or(&s).to_string()
            }
        };
        norm(a) == norm(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn same_path_normalizes_verbatim_and_unc_and_settle_cleans_work() {
        assert!(same_path(Path::new(r"\\?\C:\Dir/a.mp4"), Path::new(r"c:\dir\a.mp4")));
        assert!(same_path(Path::new(r"\\?\UNC\Srv\Share/a.mp4"), Path::new(r"\\srv\share\a.mp4")));

        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        let file = dir.path().join("clip.mp4");
        let work = crate::video::segments::work_dir(&work_root(&journal), &file);
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("seg0.mkv"), b"x").unwrap();

        let mut run = SavedRun {
            version: 1,
            id: 1,
            saved_at: 100,
            settings: serde_json::Value::Null,
            jobs: vec![
                SavedJob {
                    path: file.clone(),
                    size: 1000,
                    label: "video".into(),
                    lossy: true,
                    estimated_ratio: 0.5,
                    estimated_saving: 500,
                    tag: String::new(),
                    state: SavedState::Pending,
                    segments: Some((1, 2)),
                },
                SavedJob {
                    path: dir.path().join("other.mp4"),
                    size: 1000,
                    label: "video".into(),
                    lossy: true,
                    estimated_ratio: 0.5,
                    estimated_saving: 500,
                    tag: String::new(),
                    state: SavedState::Pending,
                    segments: None,
                },
            ],
            sessions: vec![RunSession {
                started: 100,
                stopped: None,
                end: None,
                files_done: 0,
                bytes_saved: 0,
            }],
        };
        run.save(&saved_run_path(&journal)).unwrap();
        let j = super::super::open_journal(&journal).unwrap();
        let verbatim = PathBuf::from(format!(r"\\?\{}", file.display()));
        j.append(&crate::journal::Record::Planned {
            id: 1,
            time: 120,
            shrinker: "video".into(),
            original: verbatim,
            candidate: dir.path().join("clip.mp4.lostbyte-tmp"),
            backup: dir.path().join(".clip.mp4.lostbyte-orig-1"),
            target: None,
            size_before: 1000,
            size_after: 400,
            lossy: true,
        })
        .unwrap();
        j.append(&crate::journal::Record::Swapped { id: 1 }).unwrap();
        j.append(&crate::journal::Record::OriginalRecycled { id: 1 }).unwrap();

        let loaded = load_saved_run(&journal).unwrap().unwrap();
        assert!(matches!(loaded.jobs[0].state, SavedState::Done { saved: 600, swap: Some(1), .. }));
        assert!(!work.exists(), "settled job work dir must be cleaned up");
    }

    #[test]
    fn discard_removes_half_written_copies_of_unfinished_files() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        let job = |name: &str, state| SavedJob {
            path: dir.path().join(name),
            size: 1000,
            label: "video".into(),
            lossy: true,
            estimated_ratio: 0.5,
            estimated_saving: 500,
            tag: String::new(),
            state,
            segments: None,
        };
        let jobs = vec![
            job("half.mp4", SavedState::Pending),
            // The original is not there: its copy may be all that is left, so it stays.
            job("gone.mp4", SavedState::Pending),
            job("done.mp4", SavedState::Cancelled),
            // Its folder is a link by now: what is behind it is someone else's.
            job(r"link\clip.mp4", SavedState::Pending),
        ];
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(dir.path().join("link")).arg(&other).output();
        assert!(made.unwrap().status.success());
        let tmp = |i: usize| crate::temp_output_for(&jobs[i].path);
        for i in [0, 2, 3] {
            fs::write(&jobs[i].path, b"original").unwrap();
        }
        for i in 0..4 {
            fs::write(tmp(i), b"part").unwrap();
        }
        let (half, gone, done, linked) = (tmp(0), tmp(1), tmp(2), tmp(3));
        let original = jobs[0].path.clone();
        let mut run =
            SavedRun { version: 1, id: 1, saved_at: 1, settings: serde_json::Value::Null, jobs, sessions: vec![] };
        run.save(&saved_run_path(&journal)).unwrap();

        discard_saved_run(&journal).unwrap();
        assert!(!half.exists(), "half-written copy left behind");
        assert_eq!(fs::read(original).unwrap(), b"original");
        assert!(gone.exists() && done.exists() && linked.exists());
        assert!(!saved_run_path(&journal).exists());
    }

    #[test]
    fn run_lock_blocks_load_and_discard_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        let file = dir.path().join("clip.mp4");
        let work = crate::video::segments::work_dir(&work_root(&journal), &file);
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("seg-0000.mp4"), b"abc").unwrap();

        let mut run = SavedRun {
            version: 1,
            id: 42,
            saved_at: 100,
            settings: serde_json::Value::Null,
            jobs: vec![SavedJob {
                path: file,
                size: 1000,
                label: "video".into(),
                lossy: true,
                estimated_ratio: 0.5,
                estimated_saving: 500,
                tag: "video".into(),
                state: SavedState::Pending,
                segments: Some((1, 2)),
            }],
            sessions: vec![RunSession {
                started: 100,
                stopped: None,
                end: None,
                files_done: 0,
                bytes_saved: 0,
            }],
        };
        let saved_path = saved_run_path(&journal);
        run.save(&saved_path).unwrap();
        let before = fs::read_to_string(&saved_path).unwrap();

        let lock = RunLock::try_acquire(&journal).unwrap().expect("first lock succeeds");
        assert!(is_run_locked(&journal));
        assert!(RunLock::try_acquire(&journal).unwrap().is_none());
        assert_eq!(load_saved_run(&journal).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(discard_saved_run(&journal).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(fs::read_to_string(&saved_path).unwrap(), before);
        assert!(work.join("seg-0000.mp4").exists());

        drop(lock);
        assert!(!is_run_locked(&journal));
        let loaded = load_saved_run(&journal).unwrap().unwrap();
        assert_eq!(loaded.files_left(), 1);
    }
}
