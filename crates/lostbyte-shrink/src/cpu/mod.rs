//! The live CPU limit: one value from 0 to 100 percent of the whole PC that can be changed
//! while a run is going, and takes effect within a second.
//!
//! - Child processes (ffmpeg, ffprobe, qpdf) started through [`spawn`] or [`output`] while a
//!   limit is in scope ([`scoped`]) join one Windows Job Object per limit, with a hard CPU
//!   rate cap that [`CpuLimit::set`] changes on the running processes, and are pinned to as
//!   many processors as the limit allows, which follows the limit too. At 0% their threads
//!   are also suspended, and resumed when the limit goes up again.
//! - In-process work (PNG, JPEG, PDF via lopdf) is paced by the queue between files:
//!   [`CpuLimit::slots`] says how many files may run at once and [`CpuLimit::rest_after`]
//!   how long a worker rests after one, so the average matches the limit.
//!
//! 0% means paused. Elsewhere than Windows the child cap is not available; the in-process
//! pacing and the pause between files still apply.

#[cfg(windows)]
mod windows;

use std::cell::RefCell;
use std::io;
use std::process::{Child, Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// SVT-AV1 started for 6 threads runs 2 to 4 times faster on a free PC than one started for
/// 2, and as fast at a low limit; it takes about 0.6 GB more memory for a 1080p video.
const MIN_CHILD_THREADS: usize = 6;

/// A CPU limit shared by a run and the UI. Cheap to clone; every clone is the same limit.
#[derive(Clone)]
pub struct CpuLimit {
    inner: Arc<Inner>,
}

struct Inner {
    percent: AtomicU8,
    released: AtomicBool,
    cores: usize,
    /// Child processes running under this limit; also serialises `set` against `adopt`.
    children: Mutex<Children>,
}

#[derive(Default)]
struct Children {
    next: u64,
    list: Vec<Tracked>,
    #[cfg(windows)]
    job: Option<windows::Job>,
}

struct Tracked {
    key: u64,
    #[cfg(windows)]
    process: windows::Process,
}

impl std::fmt::Debug for CpuLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuLimit").field("percent", &self.percent()).field("cores", &self.inner.cores).finish()
    }
}

impl Default for CpuLimit {
    /// No limit (100%).
    fn default() -> Self {
        CpuLimit::new(100)
    }
}

impl CpuLimit {
    /// A limit of `percent` (clamped to 0..=100) of this PC's logical processors.
    pub fn new(percent: u8) -> CpuLimit {
        CpuLimit::with_cores(percent, std::thread::available_parallelism().map_or(1, |n| n.get()))
    }

    /// Like [`CpuLimit::new`] for a PC with `cores` logical processors (tests, planning).
    pub fn with_cores(percent: u8, cores: usize) -> CpuLimit {
        CpuLimit {
            inner: Arc::new(Inner {
                percent: AtomicU8::new(percent.min(100)),
                released: AtomicBool::new(false),
                cores: cores.max(1),
                children: Mutex::new(Children::default()),
            }),
        }
    }

    /// The limit now, 0..=100.
    pub fn percent(&self) -> u8 {
        self.inner.percent.load(Ordering::Relaxed)
    }

    /// 0% means paused.
    pub fn is_paused(&self) -> bool {
        !self.inner.released.load(Ordering::Acquire) && self.percent() == 0
    }

    pub fn cores(&self) -> usize {
        self.inner.cores
    }

    /// Changes the limit; running child processes follow at once, in-process work from the
    /// next file (or the end of the current rest).
    pub fn set(&self, percent: u8) {
        let percent = percent.min(100);
        let mut children = self.children();
        let old = self.inner.percent.swap(percent, Ordering::Relaxed);
        if self.inner.released.load(Ordering::Acquire) || old == percent {
            return;
        }
        #[cfg(windows)]
        {
            if let Some(job) = &children.job {
                job.set_rate(percent);
            }
            let processors = self.child_processors();
            for t in &mut children.list {
                t.process.pin(processors);
                if percent == 0 {
                    t.process.suspend();
                } else if old == 0 {
                    t.process.resume();
                }
            }
        }
        #[cfg(not(windows))]
        let _ = &mut children;
    }

