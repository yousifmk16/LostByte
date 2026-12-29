use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};

use super::*;
use crate::journal::{Journal, Record};
use super::saved::*;
use crate::pipeline::FolderRecycler;
use crate::video::VideoConfig;
use crate::{Candidate, Shrinker, Skip};

const WAIT: Duration = Duration::from_secs(60);

// ---- helpers -----------------------------------------------------------------------------

/// Writes the first `ratio` of the input; optionally sleeps, skips or fails.
#[derive(Debug)]
struct Fake {
    ext: &'static str,
    ratio: f64,
    delay: Duration,
    result: Option<Skip2>,
    lossy: bool,
    calls: Mutex<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Copy)]
enum Skip2 {
    NotWorthIt,
    Fail,
}

impl Fake {
    fn new(ext: &'static str, ratio: f64) -> Fake {
        Fake { ext, ratio, delay: Duration::ZERO, result: None, lossy: false, calls: Mutex::new(Vec::new()) }
    }
    fn slow(mut self, ms: u64) -> Fake {
        self.delay = Duration::from_millis(ms);
        self
    }
    fn lossy(mut self) -> Fake {
        self.lossy = true;
        self
    }
    fn result(mut self, r: Skip2) -> Fake {
        self.result = Some(r);
        self
    }
}

impl Shrinker for Fake {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn accepts(&self, path: &Path) -> bool {
        path.extension().is_some_and(|e| e == self.ext)
    }
    fn estimate_ratio(&self, _: &Path) -> f64 {
        self.ratio
    }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        self.calls.lock().unwrap().push(input.to_path_buf());
        std::thread::sleep(self.delay);
        match self.result {
            Some(Skip2::NotWorthIt) => return Err(Skip::NotWorthIt("already small".into())),
            Some(Skip2::Fail) => return Err(Skip::Failed("boom".into())),
            None => {}
        }
        let data = fs::read(input).unwrap();
        let n = ((data.len() as f64) * self.ratio) as usize;
        fs::write(output, &data[..n]).unwrap();
        Ok(Candidate { output: output.to_path_buf(), lossy: self.lossy, target_extension: None })
    }
    fn verify(&self, _: &Path, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

struct Env {
    dir: tempfile::TempDir,
    recycler: Arc<FolderRecycler>,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let recycler = Arc::new(FolderRecycler::new(dir.path().join("bin")).unwrap());
        fs::create_dir(dir.path().join("files")).unwrap();
        Env { dir, recycler }
    }
    fn file(&self, name: &str, len: usize) -> PathBuf {
        let p = self.dir.path().join("files").join(name);
        fs::write(&p, (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        p
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("journal.jsonl")
    }
    fn options(&self) -> QueueOptions {
        let mut o = QueueOptions::new(self.journal());
        o.recycler = self.recycler.clone();
        o.free_space_margin = 0;
        o
    }
}

fn registry(fakes: &[Arc<Fake>]) -> Registry {
    let mut r = Registry::empty();
    for f in fakes {
        r.add(f.clone(), Lossy::Never);
    }
    r
}

fn gradient_png(path: &Path, w: u32, h: u32) {
    let px: Vec<u8> = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x + y) as u8, 255])).collect();
    let mut buf = Vec::new();
    PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, FilterType::NoFilter)
        .write_image(&px, w, h, ExtendedColorType::Rgba8)
        .unwrap();
    fs::write(path, buf).unwrap();
}

fn photo_jpeg(path: &Path, w: u32, h: u32, quality: u8) {
    let mut seed = 7u32;
    let px: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (seed >> 28) as u8;
            [(x * 200 / w) as u8 + n, (y * 200 / h) as u8 + n, ((x + y) % 200) as u8 + n]
        })
        .collect();
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, quality).encode(&px, w, h, ExtendedColorType::Rgb8).unwrap();
    fs::write(path, buf).unwrap();
}

fn drain(rx: &crossbeam_channel::Receiver<QueueEvent>) -> Vec<QueueEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rx.recv_timeout(WAIT) {
        let last = matches!(e, QueueEvent::QueueFinished { .. });
        out.push(e);
        if last {
            break;
        }
    }
    out
}

fn started_order(events: &[QueueEvent]) -> Vec<JobId> {
    events.iter().filter_map(|e| if let QueueEvent::JobStarted { id } = e { Some(*id) } else { None }).collect()
}

// ---- planning ----------------------------------------------------------------------------

#[test]
fn plan_picks_actions_and_estimates() {
    let env = Env::new();
    let dir = env.dir.path().join("files");
    let png = dir.join("a.png");
    gradient_png(&png, 200, 150);
    let jpg_hi = dir.join("hi.jpg");
    photo_jpeg(&jpg_hi, 320, 240, 95);
    let jpg_lo = dir.join("lo.jpg");
    photo_jpeg(&jpg_lo, 320, 240, 75);
    let txt = env.file("notes.txt", 20_000);
    let zip = env.file("x.zip", 20_000);
    let tiny = env.file("tiny.txt", 100);
    let empty = env.file("e.png", 0);
    let missing = dir.join("missing.png");

    let mut reg = Registry::default();
    reg.set_video(None);
    let paths = [&png, &jpg_hi, &jpg_lo, &txt, &zip, &tiny, &empty, &missing];
    let plan = reg.plan(&paths);
    let by = |p: &Path| plan.iter().find(|j| j.path == p);

    let j = by(&png).unwrap();
    assert!(matches!(j.action, Action::Shrink(_)) && !j.lossy && j.label.contains("png"));
    assert_eq!(j.estimated_saving, (j.size as f64 * 0.2).round() as u64);
    assert!(by(&jpg_hi).unwrap().lossy, "q95 JPEG is re-encoded");
    assert!(!by(&jpg_lo).unwrap().lossy, "q75 JPEG gets a lossless transcode");
    for p in [&txt, &zip, &tiny, &empty, &missing] {
        assert!(by(p).is_none(), "{} should not be planned", p.display());
    }
    // Plan order follows input order.
    let order: Vec<_> = plan.iter().map(|j| j.path.clone()).collect();
    assert_eq!(order, vec![png, jpg_hi, jpg_lo]);
}

#[test]
fn default_registry_leaves_other_files_alone() {
    let reg = Registry::default();
    let env = Env::new();
    let txt = env.file("a.txt", 10_000);
    assert!(reg.pick(&txt).is_none());
    assert!(reg.pick(Path::new("x.png")).is_some());
}

// ---- running -----------------------------------------------------------------------------

