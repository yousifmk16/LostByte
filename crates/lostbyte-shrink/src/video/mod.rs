//! Video shrinker: re-encodes to AV1 (SVT-AV1, or a GPU AV1 encoder for "Fast") + Opus, or to
//! hardware H.264 for "Plays everywhere", by running a separately shipped LGPL FFmpeg build as a child process.
//! FFmpeg is never linked, and no GPL encoder (libx264/libx265) is ever used.

pub mod auto;
pub mod encode;
pub mod presets;
pub mod probe;
pub mod quality;
pub mod segments;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::{Candidate, Shrinker, Skip};

pub use auto::{Quality, Tuning, VideoKind};
pub use encode::{EncodeError, EncoderSupport, FfmpegTools, Progress, ProgressParser, encoders_available};
pub use presets::{Container, EncodePlan, ExpertVideo, HwAv1, HwH264, HwHevc, PlanOptions, Preset, VIDEO_EXTENSIONS, VideoTradeoff, analyze_video};
pub use probe::{ProbeInfo, StreamInfo, StreamKind};

/// Settings for [`VideoShrinker`].
#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub preset: Preset,
    /// Optional manual Expert Mode overrides (CRF, speed preset, audio bitrate).
    pub expert: Option<ExpertVideo>,
    /// Kind of video, wanted quality and frame rate.
    pub tuning: Tuning,
    /// The smallest worthwhile saving (0.1 = 10 %): when the samples promise less, the file is
    /// left alone.
    pub min_saving: f64,
    /// Folder holding ffmpeg/ffprobe (or ffmpeg's own path), tried after the app's folder.
    pub ffmpeg_path: Option<PathBuf>,
    /// Drop data/timecode/telemetry streams instead of skipping such files.
    pub drop_data_streams: bool,
    /// Allow encoding videos even when features/streams would be lost (Dolby Vision, HDR,
    /// incompatible subtitles, attachments, legacy container conversion, modern codecs).
    pub allow_lossy_features: bool,
    /// Also decode the whole output in `verify` (slow: roughly one more pass over the video).
    pub full_decode_check: bool,
    /// Let `estimate_ratio` run ffprobe (≈ 30–100 ms per file); otherwise use the codec-less
    /// fallback table.
    pub probe_for_estimate: bool,
    /// Kill ffmpeg if it prints no progress for this long (it can hang after muxer errors).
    pub stall_timeout: Duration,
    /// Reject an encode whose VMAF score against the original is below this (needs an ffmpeg
    /// build with libvmaf; without one the check is skipped).
    pub vmaf_min: Option<f64>,
    /// A fixed cap on the CPU threads FFmpeg may use, for the whole run; on Windows the
    /// encoder process is also pinned to that many logical processors. 0 = follow the live
    /// [`crate::cpu::CpuLimit`] each encode starts under, if any.
    pub threads: usize,
    /// Length of the resumable segments SVT-AV1 encodes are cut into when a work folder is
    /// given ([`VideoShrinker::shrink_resumable`]); videos shorter than two segments are
    /// encoded in one go. 0 = never segment.
    pub segment_seconds: f64,
}

impl Default for VideoConfig {
    fn default() -> Self {
        VideoConfig {
            preset: Preset::KeepQuality,
            expert: None,
            tuning: Tuning::default(),
            min_saving: 0.0,
            ffmpeg_path: None,
            drop_data_streams: false,
            allow_lossy_features: false,
            full_decode_check: false,
            probe_for_estimate: true,
            stall_timeout: Duration::from_secs(300),
            vmaf_min: None,
            threads: 0,
            segment_seconds: DEFAULT_SEGMENT_SECONDS,
        }
    }
}

/// Default segment length: a stop loses at most this much encoding.
pub const DEFAULT_SEGMENT_SECONDS: f64 = 300.0;

/// Room a segmented encode wants on the work folder's drive beyond half the input's size.
const WORK_MARGIN: u64 = 256 * 1024 * 1024;

/// Progress callback: the file being encoded and how far along it is.
pub type ProgressFn = dyn Fn(&Path, Progress) + Send + Sync;

/// The FFmpeg-based [`Shrinker`].
pub struct VideoShrinker {
    config: VideoConfig,
    tools: OnceLock<Option<FfmpegTools>>,
    encoders: OnceLock<Vec<String>>,
    filters: OnceLock<Vec<String>>,
    hw_h264: OnceLock<Option<HwH264>>,
    hw_hevc: OnceLock<Option<HwHevc>>,
    hw_av1: OnceLock<Option<HwAv1>>,
    nv_uhq: OnceLock<bool>,
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<ProgressFn>>,
}

