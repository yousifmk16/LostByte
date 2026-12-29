//! Turns the page's plan into jobs for the engine queue (`lostbyte_shrink::queue`), and the
//! settings both the Shrink and History pages share: where the change log lives and where
//! originals go. The queue does the running (workers, pause, cancel, free-space check).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lostbyte_shrink::Shrinker;
use lostbyte_shrink::pdf::PdfShrinker;
use lostbyte_shrink::pipeline::{FolderRecycler, Recycler, TrashRecycler};
use lostbyte_shrink::queue::{Action, CpuLimit, PlannedJob, QueueOptions, SavedRun};
use lostbyte_shrink::video::{Preset, VideoConfig, VideoShrinker};

use serde::Deserialize;

use super::modes::{self, Mode};
use super::options::{Options, VideoSettings};
use super::plan::{self, Job, Kind};

/// Demo and test hook: use this change log instead of the real one, and keep originals in a
/// `bin` folder next to it instead of the system Recycle Bin.
pub const JOURNAL_ENV: &str = "LOSTBYTE_JOURNAL";

/// Room the pipeline keeps free beyond the file being written (see `pipeline::Options`).
pub const FREE_MARGIN: u64 = 64 * 1024 * 1024;

/// JPEG results below this size ratio are re-encodes (lossy); above it, lossless transcodes.
const JPEG_LOSSY_BELOW: f64 = 0.9;

/// Where the change log lives: `%LOCALAPPDATA%\LostByte\journal.jsonl` on Windows,
/// `$XDG_DATA_HOME/lostbyte/journal.jsonl` (or `~/.local/share/...`) elsewhere.
/// The one source of truth for the Shrink and History pages.
pub fn journal_path() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_JOURNAL.with(|t| t.borrow().clone()) {
        return p;
    }
    if let Some(p) = std::env::var_os(JOURNAL_ENV).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("LostByte"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .map(|p| p.join("lostbyte"))
    };
    base.unwrap_or_else(std::env::temp_dir)
        .join("journal.jsonl")
}

#[cfg(test)]
thread_local! {
    /// The change log of the test on this thread; its originals go to a `bin` folder next to it.
    pub(crate) static TEST_JOURNAL: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Whether originals go to a folder instead of the Recycle Bin: a demo or a test.
fn own_bin() -> bool {
    #[cfg(test)]
    if TEST_JOURNAL.with(|t| t.borrow().is_some()) {
        return true;
    }
    std::env::var_os(JOURNAL_ENV).is_some_and(|p| !p.is_empty())
}

/// Where replaced originals go: the system Recycle Bin, or with [`JOURNAL_ENV`] set a `bin`
/// folder next to that journal.
pub fn recycler() -> Arc<dyn Recycler> {
    if own_bin() {
        let dir = journal_path()
            .parent()
            .map(|d| d.join("bin"))
            .unwrap_or_else(|| PathBuf::from("bin"));
        if let Ok(r) = FolderRecycler::new(dir) {
            return Arc::new(r);
        }
    }
    Arc::new(TrashRecycler)
}

/// Queue settings for a run. `cpu` is the run's live CPU limit (it
/// starts at the Settings default; the page's slider changes it while the run goes).
/// `save` keeps the run on disk (next to the change log) so it can be stopped and resumed.
pub fn options(opts: &Options, cpu: CpuLimit, save: Option<serde_json::Value>) -> QueueOptions {
    let mut o = QueueOptions::new(journal_path());
    o.cpu = cpu;
    o.min_saving = opts.min_saving();
    o.tight_disk = opts.tight_disk;
    o.free_space_margin = FREE_MARGIN;
    o.recycler = recycler();
    o.save = save;
    o
}

/// The tag a job of `kind` carries in a saved run.
pub fn kind_tag(kind: Kind) -> &'static str {
    match kind {
        Kind::Video => "video",
        Kind::Jpeg => "jpeg",
        Kind::Png => "png",
        Kind::Pdf => "pdf",
    }
}