#[test]
fn real_images_run_to_completion_with_totals_and_events() {
    let env = Env::new();
    let dir = env.dir.path().join("files");
    let mut paths = Vec::new();
    for i in 0..4 {
        let p = dir.join(format!("g{i}.png"));
        gradient_png(&p, 160 + i * 20, 120);
        paths.push(p);
    }
    let jpg = dir.join("photo.jpg");
    photo_jpeg(&jpg, 640, 480, 95);
    paths.push(jpg.clone());
    let before: u64 = paths.iter().map(|p| fs::metadata(p).unwrap().len()).sum();

    let mut reg = Registry::default();
    reg.set_video(None);
    let jobs = reg.plan(&paths);
    assert_eq!(jobs.len(), 5);
    let mut opts = env.options();
    opts.min_saving = 0.01;
    opts.workers = 2;
    let q = Queue::start(jobs, opts).unwrap();
    let rx = q.subscribe();
    let status = q.wait_timeout(WAIT).expect("queue finished");
    let events = drain(&rx);

    assert!(status.finished && !status.paused);
    let t = &status.totals;
    assert_eq!((t.files_total, t.files_finished, t.files_done), (5, 5, 5), "{status:#?}");
    let after: u64 = paths.iter().map(|p| fs::metadata(p).unwrap().len()).sum();
    assert_eq!(t.bytes_saved, before - after);
    assert!(t.bytes_saved > 0 && t.bytes_estimated > 0);
    assert_eq!(t.eta, None);

    // Every job started and finished once (unless it finished before we subscribed), and the
    // stream ends with QueueFinished carrying the same totals.
    assert!(matches!(events.last(), Some(QueueEvent::QueueFinished { totals, .. }) if totals.bytes_saved == t.bytes_saved));
    let finished = events.iter().filter(|e| matches!(e, QueueEvent::JobFinished { .. })).count();
    assert!(finished <= 5);
    // A late subscriber still learns that the queue is done.
    assert!(matches!(q.subscribe().recv_timeout(WAIT), Ok(QueueEvent::QueueFinished { .. })));

    // Confirm/undo pass-throughs.
    let pending = pending_confirmations(&env.journal()).unwrap();
    assert_eq!(pending.len(), 5);
    let jpg_job = status.jobs.iter().find(|j| j.path == jpg).unwrap();
    let JobState::Done { swap: Some(swap), .. } = jpg_job.state else { panic!("{jpg_job:?}") };
    let shrunk = fs::metadata(&jpg).unwrap().len();
    undo(&env.journal(), swap, &*env.recycler).unwrap();
    assert!(fs::metadata(&jpg).unwrap().len() > shrunk, "original is back");
    let report = confirm_all(&env.journal(), &*env.recycler).unwrap();
    assert_eq!(report.confirmed.len(), 4);
    assert!(report.failed.is_empty() && report.bytes_freed > 0);
    assert!(pending_confirmations(&env.journal()).unwrap().is_empty());
    assert!(fs::read_dir(env.dir.path().join("bin")).unwrap().next().is_none(), "bin purged");
}

/// Records how many shrinks run at once and the size of the rayon pool they run in.
#[derive(Default)]
struct Counting {
    active: std::sync::atomic::AtomicUsize,
    max_active: std::sync::atomic::AtomicUsize,
    pool_sizes: Mutex<Vec<usize>>,
    /// Added to the 30 ms each shrink takes.
    longer: Duration,
    /// When each shrink began, and how long it took.
    times: Mutex<Vec<(std::time::Instant, Duration)>>,
}

impl Shrinker for Counting {
    fn name(&self) -> &'static str {
        "counting"
    }
    fn accepts(&self, path: &Path) -> bool {
        path.extension().is_some_and(|e| e == "bin")
    }
    fn estimate_ratio(&self, _: &Path) -> f64 {
        0.5
    }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.active.fetch_add(1, SeqCst) + 1;
        self.max_active.fetch_max(now, SeqCst);
        self.pool_sizes.lock().unwrap().push(rayon::current_num_threads());
        let began = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(30) + self.longer);
        let data = fs::read(input).unwrap();
        fs::write(output, &data[..data.len() / 2]).unwrap();
        self.times.lock().unwrap().push((began, began.elapsed()));
        self.active.fetch_sub(1, SeqCst);
        Ok(Candidate { output: output.to_path_buf(), lossy: false, target_extension: None })
    }
    fn verify(&self, _: &Path, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn cpu_limit_caps_workers_and_the_rayon_pool() {
    let env = Env::new();
    let counting = Arc::new(Counting::default());
    let paths: Vec<_> = (0..8).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let mut r = Registry::empty();
    r.add(counting.clone(), Lossy::Never);
    let jobs = r.plan(&paths);
    let mut opts = env.options();
    opts.cpu = CpuLimit::with_cores(25, 8); // two processors' worth
    let q = Queue::start(jobs, opts).unwrap();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 8);
    assert!(counting.max_active.load(std::sync::atomic::Ordering::SeqCst) <= 2);
    assert!(counting.pool_sizes.lock().unwrap().iter().all(|&n| n == 2));
}

#[test]
fn cpu_limit_at_zero_holds_the_queue_until_raised() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5));
    let paths: Vec<_> = (0..4).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let mut opts = env.options();
    opts.cpu = CpuLimit::with_cores(0, 4);
    let q = Queue::start(jobs, opts).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(fake.calls.lock().unwrap().is_empty(), "nothing starts at 0%");
    assert!(!q.is_finished());
    q.cpu().set(60);
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 4);
}

#[test]
fn cpu_limit_below_one_processor_rests_between_files() {
    let env = Env::new();
    let counting = Arc::new(Counting { longer: Duration::from_millis(120), ..Counting::default() });
    let paths: Vec<_> = (0..4).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let mut r = Registry::empty();
    r.add(counting.clone(), Lossy::Never);
    let jobs = r.plan(&paths);
    let mut opts = env.options();
    // 5% of 4 = 0.2 of a processor: one file at a time, resting 4x its work time after it.
    opts.cpu = CpuLimit::with_cores(5, 4);
    let q = Queue::start(jobs, opts).unwrap();
    // Workers run at background priority: next to a busy program this can take a minute.
    let patience = WAIT * 5;
    let asked = std::time::Instant::now();
    while counting.times.lock().unwrap().len() < 3 && asked.elapsed() < patience {
        std::thread::sleep(Duration::from_millis(1));
    }
    let slow = counting.times.lock().unwrap().clone();
    let max_slow = counting.max_active.load(std::sync::atomic::Ordering::SeqCst);
    q.cpu().set(100);
    let s = q.wait_timeout(patience).unwrap();
    assert_eq!(s.totals.files_done, 4);
    assert!(slow.len() >= 3, "{} files", slow.len());
    // Against the time the work really took, so a busy PC only makes the rests longer.
    for two in slow.windows(2) {
        let (began, took) = two[0];
        let rested = two[1].0 - (began + took);
        assert!(rested >= took * 4, "rested {rested:?} after {took:?} of work at 5%");
    }
    assert_eq!(max_slow, 1, "one file at a time at 5%");
}

#[test]
fn pause_and_resume() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(80));
    let paths: Vec<_> = (0..5).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let mut opts = env.options();
    opts.workers = 1;
    let q = Queue::start(jobs, opts).unwrap();
    let rx = q.subscribe();
    q.pause();
    std::thread::sleep(Duration::from_millis(400));
    let s = q.snapshot();
    assert!(s.paused && !s.finished);
    assert!(s.totals.files_finished <= 1, "only the job already running may finish: {:?}", s.totals);
    assert!(fake.calls.lock().unwrap().len() <= 1);
    assert!(q.wait_timeout(Duration::from_millis(100)).is_none());
    q.resume();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 5);
    let events = drain(&rx);
    assert!(events.contains(&QueueEvent::Paused) && events.contains(&QueueEvent::Resumed));
}