impl Default for VideoShrinker {
    fn default() -> Self {
        Self::new(VideoConfig::default())
    }
}

impl VideoShrinker {
    pub fn new(config: VideoConfig) -> Self {
        VideoShrinker {
            config,
            tools: OnceLock::new(),
            encoders: OnceLock::new(),
            filters: OnceLock::new(),
            hw_h264: OnceLock::new(),
            hw_hevc: OnceLock::new(),
            hw_av1: OnceLock::new(),
            nv_uhq: OnceLock::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
        }
    }

    /// Reports encode progress through `f` (called from the encoding thread, ~2× a second).
    pub fn with_progress(mut self, f: impl Fn(&Path, Progress) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }

    pub fn config(&self) -> &VideoConfig {
        &self.config
    }

    /// Setting this flag kills the running encode (and every later one until it is cleared).
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// The located ffmpeg/ffprobe, found once and cached.
    pub fn tools(&self) -> Option<&FfmpegTools> {
        self.tools.get_or_init(|| FfmpegTools::locate(self.config.ffmpeg_path.as_deref())).as_ref()
    }

    fn require_tools(&self) -> Result<&FfmpegTools, Skip> {
        self.tools().ok_or_else(|| Skip::Failed("ffmpeg/ffprobe not found next to LostByte, in settings or on PATH".into()))
    }

    fn has_encoder(&self, tools: &FfmpegTools, name: &str) -> bool {
        self.encoders.get_or_init(|| encode::list_encoders(&tools.ffmpeg)).iter().any(|e| e == name)
    }

    /// Whether the located ffmpeg has the libvmaf filter for the quality check.
    pub fn has_vmaf(&self) -> bool {
        self.tools().is_some_and(|t| {
            self.filters.get_or_init(|| quality::list_filters(&t.ffmpeg)).iter().any(|f| f == "libvmaf")
        })
    }

    /// The working hardware H.264 encoder, detected once (tries a tiny encode on each).
    pub fn hw_h264(&self) -> Option<HwH264> {
        *self.hw_h264.get_or_init(|| self.tools().and_then(|t| encode::detect_hw_h264(&t.ffmpeg)))
    }

    /// The working hardware H.265 (HEVC) encoder, detected once (tries a tiny encode on each).
    pub fn hw_hevc(&self) -> Option<HwHevc> {
        *self.hw_hevc.get_or_init(|| self.tools().and_then(|t| encode::detect_hw_hevc(&t.ffmpeg)))
    }

    /// The working hardware AV1 encoder for [`Preset::FastAv1`] / [`Preset::Av1Fast`], detected once.
    pub fn hw_av1(&self) -> Option<HwAv1> {
        *self.hw_av1.get_or_init(|| self.tools().and_then(|t| encode::detect_hw_av1(&t.ffmpeg)))
    }

    /// Which encoders the located ffmpeg offers (listed, not test-encoded); `None` without
    /// ffmpeg. See [`encoders_available`].
    pub fn encoder_support(&self) -> Option<EncoderSupport> {
        self.tools().map(encoders_available)
    }

    /// Runs ffprobe on `path`.
    pub fn probe(&self, path: &Path) -> Result<ProbeInfo, String> {
        let tools = self.tools().ok_or("ffprobe not found")?;
        probe::probe(tools, path)
    }

    /// Whether `path` has any supported video file extension (including legacy containers like
    /// `.avi`, `.wmv`, `.flv`, `.ts` that convert to `.mp4` when opted in).
    pub fn accepts_any_video(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
    }

    /// Threads for an ffmpeg started now: the fixed cap, or what the live limit allows.
    fn threads(&self) -> usize {
        match self.config.threads {
            0 => crate::cpu::current().map_or(0, |l| l.child_threads()),
            n => n,
        }
    }

    fn plan_options(&self) -> PlanOptions {
        let hw_av1 = if self.config.preset == Preset::Av1Fast { self.hw_av1() } else { self.config.preset.hw_av1() };
        let nv_uhq = || *self.nv_uhq.get_or_init(|| self.tools().is_some_and(|t| encode::nv_uhq_works(&t.ffmpeg)));
        PlanOptions {
            preset: self.config.preset,
            hw_h264: if self.config.preset.is_h264() { self.hw_h264() } else { None },
            hw_hevc: if self.config.preset.is_hevc() { self.hw_hevc() } else { None },
            hw_av1,
            expert: self.config.expert,
            crf: match self.config.tuning.quality {
                Quality::Fixed(q) => Some(q),
                _ => None,
            },
            lower_fps: self.config.tuning.lower_fps,
            nv_uhq: hw_av1 == Some(HwAv1::Nvenc) && nv_uhq(),
            drop_data_streams: self.config.drop_data_streams,
            allow_lossy_features: self.config.allow_lossy_features,
            threads: self.threads(),
        }
    }