/// The tag of a job: its kind, and the menu mode after a `+` ("jpeg+encode").
pub fn job_tag(kind: Kind, mode: Option<Mode>) -> String {
    match mode {
        Some(m) => format!("{}+{}", kind_tag(kind), m.id()),
        None => kind_tag(kind).to_string(),
    }
}

pub fn kind_from_tag(tag: &str) -> Option<Kind> {
    let kind = tag.split('+').next().unwrap_or(tag);
    Kind::ALL.into_iter().find(|&k| kind_tag(k) == kind).filter(|_| !tag.contains('+') || mode_from_tag(tag).is_some())
}

pub fn mode_from_tag(tag: &str) -> Option<Mode> {
    tag.split_once('+').and_then(|(_, m)| Mode::from_id(m))
}

/// What a saved run needs to be rebuilt after a restart: the options that change how files
/// are shrunk, the video mode (0..=5), expert mode settings, the scanned root, and how each
/// video of `jobs` is encoded.
pub fn run_settings(
    opts: &Options,
    video_mode: usize,
    expert_enabled: bool,
    root: Option<&Path>,
    jobs: &[Job],
) -> serde_json::Value {
    let videos: HashMap<_, _> = jobs.iter().filter_map(|j| Some((j.path.to_string_lossy(), j.video?))).collect();
    serde_json::json!({
        "schema": super::options::OPTIONS_SCHEMA,
        "jpeg": opts.jpeg,
        "png": opts.png,
        "min_saving": opts.min_saving,
        "min_saving_pct": opts.min_saving_pct(),
        "tight_disk": opts.tight_disk,
        "vmaf": opts.vmaf,
        "video_mode": video_mode,
        "expert_enabled": expert_enabled,
        "expert_crf": opts.expert_crf,
        "expert_speed": opts.expert_speed,
        "expert_audio": opts.expert_audio,
        "root": root.map(|r| r.to_string_lossy().into_owned()),
        "videos": videos,
    })
}

/// The run's settings over `base` (today's options): what the run started with wins.
pub fn settings_of(v: &serde_json::Value, base: &Options) -> (Options, usize, bool, Option<PathBuf>) {
    let mut o = base.clone();
    let n = |key: &str, d: usize| v.get(key).and_then(serde_json::Value::as_u64).map_or(d, |x| x as usize);
    o.jpeg = n("jpeg", o.jpeg);
    o.png = n("png", o.png);
    let schema = v.get("schema").and_then(serde_json::Value::as_u64).map(|x| x as u32);
    let min_saving_pct = v.get("min_saving_pct").and_then(serde_json::Value::as_u64).map(|x| x as u32);
    let min_saving_raw = v.get("min_saving").and_then(serde_json::Value::as_u64).map(|x| x as usize);
    o.min_saving = super::options::resolve_min_saving(schema, min_saving_pct, min_saving_raw, o.min_saving);
    o.vmaf = n("vmaf", o.vmaf);
    o.tight_disk = v.get("tight_disk").and_then(serde_json::Value::as_bool).unwrap_or(o.tight_disk);
    let video_mode = if let Some(m) = v.get("video_mode").and_then(serde_json::Value::as_u64) {
        (m as usize).min(super::options::VIDEO_MODE_COUNT - 1)
    } else if let Some(legacy) = v.get("video_preset").and_then(serde_json::Value::as_u64) {
        if legacy == 2 { 4 } else { 1 }
    } else {
        o.video_mode
    };
    o.video_mode = video_mode;
    o.expert_crf = v
        .get("expert_crf")
        .and_then(serde_json::Value::as_u64)
        .map_or(o.expert_crf, |c| (c as u32).clamp(18, 40));
    o.expert_speed = v
        .get("expert_speed")
        .and_then(serde_json::Value::as_u64)
        .map_or(o.expert_speed, |s| (s as u32).clamp(1, 10));
    o.expert_audio = n("expert_audio", o.expert_audio).min(super::options::AUDIO_BITRATES_KBPS.len() - 1);
    let expert_enabled = v.get("expert_enabled").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let root = v.get("root").and_then(serde_json::Value::as_str).map(PathBuf::from);
    (o, video_mode, expert_enabled, root)
}