#[test]
fn cancel_finishes_running_job_and_drops_the_rest() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(150));
    let paths: Vec<_> = (0..5).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let mut opts = env.options();
    opts.workers = 1;
    let q = Queue::start(jobs, opts).unwrap();
    let rx = q.subscribe();
    // Wait for the first job to start, then cancel.
    loop {
        if let QueueEvent::JobStarted { .. } = rx.recv_timeout(WAIT).unwrap() {
            break;
        }
    }
    q.cancel();
    assert!(q.snapshot().cancelling || q.is_finished());
    let s = q.wait_timeout(WAIT).unwrap();
    let started = fake.calls.lock().unwrap().len();
    assert!((1..=2).contains(&started), "cancel lands while the first or second job runs");
    assert_eq!(s.totals.files_done as usize, started, "the running image job finishes its file");
    assert_eq!(s.totals.files_cancelled as usize, 5 - started);
    for j in s.jobs.iter().filter(|j| j.state == JobState::Cancelled) {
        assert_eq!(fs::metadata(&j.path).unwrap().len(), 1000, "cancelled file untouched");
    }
    assert!(matches!(drain(&rx).last(), Some(QueueEvent::QueueFinished { .. })));
}

#[test]
fn cancel_single_pending_job() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(100));
    let paths: Vec<_> = (0..3).map(|i| env.file(&format!("{i}.bin"), 1000)).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let mut opts = env.options();
    opts.workers = 1;
    let q = Queue::start(jobs, opts).unwrap();
    assert!(q.cancel_job(2));
    assert!(!q.cancel_job(2), "already cancelled");
    assert!(!q.cancel_job(99));
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.jobs[2].state, JobState::Cancelled);
    assert_eq!(s.totals.files_done, 2);
    assert_eq!(fs::metadata(&paths[2]).unwrap().len(), 1000);
}

#[test]
fn skip_and_fail_reasons() {
    let env = Env::new();
    let small = Arc::new(Fake::new("a", 0.97));
    let notworth = Arc::new(Fake::new("b", 0.5).result(Skip2::NotWorthIt));
    let broken = Arc::new(Fake::new("c", 0.5).result(Skip2::Fail));
    let reg = registry(&[small, notworth, broken]);
    let paths = [env.file("1.a", 5000), env.file("2.b", 5000), env.file("3.c", 5000), env.file("4.dat", 5000)];
    let jobs = reg.plan(&paths);
    assert_eq!(jobs.len(), 3, "no shrinker takes 4.dat");
    let mut qopts = env.options();
    qopts.keep_any_lossless = false;
    let q = Queue::start(jobs, qopts).unwrap();
    let s = q.wait_timeout(WAIT).unwrap();
    let reason = |i: usize| match &s.jobs[i].state {
        JobState::Skipped { reason } => reason.clone(),
        JobState::Failed { error } => format!("FAILED {error}"),
        other => format!("{other:?}"),
    };
    assert!(reason(0).contains("below the 10% threshold"), "{}", reason(0));
    assert_eq!(reason(1), "already small");
    assert_eq!(reason(2), "FAILED boom");
    assert_eq!((s.totals.files_skipped, s.totals.files_done, s.totals.files_failed), (2, 0, 1));
    for p in &paths {
        assert_eq!(fs::metadata(p).unwrap().len(), 5000);
    }
}

#[test]
fn jobs_report_their_stages_in_order() {
    let env = Env::new();
    let ok = Arc::new(Fake::new("a", 0.5));
    let notworth = Arc::new(Fake::new("b", 0.5).result(Skip2::NotWorthIt));
    let paths = [env.file("1.a", 5000), env.file("2.b", 5000)];
    let jobs = registry(&[ok, notworth]).plan(&paths);
    let mut opts = env.options();
    opts.cpu = CpuLimit::new(0);
    let q = Queue::start(jobs, opts).unwrap();
    let rx = q.subscribe();
    q.cpu().set(100);
    let events = drain(&rx);
    let stages = |id: JobId| -> Vec<Stage> {
        events
            .iter()
            .filter_map(|e| match e {
                QueueEvent::JobStage { id: i, stage } if *i == id => Some(*stage),
                _ => None,
            })
            .collect()
    };
    // `Shrinking` is the state a job starts in, so it is not sent again.
    assert_eq!(stages(0), vec![Stage::Verifying, Stage::SwappingIn], "{events:?}");
    assert_eq!(stages(1), Vec::<Stage>::new(), "a skip in the shrink step goes no further");
    assert!(matches!(q.job(0).unwrap().state, JobState::Done { .. }));
}

#[test]
fn speed_is_the_recent_one_not_the_average() {
    let t0 = std::time::Instant::now();
    let at = |s: f64| t0 + Duration::from_secs_f64(s);
    let mut m = super::runner::SpeedMeter::default();
    // Real case at a 5% limit: 2 s of media at once (the encoder's queue filling), then a crawl.
    assert_eq!(m.add(at(0.5), 0.0, 5), None);
    assert_eq!(m.add(at(1.0), 2.0, 5), None, "too early to say");
    let mut last = None;
    for i in 1..=120 {
        last = m.add(at(1.0 + f64::from(i)), 2.0 + 0.01 * f64::from(i), 5);
    }
    assert!((last.unwrap() - 0.01).abs() < 1e-6, "{last:?}");
    // The limit is removed: the crawl before it is forgotten at once.
    for i in 1..=5 {
        last = m.add(at(121.0 + f64::from(i)), 3.2 + f64::from(i), 100);
    }
    assert!((last.unwrap() - 1.0).abs() < 1e-6, "{last:?}");
    // No movement at all in the window: no speed, rather than a wrong one.
    for i in 1..=65 {
        last = m.add(at(126.0 + f64::from(i)), 8.2, 100);
    }
    assert_eq!(last, None);
    // A long pause does not count as slowness.
    assert_eq!(m.add(at(1000.0), 8.3, 100), None);
    assert!((m.add(at(1004.0), 12.3, 100).unwrap() - 1.0).abs() < 1e-6);
}

#[test]
fn video_eta_uses_speed_then_elapsed() {
    use crate::video::Progress;
    let p = |fraction, out_time, speed| Progress { fraction, out_time, speed, done: false };
    // 60 s clip, 15 s encoded at 2x: 45 s of media left at 2x = 22.5 s.
    let eta = super::runner::video_eta(&p(0.25, 15.0, Some(2.0)), Duration::from_secs(99)).unwrap();
    assert!((eta.as_secs_f64() - 22.5).abs() < 1e-6, "{eta:?}");
    // No speed: a quarter done in 10 s leaves 30 s.
    let eta = super::runner::video_eta(&p(0.25, 15.0, None), Duration::from_secs(10)).unwrap();
    assert!((eta.as_secs_f64() - 30.0).abs() < 1e-6, "{eta:?}");
    assert_eq!(super::runner::video_eta(&p(0.0, 0.0, Some(1.0)), Duration::from_secs(5)), None);
    assert_eq!(super::runner::video_eta(&p(1.0, 60.0, Some(1.0)), Duration::from_secs(5)), Some(Duration::ZERO));
}