    /// Decides the command line for `input` without running it.
    pub fn plan(&self, input: &Path, output: &Path, info: &ProbeInfo) -> Result<EncodePlan, Skip> {
        if self.config.allow_lossy_features {
            probe::check_structural(info).map_err(Skip::NotWorthIt)?;
        } else if self.config.preset.is_h264() || self.config.preset.is_hevc() {
            probe::check_basic(info).map_err(Skip::NotWorthIt)?;
        } else {
            probe::check_worth_it(info).map_err(Skip::NotWorthIt)?;
        }
        presets::build_plan(input, output, info, &self.plan_options()).map_err(Skip::NotWorthIt)
    }

    /// `opts` with the quality number for this video: the one the samples lead to, else the
    /// typical one of its kind.
    fn tuned(&self, tools: &FfmpegTools, input: &Path, info: &ProbeInfo, opts: PlanOptions, resuming: bool, cancel: &AtomicBool) -> Result<PlanOptions, Skip> {
        let (Some(main), None) = (info.video(), opts.crf) else { return Ok(opts) };
        let tuning = self.config.tuning;
        // Intel and AMD encoders have no measured range to search. Kept segments were encoded
        // with their own number.
        let found = if resuming || presets::quality_range(&opts, main).is_none() || !self.has_vmaf() {
            Err(String::new())
        } else {
            auto::find_quality(tools, input, info, &opts, tuning, self.config.min_saving, cancel)
        };
        match found {
            _ if cancel.load(Ordering::Relaxed) => Err(Skip::Failed("encode cancelled".into())),
            Ok(auto::Found::Use(q)) => Ok(PlanOptions { crf: Some(q), ..opts }),
            Ok(auto::Found::LittleToGain(ratio)) => Err(Skip::NotWorthIt(if ratio >= 1.0 {
                "already as small as it gets at this quality".into()
            } else {
                format!("would only save about {:.0}% at this quality", (1.0 - ratio) * 100.0)
            })),
            Err(_) => Ok(PlanOptions { crf: Some(presets::start_quality(&opts, main, tuning)), ..opts }),
        }
    }

    /// [`Shrinker::shrink`] with an explicit progress callback and cancel flag.
    pub fn shrink_with(
        &self,
        input: &Path,
        output: &Path,
        on_progress: &dyn Fn(Progress),
        cancel: &AtomicBool,
    ) -> Result<Candidate, Skip> {
        self.shrink_resumable(input, output, None, on_progress, &|_, _| {}, cancel)
    }