/// Leaves out of a saved run the jobs whose tag this version does not know (runs saved
/// before "Compress in place" was removed had "wof" jobs), so the rest can still resume.
pub fn drop_unknown_jobs(run: &mut SavedRun) {
    run.jobs.retain(|j| kind_from_tag(&j.tag).is_some());
}

/// The page's jobs of a saved run, in its order; `page` is for videos of runs saved before
/// each had its own settings. Call [`drop_unknown_jobs`] first.
pub fn saved_jobs(run: &SavedRun, root: Option<&Path>, page: VideoSettings) -> Vec<Job> {
    let video = |path: &Path| {
        let own = run.settings.get("videos")?.get(path.to_string_lossy().as_ref())?;
        VideoSettings::deserialize(own).ok()
    };
    run.jobs
        .iter()
        .filter_map(|j| {
            let kind = kind_from_tag(&j.tag)?;
            let rel = root
                .and_then(|r| j.path.strip_prefix(r).ok())
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| j.path.to_string_lossy().into_owned());
            Some(Job {
                kind,
                path: j.path.clone(),
                rel,
                size: j.size,
                after: j.size.saturating_sub(j.estimated_saving),
                mode: mode_from_tag(&j.tag),
                video: (kind == Kind::Video).then(|| video(&j.path).unwrap_or(page)),
            })
        })
        .collect()
}

/// Demo hook: `LOSTBYTE_SEGMENT_SECONDS` makes short demo videos run in segments. Only with a
/// test journal (`LOSTBYTE_JOURNAL`).
fn demo_segment_seconds() -> Option<f64> {
    std::env::var_os("LOSTBYTE_JOURNAL").filter(|v| !v.is_empty())?;
    std::env::var("LOSTBYTE_SEGMENT_SECONDS").ok()?.parse().ok().filter(|s: &f64| *s >= 1.0)
}

/// The plan's jobs as queue jobs, in the same order (queue job id = index in `jobs`).
/// The action follows the page's group, not the file extension.
/// Videos with the same settings share a shrinker. It gets no thread cap of its own: each encode takes its threads from the
/// run's live CPU limit when it starts, so raising the limit speeds up the rest of the run.
pub fn planned(jobs: &[Job], opts: &Options) -> Vec<PlannedJob> {
    let png: Arc<dyn Shrinker> = Arc::new(opts.png_shrinker());
    let jpeg: Arc<dyn Shrinker> = Arc::new(opts.jpeg_shrinker());
    let pdf: Arc<dyn Shrinker> = Arc::new(PdfShrinker::lossless());
    let shrinker = |s: VideoSettings| Arc::new(VideoShrinker::new(VideoConfig {
        preset: plan::video_preset(s.mode),
        expert: s.expert,
        tuning: s.tuning,
        min_saving: opts.min_saving(),
        drop_data_streams: true,
        allow_lossy_features: true,
        probe_for_estimate: false,
        vmaf_min: opts.vmaf_min(),
        segment_seconds: demo_segment_seconds().unwrap_or(lostbyte_shrink::video::DEFAULT_SEGMENT_SECONDS),
        ..VideoConfig::default()
    }));
    let mut shrinkers = HashMap::new();
    let mut video = |j: &Job| {
        let settings = j.video.unwrap_or_else(|| opts.video(false));
        Action::Video(Arc::clone(shrinkers.entry(settings).or_insert_with(|| shrinker(settings))))
    };
    jobs.iter()
        .map(|j| {
            let ratio = if j.size > 0 {
                j.after as f64 / j.size as f64
            } else {
                1.0
            };
            let picked = j.mode.filter(|m| m.applies(j.kind)).and_then(|m| {
                let action = match j.kind {
                    Kind::Video => video(j),
                    k => Action::Shrink(modes::shrinker(k, m, opts)?),
                };
                Some((action, m.lossy(j.kind)))
            });
            let (action, lossy) = if let Some(p) = picked { p } else { match j.kind {
                Kind::Video => (video(j), true),
                Kind::Jpeg => (Action::Shrink(Arc::clone(&jpeg)), opts.jpeg_lossy() && ratio < JPEG_LOSSY_BELOW),
                Kind::Png => (Action::Shrink(Arc::clone(&png)), false),
                Kind::Pdf => (Action::Shrink(Arc::clone(&pdf)), false),
            } };
            PlannedJob {
                path: j.path.clone(),
                size: j.size,
                label: action.label(),
                action,
                lossy,
                estimated_ratio: ratio.clamp(0.0, 1.0),
                estimated_saving: j.size.saturating_sub(j.after),
                tag: job_tag(j.kind, j.mode),
            }
        })
        .collect()
}