#[test]
fn tight_disk_runs_lossless_smallest_first() {
    let env = Env::new();
    let lossless = Arc::new(Fake::new("a", 0.5));
    let lossy = Arc::new(Fake::new("b", 0.5).lossy());
    let mut reg = Registry::empty();
    reg.add(lossless.clone(), Lossy::Never).add(lossy.clone(), Lossy::Always);
    // ids:            0            1            2            3            4
    let paths = [env.file("0.b", 1000), env.file("1.a", 9000), env.file("2.a", 3000), env.file("3.b", 500), env.file("4.a", 6000)];
    let jobs = reg.plan(&paths);
    let mut opts = env.options();
    opts.workers = 1;
    opts.tight_disk = true;
    let q = Queue::start(jobs.clone(), opts).unwrap();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 5);
    let order: Vec<PathBuf> =
        lossless.calls.lock().unwrap().iter().chain(lossy.calls.lock().unwrap().iter()).cloned().collect();
    let expect: Vec<PathBuf> = [2, 4, 1, 3, 0].iter().map(|&i| std::path::absolute(&paths[i]).unwrap()).collect();
    assert_eq!(order, expect);
    // Tight-disk lossless originals are deleted, lossy ones recycled.
    let bin: Vec<_> = fs::read_dir(env.dir.path().join("bin")).unwrap().collect();
    assert_eq!(bin.len(), 2);

    // Without tight_disk the given order is kept.
    let env2 = Env::new();
    let paths2: Vec<_> = paths.iter().map(|p| {
        let q = env2.dir.path().join("files").join(p.file_name().unwrap());
        fs::write(&q, vec![1u8; fs::metadata(p).unwrap().len() as usize * 2]).unwrap();
        q
    }).collect();
    let mut opts = env2.options();
    opts.workers = 1;
    let q = Queue::start(reg.plan(&paths2), opts).unwrap();
    let rx = q.subscribe();
    q.wait_timeout(WAIT).unwrap();
    let started = started_order(&drain(&rx));
    assert!(started.windows(2).all(|w| w[0] < w[1]), "{started:?}");
}

#[test]
fn refuses_to_start_without_space_for_largest_job() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5));
    let paths = [env.file("small.bin", 100), env.file("big.bin", 5000)];
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let mut opts = env.options();
    opts.free_space_margin = u64::MAX / 4;
    match Queue::start(jobs, opts) {
        Err(StartError::NotEnoughSpace { path, needed, available }) => {
            assert_eq!(path, paths[1]);
            assert!(needed > available);
        }
        other => panic!("expected NotEnoughSpace, got {:?}", other.map(|_| ())),
    }
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[test]
fn empty_queue_finishes_immediately() {
    let env = Env::new();
    let q = Queue::start(Vec::new(), env.options()).unwrap();
    assert!(q.is_finished());
    assert_eq!(q.wait().totals.files_total, 0);
}

#[test]
fn recover_on_startup_rolls_back_unfinished_swap() {
    let env = Env::new();
    let orig = env.file("photo.bin", 1000);
    let cand = crate::temp_output_for(&orig);
    fs::write(&cand, [1u8; 400]).unwrap();
    {
        let j = Journal::open(env.journal()).unwrap();
        let id = j.next_id();
        j.append(&Record::Planned {
            id,
            time: 0,
            shrinker: "fake".into(),
            original: orig.clone(),
            candidate: cand.clone(),
            backup: crate::pipeline::backup_path_for(&orig, id),
            target: None,
            size_before: 1000,
            size_after: 400,
            lossy: false,
        })
        .unwrap();
    }
    let report = recover_on_startup(&env.journal(), &*env.recycler).unwrap();
    assert_eq!(report.rolled_back.len(), 1);
    assert!(!cand.exists());
    assert_eq!(fs::metadata(&orig).unwrap().len(), 1000);
    assert!(pending_confirmations(&env.journal()).unwrap().is_empty());
    assert!(undo(&env.journal(), 42, &*env.recycler).is_err());
}

/// A folder bin that counts single and batch purges.
#[derive(Debug)]
struct CountingBin {
    inner: FolderRecycler,
    purges: std::sync::atomic::AtomicUsize,
    batches: std::sync::atomic::AtomicUsize,
    restores: std::sync::atomic::AtomicUsize,
}

impl crate::pipeline::Recycler for CountingBin {
    fn recycle(&self, path: &Path) -> std::io::Result<()> {
        self.inner.recycle(path)
    }
    fn restore(&self, path: &Path) -> std::io::Result<()> {
        self.restores.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.restore(path)
    }
    fn restore_many(&self, paths: &[&Path]) -> Vec<std::io::Result<()>> {
        self.batches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        paths.iter().map(|p| self.inner.restore(p)).collect()
    }
    fn purge(&self, path: &Path) -> std::io::Result<()> {
        self.purges.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.purge(path)
    }
    fn purge_many(&self, paths: &[&Path]) -> Vec<std::io::Result<()>> {
        self.batches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        paths.iter().map(|p| self.inner.purge(p)).collect()
    }
}

#[test]
fn undo_batch_asks_the_bin_once() {
    use std::sync::atomic::Ordering::SeqCst;
    let env = Env::new();
    let bin = Arc::new(CountingBin {
        inner: FolderRecycler::new(env.dir.path().join("bin")).unwrap(),
        purges: 0.into(),
        batches: 0.into(),
        restores: 0.into(),
    });
    let reg = registry(&[Arc::new(Fake::new("n", 0.5))]);
    let paths: Vec<_> = (0..3).map(|i| env.file(&format!("{i}.n"), 4000)).collect();
    let before: Vec<_> = paths.iter().map(|p| fs::read(p).unwrap()).collect();
    let mut opts = env.options();
    opts.recycler = bin.clone();
    assert!(Queue::start(reg.plan(&paths), opts).unwrap().wait_timeout(WAIT).unwrap().finished);

    let mut ids: Vec<_> = pending_confirmations(&env.journal()).unwrap().iter().map(|e| e.id).collect();
    ids.insert(1, 999);
    let res = undo_batch(&env.journal(), &ids, &*bin).unwrap();
    assert_eq!(res.iter().map(Result::is_ok).collect::<Vec<_>>(), [true, false, true, true], "{res:?}");
    assert_eq!((bin.batches.load(SeqCst), bin.restores.load(SeqCst)), (1, 0));
    assert_eq!(paths.iter().map(|p| fs::read(p).unwrap()).collect::<Vec<_>>(), before);
    assert!(pending_confirmations(&env.journal()).unwrap().is_empty());
}