    /// [`VideoShrinker::shrink_with`] that can stop and pick up again: with `work_root`, a
    /// long SVT-AV1 encode runs in segments kept in a folder under it (see [`segments`]), so
    /// a cancelled encode resumes at the first missing segment next time. `on_segments`
    /// gets (kept, total). The caller removes the work folder ([`segments::work_dir`]) once
    /// the file is done with. Files that cannot be split are encoded in one go.
    pub fn shrink_resumable(
        &self,
        input: &Path,
        output: &Path,
        work_root: Option<&Path>,
        on_progress: &dyn Fn(Progress),
        on_segments: &dyn Fn(usize, usize),
        cancel: &AtomicBool,
    ) -> Result<Candidate, Skip> {
        let tools = self.require_tools()?;
        let info = probe::probe(tools, input).map_err(Skip::Failed)?;
        let plan = self.plan(input, output, &info)?;
        let audio_encoder = if self.config.preset.uses_aac() { "aac" } else { "libopus" };
        let encodes_audio = plan
            .args
            .windows(2)
            .any(|w| w[0].to_string_lossy().starts_with("-c:") && w[1] == audio_encoder);
        if !self.has_encoder(tools, plan.video_encoder) {
            return Err(Skip::Failed(format!("this ffmpeg build has no {} encoder", plan.video_encoder)));
        }
        if encodes_audio && !self.has_encoder(tools, audio_encoder) {
            return Err(Skip::Failed(format!("this ffmpeg build has no {audio_encoder} encoder")));
        }
        let resuming = work_root.and_then(|root| segments::Manifest::progress_of(root, input)).is_some_and(|(kept, _)| kept > 0);
        let opts = self.tuned(tools, input, &info, self.plan_options(), resuming, cancel)?;
        let plan = presets::build_plan(input, output, &info, &opts).map_err(Skip::NotWorthIt)?;
        let every = self.config.segment_seconds;
        let segmented = work_root.filter(|root| {
            every > 0.0 && info.duration >= 2.0 * every && presets::segmentable(&info, &opts) && room_for_segments(root, input)
        });
        if let Some(root) = segmented {
            let run = segments::Run { tools, opts, fixed_threads: self.config.threads, every, stall_timeout: self.config.stall_timeout, on_progress, on_segments, cancel };
            match segments::encode(&run, input, output, &info, root) {
                Ok(()) => return self.smaller(input, output, plan.target_extension),
                Err(segments::SegError::Cancelled) => {
                    let _ = std::fs::remove_file(output);
                    return Err(Skip::Failed(format!("encode {}", EncodeError::Cancelled)));
                }
                Err(segments::SegError::Failed(e)) => {
                    let _ = std::fs::remove_file(output);
                    return Err(Skip::Failed(format!("encode {e}")));
                }
                Err(segments::SegError::Fallback(_)) => {
                    let _ = std::fs::remove_dir_all(segments::work_dir(root, input));
                    on_segments(0, 0);
                }
            }
        }
        let result = encode::run_ffmpeg(
            &tools.ffmpeg,
            &plan.args,
            info.duration,
            on_progress,
            cancel,
            self.config.stall_timeout,
            self.config.threads,
        );
        if let Err(e) = result {
            let _ = std::fs::remove_file(output);
            return Err(Skip::Failed(format!("encode {e}")));
        }
        self.smaller(input, output, plan.target_extension)
    }

    fn smaller(&self, input: &Path, output: &Path, target_extension: Option<&'static str>) -> Result<Candidate, Skip> {
        let in_len = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
        let out_len = std::fs::metadata(output).map(|m| m.len()).unwrap_or(u64::MAX);
        if out_len >= in_len {
            let _ = std::fs::remove_file(output);
            return Err(Skip::NotWorthIt(format!(
                "re-encode was not smaller ({} vs {})",
                Self::fmt_bytes(out_len),
                Self::fmt_bytes(in_len)
            )));
        }
        Ok(Candidate { output: output.to_path_buf(), lossy: true, target_extension })
    }

    /// Compact human-readable byte size for skip/error messages.
pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Checks `candidate` against `original`; see [`verify_probes`]. With `full_decode` the
    /// whole candidate is also decoded and must produce no errors.
    pub fn verify_files(&self, original: &Path, candidate: &Path, full_decode: bool) -> Result<(), String> {
        self.verify_files_cancel(original, candidate, full_decode, &AtomicBool::new(false))
    }

    /// Cancellable [`verify_files`] using this shrinker's `full_decode_check` setting.
    pub fn verify_with_cancel(&self, original: &Path, candidate: &Path, cancel: &AtomicBool) -> Result<(), String> {
        self.verify_files_cancel(original, candidate, self.config.full_decode_check, cancel)
    }

    /// Cancellable [`verify_files`].
    pub fn verify_files_cancel(
        &self,
        original: &Path,
        candidate: &Path,
        full_decode: bool,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let tools = self.tools().ok_or("ffprobe not found")?;
        let a = probe::probe(tools, original)?;
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let b = probe::probe(tools, candidate).map_err(|e| format!("output unreadable: {e}"))?;
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        verify_probes_mode(&a, &b, !self.config.allow_lossy_features)?;
        if full_decode {
            encode::full_decode_check_cancel(&tools.ffmpeg, candidate, cancel)?;
        }
        if let (Some(min), Some(v)) = (self.config.vmaf_min, b.main_videos().next())
            && self.has_vmaf()
        {
            let score = quality::vmaf_score_cancel(&tools.ffmpeg, candidate, original, v.width, v.height, self.threads(), cancel)?;
            quality::check_score(score, min)?;
        }
        Ok(())
    }
}

/// Whether the drive of `root` has room for the segments of `input` (they are smaller than
/// the input; half of it plus a margin is asked for).
fn room_for_segments(root: &Path, input: &Path) -> bool {
    let need = std::fs::metadata(input).map_or(u64::MAX, |m| m.len() / 2).saturating_add(WORK_MARGIN);
    std::fs::create_dir_all(root).is_ok() && fs4::available_space(root).is_ok_and(|free| free >= need)
}

/// Format tags that are rewritten by the muxer and therefore not compared.
const VOLATILE_TAGS: &[&str] = &["major_brand", "minor_version", "compatible_brands", "encoder", "duration"];

