//! Plain data the queue reports: per-job state, totals and push events.

use std::path::PathBuf;
use std::time::Duration;

use crate::journal::SwapId;
pub use crate::pipeline::Stage;

/// Index of a job in the `Vec<PlannedJob>` given to `Queue::start` (stable for the run).
pub type JobId = usize;

/// Where one job stands.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Pending,
    /// `stage` is where the file is. `fraction` is 0.0..=1.0
    /// while a video encodes, `None` otherwise (no real percent: show the stage). `speed`
    /// (times real time) and `eta` (time left for this file) come with video progress.
    Running { stage: Stage, fraction: Option<f32>, speed: Option<f32>, eta: Option<Duration> },
    /// The file is smaller now. `swap` is the journal id for `confirm`/`undo`. `note` carries a warning, e.g. the original could not be recycled
    /// and still sits next to the file.
    Done { saved: u64, swap: Option<SwapId>, note: Option<String> },
    /// Left unchanged on purpose (not worth it, below threshold, no space, unsupported...).
    Skipped { reason: String },
    /// Left unchanged because something went wrong.
    Failed { error: String },
    /// Cancelled before it finished; the file is unchanged.
    Cancelled,
    /// Stopped part-way by [`super::QueueHandle::stop`]; the file is unchanged and the job
    /// is still to do in the saved run (a video keeps its finished segments).
    Stopped,
}

impl JobState {
    /// A job that has just started.
    pub fn started() -> Self {
        JobState::Running { stage: Stage::Shrinking, fraction: None, speed: None, eta: None }
    }

    /// No further change will happen to this job.
    pub fn is_final(&self) -> bool {
        !matches!(self, JobState::Pending | JobState::Running { .. })
    }
}

/// One row of the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct JobStatus {
    pub id: JobId,
    pub path: PathBuf,
    pub label: String,
    pub lossy: bool,
    pub size: u64,
    pub estimated_saving: u64,
    pub state: JobState,
    /// Video segments kept so far, as (kept, total), for an encode that runs in segments.
    pub segments: Option<(usize, usize)>,
}

/// Summary over all jobs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub files_total: usize,
    /// Jobs in a final state (done, skipped, failed or cancelled).
    pub files_finished: usize,
    /// Jobs that made their file smaller.
    pub files_done: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub files_cancelled: usize,
    pub bytes_saved: u64,
    /// Sum of the planned estimates, for a "saved X of ~Y" bar.
    pub bytes_estimated: u64,
    /// Rough time left, from the throughput so far; `None` until there is something to go by.
    pub eta: Option<Duration>,
    /// Time spent running, pauses excluded.
    pub elapsed: Duration,
}

/// A copy of the queue's state at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueStatus {
    pub jobs: Vec<JobStatus>,
    pub totals: Totals,
    pub paused: bool,
    /// `cancel()` was called; running jobs are winding down.
    pub cancelling: bool,
    /// `stop()` was called (or a stop rule fired); running jobs are winding down and what is
    /// left stays in the saved run.
    pub stopping: bool,
    /// Files still to finish before the run stops on its own (`stop_after`), if set.
    pub stop_after: Option<usize>,
    /// Every worker has stopped; nothing will change any more.
    pub finished: bool,
}

/// Pushed to every subscriber (`QueueHandle::subscribe`).
#[derive(Debug, Clone, PartialEq)]
pub enum QueueEvent {
    JobStarted { id: JobId },
    /// The job moved to another stage (verifying, swapping in). Clears video progress.
    JobStage { id: JobId, stage: Stage },
    /// Video encode progress, about twice a second: `speed` is times real time as ffmpeg
    /// reports it, `eta` the time left for this file.
    JobProgress { id: JobId, fraction: f32, speed: Option<f32>, eta: Option<Duration> },
    /// The job reached a final state.
    JobFinished { id: JobId, state: JobState },
    Paused,
    Resumed,
    Cancelling,
    /// The run is stopping (Stop, or a stop rule); it can be resumed later.
    Stopping,
    /// A video encoding in segments kept another one: `kept` of `total` are saved.
    JobSegments { id: JobId, kept: usize, total: usize },
    /// Every worker has stopped. Always the last event. `stopped`: the run stopped with
    /// files left, which stay in the saved run.
    QueueFinished { totals: Totals, stopped: bool },
}