#[test]
fn confirm_lossy_only_and_batched_purge() {
    use std::sync::atomic::Ordering::SeqCst;
    let env = Env::new();
    let bin = Arc::new(CountingBin {
        inner: FolderRecycler::new(env.dir.path().join("bin")).unwrap(),
        purges: 0.into(),
        batches: 0.into(),
        restores: 0.into(),
    });
    let lossy = Arc::new(Fake::new("l", 0.5).lossy());
    let lossless = Arc::new(Fake::new("n", 0.5));
    let reg = registry(&[lossy, lossless]);
    let paths = [env.file("1.l", 4000), env.file("2.l", 4000), env.file("3.n", 4000), env.file("4.n", 4000)];
    let mut opts = env.options();
    opts.recycler = bin.clone();
    let q = Queue::start(reg.plan(&paths), opts).unwrap();
    // The re-exported channel types are the ones subscribe hands out.
    let rx: Receiver<QueueEvent> = q.subscribe();
    assert!(q.wait_timeout(WAIT).unwrap().finished);
    while !matches!(rx.recv_timeout(WAIT), Ok(QueueEvent::QueueFinished { .. }) | Err(_)) {}
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty | TryRecvError::Disconnected)));
    assert!(matches!(rx.recv_timeout(Duration::from_millis(1)), Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected)));
    assert_eq!(pending_confirmations(&env.journal()).unwrap().len(), 4);

    let report = confirm_lossy(&env.journal(), &*bin).unwrap();
    assert_eq!(report.confirmed.len(), 2, "{report:?}");
    assert_eq!(report.bytes_freed, 8000);
    let left = pending_confirmations(&env.journal()).unwrap();
    assert_eq!(left.len(), 2);
    assert!(left.iter().all(|e| !e.lossy));
    assert_eq!((bin.batches.load(SeqCst), bin.purges.load(SeqCst)), (1, 0), "one batch, no single purges");

    let report = confirm_all_where(&env.journal(), &*bin, |e| e.original == paths[2]).unwrap();
    assert_eq!(report.confirmed.len(), 1);
    let report = confirm_all(&env.journal(), &*bin).unwrap();
    assert_eq!(report.confirmed.len(), 1);
    assert!(report.failed.is_empty());
    assert_eq!(bin.purges.load(SeqCst), 0);
    assert!(fs::read_dir(env.dir.path().join("bin")).unwrap().next().is_none(), "bin purged");
    // Nothing pending: no batch call needed beyond an empty one.
    assert!(confirm_all(&env.journal(), &*bin).unwrap().confirmed.is_empty());

    let h = history(&env.journal()).unwrap();
    assert_eq!(h.len(), 4);
    assert!(h.iter().all(|e| e.abort.is_none()));
}

#[test]
fn history_tells_crash_rollbacks_apart() {
    let env = Env::new();
    let orig = env.file("photo.bin", 1000);
    {
        let j = Journal::open(env.journal()).unwrap();
        let id = j.next_id();
        j.append(&Record::Planned {
            id,
            time: 0,
            shrinker: "fake".into(),
            original: orig.clone(),
            candidate: crate::temp_output_for(&orig),
            backup: crate::pipeline::backup_path_for(&orig, id),
            target: None,
            size_before: 1000,
            size_after: 400,
            lossy: false,
        })
        .unwrap();
    }
    recover_on_startup(&env.journal(), &*env.recycler).unwrap();
    let h = history(&env.journal()).unwrap();
    assert_eq!(h[0].abort.as_ref().map(|a| a.kind), Some(AbortKind::Crash));
}

#[test]
fn shared_journal_instance_per_path() {
    let env = Env::new();
    let a = open_journal(&env.journal()).unwrap();
    let c = open_journal(&env.journal()).unwrap();
    assert!(Arc::ptr_eq(&a, &c));
}

// ---- video (needs ffmpeg with libsvtav1 + libopus) ------------------------------------------

fn video_clip(dir: &Path, name: &str, secs: u32) -> Option<PathBuf> {
    let reg = Registry::with_defaults(VideoConfig::default());
    if !reg.video_available() {
        return None;
    }
    let tools = crate::video::FfmpegTools::locate(None)?;
    let enc = crate::video::encode::list_encoders(&tools.ffmpeg);
    if !["libsvtav1", "libopus"].iter().all(|e| enc.iter().any(|x| x == e)) {
        return None;
    }
    let p = dir.join(name);
    let ok = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size=640x360:rate=30:duration={secs}")])
        .args(["-f", "lavfi", "-i", &format!("sine=frequency=440:duration={secs}")])
        .args(["-vf", "noise=alls=3:allf=t", "-pix_fmt", "yuv420p", "-c:v", "mpeg4", "-q:v", "2"])
        .args(["-c:a", "aac", "-b:a", "192k"])
        .arg(&p)
        .status()
        .ok()?
        .success();
    ok.then_some(p)
}

#[test]
fn video_job_reports_progress_and_finishes() {
    let env = Env::new();
    let Some(clip) = video_clip(&env.dir.path().join("files"), "clip.mp4", 12) else {
        eprintln!("skipped: no ffmpeg with libsvtav1 + libopus");
        return;
    };
    let reg = Registry::with_defaults(VideoConfig::default());
    let jobs = reg.plan(&[&clip]);
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].action.is_video() && jobs[0].lossy);
    let before = fs::metadata(&clip).unwrap().len();
    let mut qopts = env.options();
    qopts.keep_any_lossless = false;
    let q = Queue::start(jobs, qopts).unwrap();
    let rx = q.subscribe();
    let s = q.wait_timeout(Duration::from_secs(300)).unwrap();
    let events = drain(&rx);
    match &s.jobs[0].state {
        JobState::Done { saved, swap: Some(_), .. } => {
            assert_eq!(*saved, before - fs::metadata(&clip).unwrap().len());
            assert!(events.iter().any(|e| matches!(e, QueueEvent::JobProgress { .. })), "{events:?}");
        }
        other => panic!("video job: {other:?}"),
    }
}

#[test]
fn video_cancel_kills_running_encode() {
    let env = Env::new();
    let Some(clip) = video_clip(&env.dir.path().join("files"), "long.mp4", 30) else {
        eprintln!("skipped: no ffmpeg with libsvtav1 + libopus");
        return;
    };
    let before = fs::read(&clip).unwrap();
    let jobs = Registry::with_defaults(VideoConfig::default()).plan(&[&clip]);
    let mut qopts = env.options();
    qopts.keep_any_lossless = false;
    let q = Queue::start(jobs, qopts).unwrap();
    let rx = q.subscribe();
    loop {
        match rx.recv_timeout(WAIT).unwrap() {
            QueueEvent::JobProgress { .. } => break,
            QueueEvent::QueueFinished { .. } => panic!("finished before any progress"),
            _ => {}
        }
    }
    assert!(q.cancel_job(0));
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.jobs[0].state, JobState::Cancelled);
    assert_eq!(fs::read(&clip).unwrap(), before);
    assert!(!crate::temp_output_for(&clip).exists());
}

/// The slider's promise for video: a running SVT-AV1 encode follows the limit within a
/// second (capped, paused at 0%, back to full), and finishes after being paused.
#[cfg(windows)]
#[test]
fn live_cpu_limit_changes_a_running_video_encode() {
    let env = Env::new();
    // Long enough that the encode is still going after all the steps below.
    let Some(clip) = video_clip(&env.dir.path().join("files"), "long.mp4", 240) else {

        eprintln!("skipped: no ffmpeg with libsvtav1 + libopus");
        return;
    };
    let reg = Registry::with_defaults(VideoConfig::default());
    let jobs = reg.plan(&[&clip]);
    let mut opts = env.options();
    let cpu = CpuLimit::new(100);
    opts.cpu = cpu.clone();
    let q = Queue::start(jobs, opts).unwrap();
    let rx = q.subscribe();
    while !matches!(rx.recv_timeout(WAIT).unwrap(), QueueEvent::JobProgress { .. }) {}
    let used_over = || {
        let t0 = cpu.child_cpu_time().unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        cpu.child_cpu_time().unwrap().saturating_sub(t0)
    };
    let full = used_over();
    let cap = 10.min(100 / cpu.cores().max(1) as u8 * 2).max(1); // well below `full`
    cpu.set(cap);
    std::thread::sleep(Duration::from_millis(500));
    let capped = used_over();

    cpu.set(0);
    std::thread::sleep(Duration::from_millis(300));
    let paused = used_over();
    let fraction = q.job(0).unwrap().state;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(q.job(0).unwrap().state, fraction, "no progress while paused");
    cpu.set(100);
    let s = q.wait_timeout(Duration::from_secs(600)).unwrap();
    eprintln!("ffmpeg cpu over 1.5 s: full {full:?}, {cap}% {capped:?}, paused {paused:?}; {} cores", cpu.cores());
    assert!(matches!(s.jobs[0].state, JobState::Done { .. }), "{:?}", s.jobs[0].state);
    // A hard cap of `cap`% of the PC is cap/100 * cores processor-seconds per second.
    let allowed = 1.5 * f64::from(cap) / 100.0 * cpu.cores() as f64;
    assert!(capped.as_secs_f64() < allowed * 1.5 + 0.1, "{capped:?} vs {allowed} s allowed");
    assert!(capped < full / 2, "{capped:?} vs {full:?}");
    assert!(paused < Duration::from_millis(50), "{paused:?}");
}