/// Text for what happens to a file of `kind`.
pub fn step_label(kind: Kind, preset: Preset) -> &'static str {
    match kind {
        Kind::Video => match preset {
            Preset::Av1Fast => "encoding to AV1 (Fast)",
            Preset::KeepQuality => "encoding to AV1 (Slow)",
            Preset::HevcFast => "encoding to H.265 (Fast)",
            Preset::HevcSlow => "encoding to H.265 (Slow)",
            Preset::H264Fast => "encoding to H.264 (Fast)",
            Preset::H264Slow => "encoding to H.264 (Slow)",
        },
        Kind::Jpeg => "optimizing JPEG",
        Kind::Png => "optimizing PNG (lossless)",
        Kind::Pdf => "repacking PDF (lossless)",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lostbyte_shrink::queue::{JobState, Queue};
    use std::path::Path;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// A flat grey RGB PNG stored without compression, so oxipng shrinks it a lot.
    pub(crate) fn stored_png(w: u32, h: u32) -> Vec<u8> {
        let mut raw = Vec::new();
        for _ in 0..h {
            raw.push(0u8);
            raw.extend(std::iter::repeat_n(128u8, (w * 3) as usize));
        }
        let mut z = vec![0x78, 0x01];
        let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, c) in chunks.iter().enumerate() {
            z.push(u8::from(i + 1 == chunks.len()));
            let len = c.len() as u16;
            z.extend(len.to_le_bytes());
            z.extend((!len).to_le_bytes());
            z.extend(*c);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + u32::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend(((b << 16) | a).to_be_bytes());
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut chunk = |kind: &[u8], data: &[u8]| {
            out.extend((data.len() as u32).to_be_bytes());
            let mut c = kind.to_vec();
            c.extend(data);
            out.extend(&c);
            out.extend(crc32(&c).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 2, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IDAT", &z);
        chunk(b"IEND", &[]);
        out
    }

    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lostbyte-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn job(kind: Kind, path: PathBuf, size: u64) -> Job {
        Job {
            kind,
            rel: path.display().to_string(),
            path,
            size,
            after: size / 2,
            mode: None,
            video: None,
        }
    }

    /// Queue options that keep everything inside `dir`.
    pub(crate) fn test_options(dir: &Path) -> QueueOptions {
        let mut o = QueueOptions::new(dir.join("log").join("journal.jsonl"));
        o.recycler = Arc::new(FolderRecycler::new(dir.join("bin")).unwrap());
        o.free_space_margin = 0;
        o.min_saving = 0.10;
        o
    }

    #[test]
    fn plan_jobs_keep_order_and_group_action() {
        let jobs = vec![
            job(Kind::Png, "a.png".into(), 100),
            job(Kind::Pdf, "b.pdf".into(), 100),
            job(Kind::Jpeg, "c.jpg".into(), 100),
        ];
        let p = planned(&jobs, &Options::default());
        assert_eq!(p.len(), 3);
        assert!(p[1].label.to_lowercase().contains("pdf"), "{}", p[1].label);
        assert!(p[2].lossy, "ratio 0.5 is a re-encode");
        assert!(!p[0].lossy && !p[1].lossy);
        assert_eq!(p[0].estimated_saving, 50);
        let lossless = Options { jpeg: 3, ..Options::default() };
        let p = planned(&jobs, &lossless);
        assert!(!p[2].lossy, "lossless only never re-encodes");
    }

    #[test]
    fn a_saved_run_rebuilds_the_same_jobs_and_settings() {
        let root = PathBuf::from(if cfg!(windows) { r"D:\media" } else { "/media" });
        let mut jobs = vec![
            job(Kind::Video, root.join("trip").join("a.mp4"), 1000),
            job(Kind::Jpeg, root.join("b.jpg"), 400),
            job(Kind::Pdf, root.join("c.pdf"), 300),
        ];
        let opts = Options {
            jpeg: 2,
            png: 1,
            min_saving: 2,
            tight_disk: true,
            vmaf: 1,
            video_mode: 3,
            expert_crf: 22,
            expert_speed: 6,
            expert_audio: 2,
            ..Options::default()
        };
        let own = VideoSettings { mode: 0, ..opts.video(true) };
        jobs[0].video = Some(own);
        let settings = run_settings(&opts, 3, true, Some(&root), &jobs);
        let planned_jobs = planned(&jobs, &opts);
        assert_eq!(planned_jobs[0].tag, "video");
        let saved = SavedRun::new(&planned_jobs, settings);
        let text = serde_json::to_string(&saved).unwrap();
        let mut back: SavedRun = serde_json::from_str(&text).unwrap();

        let (o, mode, expert_on, r) = settings_of(&back.settings, &Options::default());
        assert_eq!((o.jpeg, o.png, o.min_saving, o.tight_disk, o.vmaf), (2, 1, 2, true, 1));
        assert_eq!((mode, expert_on, o.expert_crf, o.expert_speed, o.expert_audio), (3, true, 22, 6, 2));
        assert_eq!(r.as_deref(), Some(root.as_path()));
        // Legacy saved run without video_mode falls back from video_preset.
        let (_, legacy_mode, legacy_ex, _) = settings_of(&serde_json::json!({"video_preset": 2}), &Options::default());
        assert_eq!((legacy_mode, legacy_ex), (4, false));
        let again = saved_jobs(&back, r.as_deref(), o.video(true));
        assert_eq!((again[0].video, again[1].video), (Some(own), None));
        assert_eq!(again.iter().map(|j| j.kind).collect::<Vec<_>>(), vec![Kind::Video, Kind::Jpeg, Kind::Pdf]);
        assert_eq!(again[0].rel, Path::new("trip").join("a.mp4").to_string_lossy());
        assert_eq!((again[1].size, again[1].after), (jobs[1].size, jobs[1].after));
        assert_eq!(kind_from_tag("nope"), None);
        // A run saved with a "Compress in place" job still resumes without it.
        back.jobs[1].tag = "wof".into();
        drop_unknown_jobs(&mut back);
        assert_eq!(back.jobs.len(), 2);
        assert_eq!(saved_jobs(&back, r.as_deref(), o.video(true)).iter().map(|j| j.kind).collect::<Vec<_>>(), vec![Kind::Video, Kind::Pdf]);
    }

    #[test]
    fn menu_modes_pick_their_shrinker_and_survive_a_saved_run() {
        let mut jobs = vec![
            job(Kind::Jpeg, "a.jpg".into(), 100),
            job(Kind::Jpeg, "b.jpg".into(), 100),
            job(Kind::Pdf, "c.pdf".into(), 100),
            job(Kind::Png, "d.png".into(), 100),
            job(Kind::Video, "e.mp4".into(), 100),
        ];
        jobs[0].mode = Some(Mode::Encode);
        jobs[1].mode = Some(Mode::Compress);
        jobs[2].mode = Some(Mode::Encode);
        jobs[3].mode = Some(Mode::Both);
        jobs[4].mode = Some(Mode::Both);
        let p = planned(&jobs, &Options::default());
        assert!(p[0].lossy && !p[1].lossy);
        assert_eq!(p[2].label, "pdf (images)");
        assert!(p[2].lossy && !p[3].lossy && p[4].lossy && p[4].action.is_video());
        assert_eq!(p[0].tag, "jpeg+encode");
        assert_eq!(p[3].tag, "png+both");
        let mut saved = SavedRun::new(&p, serde_json::json!({}));
        drop_unknown_jobs(&mut saved);
        assert_eq!(saved.jobs.len(), 5);
        let back = saved_jobs(&saved, None, Options::default().video(false));
        assert_eq!(back.iter().map(|j| j.mode).collect::<Vec<_>>(), jobs.iter().map(|j| j.mode).collect::<Vec<_>>());
        assert_eq!(kind_from_tag("jpeg+nope"), None);
        assert_eq!(kind_from_tag("pdf+compress"), Some(Kind::Pdf));
    }

    #[test]
    fn queue_options_follow_the_page_options() {
        let o = options(&Options { min_saving: 4, tight_disk: true, ..Options::default() }, CpuLimit::default(), None);
        assert!((o.min_saving - 0.30).abs() < 1e-9 && o.tight_disk);
        assert_eq!(o.free_space_margin, FREE_MARGIN);
        assert_eq!(o.cpu.percent(), 100);
    }

    #[test]
    fn the_live_cpu_limit_reaches_the_queue_and_ffmpeg_is_left_uncapped() {
        let cpu = CpuLimit::new(30);
        let o = options(&Options::default(), cpu.clone(), None);
        cpu.set(5);
        assert_eq!(o.cpu.percent(), 5, "the queue shares the page's limit");
        let jobs = vec![job(Kind::Video, "a.mp4".into(), 100)];
        let p = planned(&jobs, &Options::default());
        let Action::Video(v) = &p[0].action else {
            panic!("video job expected");
        };
        assert_eq!(v.config().threads, 0, "the Job Object caps it, so it can speed up live");
    }


    #[test]
    fn queue_shrinks_plan_png_and_skips_broken() {
        let dir = temp_dir("queue");
        let good = dir.join("flat.png");
        let png = stored_png(256, 256);
        std::fs::write(&good, &png).unwrap();
        let bad = dir.join("broken.png");
        std::fs::write(&bad, vec![7u8; 100_000]).unwrap();
        let jobs = vec![
            job(Kind::Png, good.clone(), png.len() as u64),
            job(Kind::Png, bad.clone(), 100_000),
        ];
        let q = Queue::start(
            planned(&jobs, &Options::default()),
            test_options(&dir),
        )
        .unwrap();
        let status = q.wait();
        assert!(
            matches!(status.jobs[0].state, JobState::Done { swap: Some(_), .. }),
            "{:?}",
            status.jobs[0]
        );
        assert!(std::fs::metadata(&good).unwrap().len() < png.len() as u64 / 2);
        assert!(matches!(
            status.jobs[1].state,
            JobState::Skipped { .. } | JobState::Failed { .. }
        ));
        assert_eq!(
            std::fs::read(&bad).unwrap(),
            vec![7u8; 100_000],
            "untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_of_migrates_legacy_min_saving_and_reads_schema_2() {
        let base = Options::default();
        let v010 = serde_json::json!({ "min_saving": 1, "video_preset": 0 });
        let (o, mode, _, _) = settings_of(&v010, &base);
        assert_eq!(o.min_saving, 2); // 10%
        assert_eq!(mode, 1);

        let v011 = serde_json::json!({ "schema": 2, "min_saving": 0, "min_saving_pct": 0 });
        let (o2, _, _, _) = settings_of(&v011, &base);
        assert_eq!(o2.min_saving, 0); // Any
    }
}