    /// Resumes any suspended children and lifts a 0% Job Object cap so cancelling or stopping
    /// never deadlocks waiting for a frozen child process. Latches shutdown without changing
    /// [`CpuLimit::percent`].
    pub fn release_for_shutdown(&self) {
        let mut children = self.children();
        self.inner.released.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            if let Some(job) = &children.job {
                job.set_rate(100);
            }
            for t in &mut children.list {
                t.process.pin(0);
                t.process.resume();
            }
        }
        #[cfg(not(windows))]
        let _ = &mut children;
    }

    /// Resumes any suspended children without latching shutdown (used when cancelling one job).
    pub fn resume_children(&self) {
        let mut children = self.children();
        #[cfg(windows)]
        {
            for t in &mut children.list {
                t.process.resume();
            }
        }
        #[cfg(not(windows))]
        let _ = &mut children;
    }

    /// The share of the PC the limit allows, in processors (5% of 8 = 0.4).
    pub fn processors(&self) -> f64 {
        self.inner.cores as f64 * f64::from(self.percent()) / 100.0
    }

    /// How many in-process jobs may run at once: the allowed processors rounded up, at
    /// least 1, at most the PC's processors. 0 while paused.
    pub fn slots(&self) -> usize {
        if self.is_paused() {
            return 0;
        }
        (self.processors().ceil() as usize).clamp(1, self.inner.cores)
    }

    /// Threads a child process started now should use, or 0 (let it decide) without a limit.
    /// One per allowed processor, but not fewer than [`MIN_CHILD_THREADS`]: a child cannot
    /// get more threads later, and with one or two it stays slow after the limit is raised.
    /// The rate cap and [`Self::child_processors`] hold it to the limit whatever it starts.
    pub fn child_threads(&self) -> usize {
        match self.percent() {
            100 => 0,
            _ => self.slots().max(MIN_CHILD_THREADS.min(self.inner.cores)),
        }
    }

    /// Processors running children are held to (0 = all of them).
    #[cfg(windows)]
    fn child_processors(&self) -> usize {
        if self.inner.released.load(Ordering::Acquire) || self.percent() == 100 { 0 } else { self.slots().max(1) }
    }

    /// How long a worker rests after a job that ran for `worked`, so `slots` workers average
    /// out at the allowed processors: below one processor (5% of 8 is 0.4), one worker works
    /// 40% of the time. `None` while paused (wait for the limit to rise instead).
    pub fn rest_after(&self, worked: Duration) -> Option<Duration> {
        let slots = self.slots();
        if slots == 0 {
            return None;
        }
        let duty = (self.processors() / slots as f64).clamp(0.01, 1.0);
        Some(worked.mul_f64(1.0 / duty - 1.0))
    }

    /// Stall timeouts for child processes are stretched by this much: a process held to a
    /// sliver of the CPU reports progress far less often. 1 at 100%, rounds up (e.g. 2 at 80%), up to 20.
    pub fn slowdown(&self) -> u32 {
        match self.percent() {
            0 => 20,
            p => 100u32.div_ceil(u32::from(p)).clamp(1, 20),
        }
    }

    /// CPU time the child processes under this limit have used so far (Windows; `None`
    /// elsewhere or before the first child). What Task Manager shows as their CPU use.
    pub fn child_cpu_time(&self) -> Option<Duration> {
        #[cfg(windows)]
        {
            self.children().job.as_ref().map(windows::Job::cpu_time)
        }
        #[cfg(not(windows))]
        None
    }

    fn children(&self) -> MutexGuard<'_, Children> {

        self.inner.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Puts a just-started child under this limit (Windows: into the Job Object, suspended
    /// at once if the limit is 0). Best effort: if that fails the child runs unlimited.
    /// Keep the guard until the child has exited.
    pub fn adopt(&self, child: &Child) -> Adopted {
        let mut c = self.children();
        let key = c.next;
        c.next += 1;
        #[cfg(windows)]
        {
            let rate = if self.inner.released.load(Ordering::Acquire) { 100 } else { self.percent() };
            if c.job.is_none() {
                c.job = windows::Job::new(rate);
            }
            if let Some(job) = &c.job {
                job.assign(child);
            }
            let mut process = windows::Process::new(child);
            process.pin(self.child_processors());
            if self.is_paused() {
                process.suspend();
            }
            c.list.push(Tracked { key, process });
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            c.list.push(Tracked { key });
        }
        Adopted { limit: self.clone(), key }
    }
}

/// Guard that keeps the system awake while a shrink worker is actively processing a file.
pub struct KeepAwake {
    #[cfg(windows)]
    _inner: windows::KeepAwake,
    #[cfg(not(windows))]
    _inner: std::marker::PhantomData<*const ()>,
}

impl KeepAwake {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            Self { _inner: windows::KeepAwake::new() }
        }
        #[cfg(not(windows))]
        {
            Self { _inner: std::marker::PhantomData }
        }
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

/// A child process under a [`CpuLimit`]; dropping it stops tracking (and resumes, if it was
/// suspended, so an exiting process is never left frozen).
pub struct Adopted {
    limit: CpuLimit,
    key: u64,
}

impl Drop for Adopted {
    fn drop(&mut self) {
        let mut c = self.limit.children();
        c.list.retain(|t| t.key != self.key);
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CpuLimit>> = const { RefCell::new(None) };
}

/// Runs `f` with `limit` as this thread's limit, so child processes [`spawn`]ed inside it
/// (by any shrinker) are put under it.
pub fn scoped<R>(limit: &CpuLimit, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<CpuLimit>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            CURRENT.with(|c| *c.borrow_mut() = prev);
        }
    }
    let prev = CURRENT.with(|c| c.borrow_mut().replace(limit.clone()));
    let _restore = Restore(prev);
    f()
}

/// This thread's limit, if it runs inside [`scoped`].
pub fn current() -> Option<CpuLimit> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Spawns `cmd` and puts it under this thread's limit, if any.
pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Option<Adopted>)> {
    let child = cmd.spawn()?;
    let adopted = current().map(|l| l.adopt(&child));
    Ok((child, adopted))
}

/// Like [`Command::output`] (stdout and stderr captured), under this thread's limit.
pub fn output(cmd: &mut Command) -> io::Result<Output> {
    use std::process::Stdio;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (child, adopted) = spawn(cmd)?;
    let out = child.wait_with_output();
    drop(adopted);
    out
}

#[cfg(test)]
mod tests;