// ---- stop, resume, saved runs ------------------------------------------------------------

fn saving_options(env: &Env) -> QueueOptions {
    let mut o = env.options();
    o.workers = 1;
    o.save = Some(serde_json::json!({ "preset": 1 }));
    o
}

/// Waits for `n` finished jobs, then calls `then`.
fn after_finished(rx: &crossbeam_channel::Receiver<QueueEvent>, n: usize, then: impl FnOnce()) {
    let mut seen = 0;
    while seen < n {
        match rx.recv_timeout(WAIT).unwrap() {
            QueueEvent::JobFinished { .. } => seen += 1,
            QueueEvent::QueueFinished { .. } => panic!("finished early"),
            _ => {}
        }
    }
    then();
}

#[test]
fn stop_keeps_what_is_left_and_resume_finishes_it() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(80));
    let paths: Vec<PathBuf> = (0..6).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let mut jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    for (i, j) in jobs.iter_mut().enumerate() {
        j.tag = format!("fake-{i}");
    }
    let q = Queue::start(jobs, saving_options(&env)).unwrap();
    let rx = q.subscribe();
    after_finished(&rx, 2, || q.stop());
    let s = q.wait_timeout(WAIT).unwrap();
    assert!(matches!(drain(&rx).last(), Some(QueueEvent::QueueFinished { stopped: true, .. })));
    let done = s.totals.files_done;
    assert!((2..=3).contains(&done), "{s:#?}");
    assert!(s.jobs.iter().filter(|j| j.state == JobState::Pending).count() == 6 - done);

    // The saved run survives a restart: it is plain JSON next to the journal.
    let saved = load_saved_run(&env.journal()).unwrap().expect("saved run");
    assert_eq!((saved.files_total(), saved.files_left()), (6, 6 - done));
    assert_eq!(saved.settings["preset"], 1);
    assert_eq!(saved.jobs[3].tag, "fake-3");
    assert_eq!(saved.sessions.len(), 1);
    let first = &saved.sessions[0];
    assert_eq!((first.end, first.files_done), (Some(SessionEnd::Stopped), done));
    assert!(first.stopped.unwrap() >= first.started);

    // Resume: finished files are not touched again, the rest are done.
    let calls_before = fake.calls.lock().unwrap().len();
    let paths: Vec<&PathBuf> = saved.jobs.iter().map(|j| &j.path).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    let q = Queue::resume(saved, jobs, env.options()).unwrap();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 6, "{s:#?}");
    assert_eq!(fake.calls.lock().unwrap().len() - calls_before, 6 - done);
    assert!(load_saved_run(&env.journal()).unwrap().is_none(), "a finished run is not offered again");

    let log = run_log(&run_log_path(&env.journal())).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!((log[0].number, log[0].session.end, log[0].files_left), (1, Some(SessionEnd::Stopped), 6 - done));
    assert_eq!((log[1].number, log[1].session.end, log[1].files_left), (2, Some(SessionEnd::Finished), 0));
    assert_eq!(log[1].session.files_done, 6 - done);
    assert_eq!(log[0].run, log[1].run);
}

#[test]
fn resume_refuses_other_files() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5));
    let a = env.file("a.bin", 10_000);
    let b = env.file("b.bin", 10_000);
    let jobs = registry(std::slice::from_ref(&fake)).plan(&[&a, &b]);
    let saved = SavedRun::new(&jobs, serde_json::Value::Null);
    let other = registry(&[fake]).plan(&[&b, &a]);
    assert!(matches!(Queue::resume(saved, other, env.options()), Err(StartError::SavedRun(_))));
}

#[test]
fn stop_after_n_files_stops_on_its_own_and_can_change() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(60));
    let paths: Vec<PathBuf> = (0..8).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let jobs = registry(&[fake]).plan(&paths);
    let q = Queue::start(jobs, saving_options(&env)).unwrap();
    q.stop_after(Some(5));
    assert!(q.stop_after_left().is_some_and(|n| n <= 5));
    q.stop_after(Some(3));
    let s = q.wait_timeout(WAIT).unwrap();
    assert!(s.finished && s.totals.files_done == 3, "{s:#?}");
    let saved = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(saved.files_left(), 5);
    assert_eq!(saved.sessions[0].end, Some(SessionEnd::Stopped));
}

#[test]
fn stop_after_more_files_than_left_just_finishes() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5));
    let paths: Vec<PathBuf> = (0..3).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let q = Queue::start(registry(&[fake]).plan(&paths), saving_options(&env)).unwrap();
    q.stop_after(Some(10));
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.totals.files_done, 3);
    assert!(load_saved_run(&env.journal()).unwrap().is_none());
    assert_eq!(run_log(&run_log_path(&env.journal())).unwrap()[0].session.end, Some(SessionEnd::Finished));
}

#[test]
fn stop_while_paused_still_stops() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(50));
    let paths: Vec<PathBuf> = (0..4).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let q = Queue::start(registry(&[fake]).plan(&paths), saving_options(&env)).unwrap();
    q.pause();
    q.stop();
    let s = q.wait_timeout(WAIT).expect("stopped");
    assert!(s.totals.files_done < 4);
    assert!(load_saved_run(&env.journal()).unwrap().is_some());
}

#[test]
fn cancel_ends_the_saved_run() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5).slow(60));
    let paths: Vec<PathBuf> = (0..5).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let q = Queue::start(registry(&[fake]).plan(&paths), saving_options(&env)).unwrap();
    let rx = q.subscribe();
    after_finished(&rx, 1, || q.cancel());
    q.wait_timeout(WAIT).unwrap();
    assert!(!saved_run_path(&env.journal()).exists());
    assert_eq!(run_log(&run_log_path(&env.journal())).unwrap()[0].session.end, Some(SessionEnd::Cancelled));
}