/// Compares the probes of the original and the re-encoded file: duration within 0.5 s or
/// 0.5 %, same number of video and audio streams, same picture size (an odd last row/column
/// may be cropped) and rotation, and every container tag (creation time, location, ...) kept.
pub fn verify_probes(a: &ProbeInfo, b: &ProbeInfo) -> Result<(), String> {
    verify_probes_mode(a, b, true)
}

/// Like [`verify_probes`], optionally relaxing chapter/tag checks when the user opted in to
/// converting containers or dropping incompatible streams.
pub fn verify_probes_mode(a: &ProbeInfo, b: &ProbeInfo, strict_metadata: bool) -> Result<(), String> {
    let tolerance = (a.duration * 0.005).max(0.5);
    if (a.duration - b.duration).abs() > tolerance {
        return Err(format!("duration changed: {:.3} s → {:.3} s", a.duration, b.duration));
    }
    for kind in [StreamKind::Video, StreamKind::Audio] {
        let (na, nb) = (a.count(kind), b.count(kind));
        if na != nb {
            return Err(format!("{kind:?} stream count changed: {na} → {nb}"));
        }
    }
    for (va, vb) in a.main_videos().zip(b.main_videos()) {
        let even = |x: u32| x - x % 2;
        let size_ok = (vb.width == va.width || vb.width == even(va.width))
            && (vb.height == va.height || vb.height == even(va.height));
        if !size_ok {
            return Err(format!("picture size changed: {}x{} → {}x{}", va.width, va.height, vb.width, vb.height));
        }
        if va.rotation.rem_euclid(360) != vb.rotation.rem_euclid(360) {
            return Err(format!("rotation changed: {} → {}", va.rotation, vb.rotation));
        }
    }
    if strict_metadata {
        if a.chapters != b.chapters {
            return Err(format!("chapter count changed: {} → {}", a.chapters, b.chapters));
        }
        let lower: Vec<String> = b.tags.keys().map(|k| k.to_ascii_lowercase()).collect();
        for (key, value) in &a.tags {
            if value.is_empty() {
                continue;
            }
            let k = key.to_ascii_lowercase();
            if !VOLATILE_TAGS.contains(&k.as_str()) && !lower.contains(&k) {
                return Err(format!("metadata '{key}' was lost"));
            }
        }
    }
    Ok(())
}

impl Shrinker for VideoShrinker {
    fn name(&self) -> &'static str {
        match self.config.preset {
            Preset::PlaysEverywhere | Preset::H264Fast | Preset::H264Slow => "video (hardware H.264)",
            Preset::HevcFast | Preset::HevcSlow => "video (hardware H.265 + Opus)",
            Preset::FastAv1(_) => "video (GPU AV1 + Opus)",
            Preset::Av1Fast => "video (AV1 Fast + Opus)",
            Preset::KeepQuality | Preset::SaveMore => "video (SVT-AV1 + Opus)",
        }
    }

    fn accepts(&self, path: &Path) -> bool {
        if self.config.allow_lossy_features {
            return Self::accepts_any_video(path);
        }
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| presets::container_for(Path::new(&format!("x.{e}")), self.config.preset).is_ok())
    }

    fn estimate_ratio(&self, path: &Path) -> f64 {
        if self.config.probe_for_estimate
            && let Ok(info) = self.probe(path)
        {
            if self.config.preset.is_h264() {
                if probe::check_basic(&info).is_err()
                    || info.video().is_some_and(|v| v.is_hdr() || probe::is_modern_codec(&v.codec))
                {
                    return 1.0;
                }
            } else if self.config.preset.is_hevc() {
                if probe::check_basic(&info).is_err()
                    || info.video().is_some_and(|v| v.is_hdr() || matches!(v.codec.as_str(), "hevc" | "av1"))
                {
                    return 1.0;
                }
            } else if probe::check_worth_it(&info).is_err() {
                return 1.0;
            }
            return presets::estimate_ratio_with(&info, self.config.preset, self.config.expert, self.config.tuning);
        }
        presets::fallback_ratio_with_expert("", self.config.preset, self.config.expert)
    }

    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let cb = |p: Progress| {
            if let Some(f) = &self.progress {
                f(input, p);
            }
        };
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Skip::Failed("cancelled".into()));
        }
        self.shrink_with(input, output, &cb, &self.cancel)
    }

    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        self.verify_files(original, candidate, self.config.full_decode_check)
    }
}

#[cfg(test)]
mod tests;