#[test]
fn an_interrupted_session_is_settled_from_the_journal() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("bin", 0.5));
    let paths: Vec<PathBuf> = (0..3).map(|i| env.file(&format!("f{i}.bin"), 20_000)).collect();
    let jobs = registry(std::slice::from_ref(&fake)).plan(&paths);
    // The app went away while the run was going: the saved run still says every file is to
    // do, but the journal already has the first one swapped in.
    let mut saved = SavedRun::new(&jobs, serde_json::Value::Null);
    saved.id -= 5_000;
    saved.sessions.push(RunSession { started: saved.id / 1000, stopped: None, files_done: 0, bytes_saved: 0, end: None });
    saved.save(&saved_run_path(&env.journal())).unwrap();
    let journal = Journal::open(env.journal()).unwrap();
    let po = crate::pipeline::Options { recycler: env.recycler.clone(), free_space_margin: 0, ..Default::default() };
    assert!(crate::pipeline::run(&*fake, &paths[0], &po, &journal).is_replaced());

    let settled = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(settled.files_left(), 2);
    assert!(matches!(settled.jobs[0].state, SavedState::Done { saved, swap: Some(_) } if saved == 10_000));
    assert_eq!(settled.sessions[0].end, Some(SessionEnd::Interrupted));
    let log = run_log(&run_log_path(&env.journal())).unwrap();
    assert_eq!((log.len(), log[0].session.end, log[0].session.files_done), (1, Some(SessionEnd::Interrupted), 1));
    // Loading again does not log it twice.
    load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(run_log(&run_log_path(&env.journal())).unwrap().len(), 1);
}

#[test]
fn damaged_saved_run_is_set_aside() {
    let env = Env::new();
    let path = saved_run_path(&env.journal());
    fs::write(&path, b"{ not json").unwrap();
    assert!(load_saved_run(&env.journal()).unwrap().is_none());
    assert!(!path.exists());
    assert!(path.with_file_name("saved-run.corrupt.json").exists());
}

/// A clip with B-frames, a keyframe every second, rotation and tags (libx264 is only used
/// to make test input); `None` without ffmpeg + libx264 + libsvtav1 + libopus.
fn gop_clip(dir: &Path, secs: u32) -> Option<PathBuf> {
    let tools = crate::video::FfmpegTools::locate(None)?;
    let enc = crate::video::encode::list_encoders(&tools.ffmpeg);
    if !["libsvtav1", "libopus", "libx264"].iter().all(|e| enc.iter().any(|x| x == e)) {
        return None;
    }
    let raw = dir.join("raw.mp4");
    let ok = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size=320x180:rate=30000/1001:duration={secs}")])
        .args(["-f", "lavfi", "-i", &format!("sine=frequency=440:duration={secs}")])
        .args(["-vf", "noise=alls=3:allf=t", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "12", "-g", "30", "-bf", "3"])
        .args(["-c:a", "aac", "-b:a", "192k", "-metadata", "location=+48.8584+002.2945/", "-movflags", "+use_metadata_tags"])
        .arg(&raw)
        .status()
        .ok()?
        .success();
    if !ok {
        return None;
    }
    let p = dir.join("long.mp4");
    let ok = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
        .arg(&raw)
        .args(["-map", "0", "-map_metadata", "0", "-c", "copy", "-movflags", "+use_metadata_tags"])
        .arg(&p)
        .status()
        .ok()?
        .success();
    let _ = fs::remove_file(&raw);
    ok.then_some(p)
}

#[test]
fn stopped_video_keeps_segments_and_resume_joins_them() {
    let env = Env::new();
    let Some(clip) = gop_clip(&env.dir.path().join("files"), 16) else {
        eprintln!("skipped: no ffmpeg with libx264 + libsvtav1 + libopus");
        return;
    };
    let tools = crate::video::FfmpegTools::locate(None).unwrap();
    let source_frames = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "V:0", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
        .arg(&clip)
        .output()
        .unwrap();
    let source_frames: u64 = String::from_utf8_lossy(&source_frames.stdout).trim().trim_end_matches(',').parse().unwrap();
    let before = fs::read(&clip).unwrap();
    let config = VideoConfig { segment_seconds: 3.0, ..VideoConfig::default() };
    let jobs = Registry::with_defaults(config.clone()).plan(&[&clip]);
    let q = Queue::start(jobs, saving_options(&env)).unwrap();
    let rx = q.subscribe();
    let total = loop {
        match rx.recv_timeout(Duration::from_secs(300)).unwrap() {
            QueueEvent::JobSegments { kept, total, .. } if kept >= 2 => break total,
            QueueEvent::QueueFinished { .. } => panic!("finished before two segments"),
            _ => {}
        }
    };
    assert!(total >= 4, "{total} segments");
    q.stop();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.jobs[0].state, JobState::Stopped);
    assert_eq!(fs::read(&clip).unwrap(), before, "the original is untouched");
    assert!(!crate::temp_output_for(&clip).exists());
    let work = crate::video::segments::work_dir(&work_root(&env.journal()), &clip);
    let kept = crate::video::segments::Manifest::load(&work).unwrap().kept();
    assert!(kept >= 2);

    let saved = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(saved.jobs[0].segments, Some((kept, total)));
    assert_eq!(saved.jobs[0].state, SavedState::Pending);
    let jobs = Registry::with_defaults(config).plan(&[&clip]);
    let q = Queue::resume(saved, jobs, env.options()).unwrap();
    let rx = q.subscribe();
    let s = q.wait_timeout(Duration::from_secs(300)).unwrap();
    let first_report = drain(&rx).into_iter().find_map(|e| if let QueueEvent::JobSegments { kept, .. } = e { Some(kept) } else { None });
    assert_eq!(first_report, Some(kept), "resume starts from the kept segments");
    assert!(matches!(s.jobs[0].state, JobState::Done { .. }), "{:?}", s.jobs[0].state);
    assert!(!work.exists(), "segments are removed after the swap");

    let out = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "V:0", "-count_packets", "-show_entries", "stream=codec_name,nb_read_packets:stream_side_data=rotation", "-of", "csv=p=0"])
        .arg(&clip)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("av1"), "{text}");
    assert!(text.contains(&source_frames.to_string()), "{text} vs {source_frames}");
    assert!(text.contains("90"), "rotation kept: {text}");
    crate::video::segments::check_seams(&tools, None, &clip, source_frames, 0, &std::sync::atomic::AtomicBool::new(false)).unwrap();
}

#[test]
fn a_stop_while_joining_keeps_every_segment() {
    let env = Env::new();
    let Some(clip) = gop_clip(&env.dir.path().join("files"), 12) else {
        eprintln!("skipped: no ffmpeg with libx264 + libsvtav1 + libopus");
        return;
    };
    let before = fs::read(&clip).unwrap();
    let config = VideoConfig { segment_seconds: 3.0, ..VideoConfig::default() };
    let q = Queue::start(Registry::with_defaults(config.clone()).plan(&[&clip]), saving_options(&env)).unwrap();
    let rx = q.subscribe();
    let total = loop {
        match rx.recv_timeout(Duration::from_secs(300)).unwrap() {
            QueueEvent::JobSegments { kept, total, .. } if kept == total && total > 0 => break total,
            QueueEvent::QueueFinished { .. } => panic!("finished before the join"),
            _ => {}
        }
    };
    q.stop();
    let s = q.wait_timeout(WAIT).unwrap();
    if matches!(s.jobs[0].state, JobState::Done { .. }) {
        eprintln!("skipped: the join finished before the stop");
        return;
    }
    assert_eq!(s.jobs[0].state, JobState::Stopped);
    assert_eq!(fs::read(&clip).unwrap(), before);
    let saved = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(saved.jobs[0].segments, Some((total, total)));
    let q = Queue::resume(saved, Registry::with_defaults(config).plan(&[&clip]), env.options()).unwrap();
    let rx = q.subscribe();
    let s = q.wait_timeout(Duration::from_secs(300)).unwrap();
    let first_report = drain(&rx).into_iter().find_map(|e| if let QueueEvent::JobSegments { kept, .. } = e { Some(kept) } else { None });
    assert_eq!(first_report, Some(total), "resume only joins");
    assert!(matches!(s.jobs[0].state, JobState::Done { .. }), "{:?}", s.jobs[0].state);
}
#[test]
fn a_stop_while_verifying_keeps_every_segment() {
    let env = Env::new();
    let Some(clip) = gop_clip(&env.dir.path().join("files"), 12) else {
        eprintln!("skipped: no ffmpeg with libx264 + libsvtav1 + libopus");
        return;
    };
    let before = fs::read(&clip).unwrap();
    let config = VideoConfig { segment_seconds: 3.0, full_decode_check: true, ..VideoConfig::default() };
    let q = Queue::start(Registry::with_defaults(config.clone()).plan(&[&clip]), saving_options(&env)).unwrap();
    let rx = q.subscribe();
    let total = loop {
        match rx.recv_timeout(Duration::from_secs(300)).unwrap() {
            QueueEvent::JobStage { stage: Stage::Verifying, .. } => break q.snapshot().jobs[0].segments.unwrap().1,
            QueueEvent::QueueFinished { .. } => panic!("finished before the check"),
            _ => {}
        }
    };
    q.stop();
    let s = q.wait_timeout(WAIT).unwrap();
    assert_eq!(s.jobs[0].state, JobState::Stopped);
    assert_eq!(fs::read(&clip).unwrap(), before);
    let saved = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(saved.jobs[0].segments, Some((total, total)));
    let q = Queue::resume(saved, Registry::with_defaults(config).plan(&[&clip]), env.options()).unwrap();
    let rx = q.subscribe();
    let s = q.wait_timeout(Duration::from_secs(300)).unwrap();
    let first_report = drain(&rx).into_iter().find_map(|e| if let QueueEvent::JobSegments { kept, .. } = e { Some(kept) } else { None });
    assert_eq!(first_report, Some(total), "resume only joins");
    assert!(matches!(s.jobs[0].state, JobState::Done { .. }), "{:?}", s.jobs[0].state);
}

#[test]
fn stop_and_cancel_at_zero_percent_cpu_do_not_deadlock() {
    for cancel in [false, true] {
        let env = Env::new();
        let fake = Arc::new(Fake::new("f", 0.5).slow(40));
        let reg = registry(&[fake]);
        let paths = [env.file("a.f", 2000), env.file("b.f", 2000)];
        let cpu = crate::cpu::CpuLimit::new(0);
        let mut opts = env.options();
        opts.cpu = cpu;
        let q = Queue::start(reg.plan(&paths), opts).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        if cancel {
            q.cancel();
        } else {
            q.stop();
        }
        let s = q.wait_timeout(Duration::from_secs(5)).expect("shutdown must not deadlock at 0% CPU");
        assert!(s.finished);
    }
}

#[cfg(windows)]
#[test]
fn plan_skips_protected_system_paths() {
    let reg = registry(&[Arc::new(Fake::new("exe", 0.5))]);
    let plan = reg.plan(&[Path::new(r"C:\Windows\System32\notepad.exe")]);
    assert!(plan.is_empty());
}

#[cfg(windows)]
#[test]
fn plan_skips_offline_and_junction_files_without_estimating() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};
    use std::os::windows::ffi::OsStrExt;

    struct CountingShrinker(Arc<AtomicUsize>);
    impl Shrinker for CountingShrinker {
        fn name(&self) -> &'static str { "counting" }
        fn accepts(&self, p: &Path) -> bool { p.extension().and_then(|e| e.to_str()) == Some("f") }
        fn estimate_ratio(&self, _: &Path) -> f64 {
            self.0.fetch_add(1, Ordering::Relaxed);
            0.5
        }
        fn shrink(&self, _: &Path, _: &Path) -> Result<Candidate, Skip> { Err(Skip::NotWorthIt("test".into())) }
        fn verify(&self, _: &Path, _: &Path) -> Result<(), String> { Ok(()) }
    }

    let env = Env::new();
    let offline = env.file("cloud.f", 2000);
    let wide: Vec<u16> = offline.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated UTF-16.
    assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_OFFLINE) }, 0);

    let real = env.dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let real_file = real.join("nested.f");
    fs::write(&real_file, vec![1u8; 2000]).unwrap();
    let junc = env.dir.path().join("junc");
    let has_junc = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc)
        .arg(&real)
        .status()
        .is_ok_and(|s| s.success());

    let calls = Arc::new(AtomicUsize::new(0));
    let mut reg = Registry::empty();
    reg.add(Arc::new(CountingShrinker(Arc::clone(&calls))), Lossy::Never);
    let mut paths = vec![offline.clone()];
    if has_junc {
        paths.push(junc.join("nested.f"));
    }
    let planned = reg.plan(&paths);
    // Clear offline attribute before tempdir cleanup.
    unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_NORMAL) };
    if has_junc {
        let _ = fs::remove_dir(&junc);
    }
    assert!(planned.is_empty(), "offline and junction files must be skipped: {planned:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0, "estimate_ratio must never be called for skipped files");
}

#[test]
fn cancel_job_persists_to_saved_run() {
    let env = Env::new();
    let fake = Arc::new(Fake::new("f", 0.5).slow(150));
    let reg = registry(&[fake]);
    let paths = [env.file("a.f", 2000), env.file("b.f", 2000), env.file("c.f", 2000)];
    let mut opts = saving_options(&env);
    opts.workers = 1;
    let q = Queue::start(reg.plan(&paths), opts).unwrap();
    assert!(q.cancel_job(1));
    q.stop();
    let _ = q.wait_timeout(WAIT).unwrap();
    let saved = load_saved_run(&env.journal()).unwrap().unwrap();
    assert_eq!(saved.jobs[1].state, SavedState::Cancelled);
}

#[test]
fn non_cancel_failure_with_cancelled_filename_is_not_masked_as_stopped() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct FailNamed(Arc<AtomicBool>);
    impl Shrinker for FailNamed {
        fn name(&self) -> &'static str { "failnamed" }
        fn accepts(&self, p: &Path) -> bool { p.extension().and_then(|e| e.to_str()) == Some("f") }
        fn estimate_ratio(&self, _: &Path) -> f64 { 0.5 }
        fn shrink(&self, p: &Path, _: &Path) -> Result<Candidate, Skip> {
            self.0.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(80));
            Err(Skip::Failed(format!("broken file {}", p.display())))
        }
        fn verify(&self, _: &Path, _: &Path) -> Result<(), String> { Ok(()) }
    }
    let env = Env::new();
    let mut reg = Registry::empty();
    let started = Arc::new(AtomicBool::new(false));
    reg.add(Arc::new(FailNamed(started.clone())), Lossy::Never);
    let paths = [env.file("cancelled_clip.f", 2000), env.file("other.f", 2000)];
    let mut opts = saving_options(&env);
    opts.workers = 1;
    let q = Queue::start(reg.plan(&paths), opts).unwrap();
    while !started.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(1));
    }
    q.stop();
    let s = q.wait_timeout(WAIT).unwrap();
    assert!(matches!(s.jobs[0].state, JobState::Failed { .. }), "{:?}", s.jobs[0].state);
}
