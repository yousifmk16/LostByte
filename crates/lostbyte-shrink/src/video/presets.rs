//! The user-facing presets and the exact ffmpeg command line each one produces.
//! Pure functions of the probe result, so every decision here is unit-testable.

use std::ffi::OsString;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::auto::{Quality, Tuning, VideoKind, lowered_fps};
use super::probe::{ProbeInfo, StreamInfo, StreamKind, is_modern_codec};

/// What the user picked in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    /// SVT-AV1 at preset 4 + Opus. Visually close to the original (AV1 Slow).
    #[default]
    KeepQuality,
    /// SVT-AV1 CRF 35: noticeably smaller, some softening.
    SaveMore,
    /// H.264 through a hardware encoder (never libx264, which is GPL) for old players/TVs.
    PlaysEverywhere,
    /// AV1 through a GPU encoder (NVENC, Quick Sync or AMF) at constant quality + Opus:
    /// many times faster than SVT-AV1, files somewhat bigger than [`Preset::KeepQuality`].
    /// Pick the encoder with [`crate::video::VideoShrinker::hw_av1`] or
    /// [`crate::video::encoders_available`].
    FastAv1(HwAv1),
    /// AV1 Fast: GPU AV1 when available (and SDR), else fast SVT-AV1 (preset 8, CRF 30).
    Av1Fast,
    /// H.265 (HEVC) Fast through a hardware GPU encoder (never libx265, which is GPL).
    HevcFast,
    /// H.265 (HEVC) Slow (higher quality/compression) through a hardware GPU encoder.
    HevcSlow,
    /// H.264 Fast through a hardware GPU encoder.
    H264Fast,
    /// H.264 Slow (higher quality/compression) through a hardware GPU encoder.
    H264Slow,
}

/// Optional manual overrides unlocked by Settings -> Expert mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExpertVideo {
    /// Quality level (CRF/CQ): 18..=40 (lower = sharper, larger).
    pub crf: u32,
    /// Encoding speed preset: 1 (slowest/smallest) ..= 10 (fastest).
    pub speed: u32,
    /// Audio bitrate per stereo pair in kbps (e.g. 96, 128, 192).
    pub audio_kbps: u32,
}

impl Preset {
    pub fn label(self) -> &'static str {
        match self {
            Preset::KeepQuality => "AV1 · Slow",
            Preset::SaveMore => "Save more",
            Preset::PlaysEverywhere => "Plays everywhere",
            Preset::FastAv1(_) => "Fast (GPU AV1)",
            Preset::Av1Fast => "AV1 · Fast",
            Preset::HevcFast => "H.265 · Fast",
            Preset::HevcSlow => "H.265 · Slow",
            Preset::H264Fast => "H.264 · Fast",
            Preset::H264Slow => "H.264 · Slow",
        }
    }

    pub fn is_h264(self) -> bool {
        matches!(self, Preset::PlaysEverywhere | Preset::H264Fast | Preset::H264Slow)
    }

    pub fn is_hevc(self) -> bool {
        matches!(self, Preset::HevcFast | Preset::HevcSlow)
    }

    pub fn is_av1(self) -> bool {
        matches!(self, Preset::KeepQuality | Preset::SaveMore | Preset::FastAv1(_) | Preset::Av1Fast)
    }

    pub fn uses_aac(self) -> bool {
        self.is_h264()
    }

    pub fn default_crf(self) -> u32 {
        match self {
            Preset::KeepQuality => 33,
            Preset::SaveMore => 37,
            Preset::Av1Fast => 35,
            Preset::FastAv1(_) => 34,
            Preset::HevcFast => 26,
            Preset::HevcSlow => 23,
            Preset::H264Fast => 25,
            Preset::H264Slow => 22,
            Preset::PlaysEverywhere => 23,
        }
    }

    /// The GPU AV1 encoder of [`Preset::FastAv1`].
    pub fn hw_av1(self) -> Option<HwAv1> {
        match self {
            Preset::FastAv1(hw) => Some(hw),
            _ => None,
        }
    }

    fn av1_crf(self) -> Option<u32> {
        match self {
            Preset::KeepQuality => Some(33),
            Preset::SaveMore => Some(37),
            Preset::Av1Fast => Some(35),
            Preset::PlaysEverywhere
            | Preset::FastAv1(_)
            | Preset::HevcFast
            | Preset::HevcSlow
            | Preset::H264Fast
            | Preset::H264Slow => None,
        }
    }
}

/// SVT-AV1 speed preset (0 slowest .. 13 fastest).
pub const SVT_PRESET: u32 = 4;
/// Opus bitrate per stereo pair.
pub const OPUS_BPS_PER_PAIR: u64 = 96_000;
/// AAC bitrate per stereo pair for "Plays everywhere".
pub const AAC_BPS_PER_PAIR: u64 = 160_000;

// NVENC's `-b 0` alone still caps the bitrate far below what high qualities need, so its
// profiles give a `-maxrate`: 60M keeps H.264 and H.265 at levels common players take.

/// Hardware H.264 encoders, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwH264 {
    Nvenc,
    Qsv,
    Amf,
}

impl HwH264 {
    pub const ALL: [HwH264; 3] = [HwH264::Nvenc, HwH264::Qsv, HwH264::Amf];

    pub fn encoder(self) -> &'static str {
        match self {
            HwH264::Nvenc => "h264_nvenc",
            HwH264::Qsv => "h264_qsv",
            HwH264::Amf => "h264_amf",
        }
    }

    pub fn pix_fmt(self) -> &'static str {
        match self {
            HwH264::Qsv => "nv12",
            HwH264::Nvenc | HwH264::Amf => "yuv420p",
        }
    }

    /// Constant-quality settings roughly matching x264 CRF 23.
    pub fn quality_args(self) -> &'static [&'static str] {
        match self {
            HwH264::Nvenc => &["-preset", "p5", "-rc", "vbr", "-cq", "23", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            HwH264::Qsv => &["-preset", "slow", "-global_quality", "23"],
            HwH264::Amf => &["-quality", "quality", "-rc", "cqp", "-qp_i", "21", "-qp_p", "23", "-qp_b", "25"],
        }
    }

    /// Fast vs Slow hardware H.264 quality profiles.
    pub fn quality_args_for(self, fast: bool) -> &'static [&'static str] {
        match (self, fast) {
            (HwH264::Nvenc, true) => &["-preset", "p3", "-rc", "vbr", "-cq", "25", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (HwH264::Nvenc, false) => &["-preset", "p6", "-rc", "vbr", "-cq", "22", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (HwH264::Qsv, true) => &["-preset", "fast", "-global_quality", "25"],
            (HwH264::Qsv, false) => &["-preset", "slow", "-global_quality", "22"],
            (HwH264::Amf, true) => &["-quality", "speed", "-rc", "cqp", "-qp_i", "23", "-qp_p", "25", "-qp_b", "27"],
            (HwH264::Amf, false) => &["-quality", "quality", "-rc", "cqp", "-qp_i", "20", "-qp_p", "22", "-qp_b", "24"],
        }
    }
}

/// Hardware H.265 (HEVC) encoders, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwHevc {
    Nvenc,
    Qsv,
    Amf,
}

impl HwHevc {
    pub const ALL: [HwHevc; 3] = [HwHevc::Nvenc, HwHevc::Qsv, HwHevc::Amf];

    pub fn encoder(self) -> &'static str {
        match self {
            HwHevc::Nvenc => "hevc_nvenc",
            HwHevc::Qsv => "hevc_qsv",
            HwHevc::Amf => "hevc_amf",
        }
    }

    /// Input pixel format: 10-bit sources stay 10-bit (`p010le`).
    pub fn pix_fmt(self, ten_bit: bool) -> &'static str {
        match (self, ten_bit) {
            (_, true) => "p010le",
            (HwHevc::Qsv, false) => "nv12",
            (HwHevc::Nvenc | HwHevc::Amf, false) => "yuv420p",
        }
    }

    /// Fast vs Slow hardware HEVC constant-quality profiles.
    pub fn quality_args(self, fast: bool) -> &'static [&'static str] {
        match (self, fast) {
            (HwHevc::Nvenc, true) => &["-preset", "p3", "-rc", "vbr", "-cq", "26", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (HwHevc::Nvenc, false) => &["-preset", "p6", "-tune", "hq", "-rc", "vbr", "-cq", "23", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (HwHevc::Qsv, true) => &["-preset", "fast", "-global_quality", "26"],
            (HwHevc::Qsv, false) => &["-preset", "slow", "-global_quality", "23"],
            (HwHevc::Amf, true) => &["-quality", "speed", "-rc", "cqp", "-qp_i", "24", "-qp_p", "26", "-qp_b", "28"],
            (HwHevc::Amf, false) => &["-quality", "quality", "-rc", "cqp", "-qp_i", "21", "-qp_p", "23", "-qp_b", "25"],
        }
    }
}

/// Hardware AV1 encoders, in the order they are tried. Needs an RTX 40+ (NVENC), Arc / Core
/// Ultra (Quick Sync) or RX 7000+ (AMF) GPU; builds list them even without one, so detection
/// test-encodes ([`crate::video::encode::detect_hw_av1`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwAv1 {
    Nvenc,
    Qsv,
    Amf,
}

impl HwAv1 {
    pub const ALL: [HwAv1; 3] = [HwAv1::Nvenc, HwAv1::Qsv, HwAv1::Amf];

    pub fn encoder(self) -> &'static str {
        match self {
            HwAv1::Nvenc => "av1_nvenc",
            HwAv1::Qsv => "av1_qsv",
            HwAv1::Amf => "av1_amf",
        }
    }

    /// Input pixel format: 10-bit sources stay 10-bit (`p010le`). NVENC always gets 10-bit,
    /// which avoids banding and makes smaller files.
    pub fn pix_fmt(self, ten_bit: bool) -> &'static str {
        match (self, ten_bit) {
            (_, true) | (HwAv1::Nvenc, _) => "p010le",
            (HwAv1::Qsv, false) => "nv12",
            (HwAv1::Amf, false) => "yuv420p",
        }
    }

    /// Constant-quality settings tuned for strong size reduction while preserving quality:
    /// NVENC VBR with target quality 34 of 0..63, full-res multipass and spatial AQ, with
    /// `-tune uhq` where the driver has it (`uhq`), else lookahead;
    /// Quick Sync ICQ 28 of 1..51 (lower is better);
    /// AMF QVBR level 25 of 1..51 (higher is better; QVBR needs pre-analysis).
    pub fn quality_args(self, uhq: bool) -> &'static [&'static str] {
        match self {
            HwAv1::Nvenc if uhq => &[
                "-preset", "p7", "-tune", "uhq", "-rc", "vbr", "-cq", "34", "-b", "0",
                "-maxrate", "100M", "-bufsize", "200M", "-multipass", "fullres", "-spatial-aq", "1",
            ],
            HwAv1::Nvenc => &[
                "-preset", "p7", "-tune", "hq", "-rc", "vbr", "-cq", "34", "-b", "0",
                "-maxrate", "100M", "-bufsize", "200M", "-multipass", "fullres", "-spatial-aq", "1",
                "-temporal-aq", "1", "-rc-lookahead", "32", "-bf", "3", "-b_ref_mode", "middle",
            ],
            HwAv1::Qsv => &["-preset", "slower", "-global_quality", "28"],
            HwAv1::Amf => &[
                "-usage", "transcoding", "-quality", "quality", "-rc", "qvbr", "-qvbr_quality_level", "25",
                "-preanalysis", "1",
            ],
        }
    }
}

/// Output container (the ffmpeg muxer, given with `-f` because the temp name has no usable
/// extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Matroska,
    WebM,
}

impl Container {
    pub fn muxer(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Matroska => "matroska",
            Container::WebM => "webm",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Matroska => "mkv",
            Container::WebM => "webm",
        }
    }

    /// The container for an input of this extension. `.mov` maps to the MP4 muxer (same
    /// ISO-BMFF family; FFmpeg's QuickTime muxer refuses AV1), so the file keeps its name.
    /// `None` for containers that cannot hold AV1/Opus (AVI, WMV, FLV, MPEG-TS, ...).
    pub fn for_extension(ext: &str) -> Option<Container> {
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "mov" => Some(Container::Mp4),
            "mkv" => Some(Container::Matroska),
            "webm" => Some(Container::WebM),
            _ => None,
        }
    }

    /// The container for an input of this extension, falling back to MP4 for legacy containers
    /// (`.avi`, `.wmv`, `.flv`, `.ts`, etc.) or WebM with H.264/H.265 when the user opts in to
    /// changing the container extension. Returns `(container, changed_extension)`.
    pub fn for_extension_with_fallback(ext: &str, preset: Preset) -> (Container, bool) {
        let lower = ext.to_ascii_lowercase();
        match Container::for_extension(&lower) {
            Some(Container::WebM) if preset.is_h264() || preset.is_hevc() => (Container::Mp4, true),
            Some(c) => (c, false),
            None => (Container::Mp4, true),
        }
    }
}

/// What encoding a video with a given preset will lose, change, or gain little from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoTradeoff {
    /// Human-readable loss / conversion / compactness notes.
    pub losses: Vec<String>,
    /// True when the video is already AV1/modern or too low-bitrate for worthwhile shrinking.
    pub already_compact: bool,
    /// Replacement extension (without leading dot, e.g. `"mp4"`) when the container changes.
    pub target_ext: Option<&'static str>,
}

/// Analyzes a video file against `preset` and returns every feature/stream that would be lost,
/// changed, or already compact so the UI can disclose it and let the user opt in.
pub fn analyze_video(input: &Path, info: Option<&ProbeInfo>, preset: Preset) -> VideoTradeoff {
    let mut out = VideoTradeoff::default();
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
    let (container, changed) = Container::for_extension_with_fallback(ext, preset);
    if changed {
        let ext_label = if ext.is_empty() { "file".to_string() } else { format!(".{}", ext.to_ascii_lowercase()) };
        out.losses.push(format!("Changes {ext_label} → .{}", container.extension()));
        out.target_ext = Some(container.extension());
    }
    let Some(info) = info else { return out };
    let Some(v) = info.video() else {
        out.losses.push("No video stream".into());
        out.already_compact = true;
        return out;
    };
    if v.dolby_vision {
        out.losses.push("Loses Dolby Vision".into());
    }
    if v.is_hdr() {
        if preset.is_h264() {
            out.losses.push("Loses HDR (converts to 8-bit SDR)".into());
        } else if preset.is_hevc() || matches!(preset, Preset::FastAv1(_)) {
            out.losses.push("Loses HDR metadata".into());
        }
    }
    let mut has_data = false;
    let mut has_attachment = false;
    let mut bad_sub = false;
    let mut bad_cover = false;
    for s in &info.streams {
        match s.kind {
            StreamKind::Video if s.attached_pic && container == Container::WebM => bad_cover = true,
            StreamKind::Subtitle => {
                let ok = matches!(
                    (container, s.codec.as_str()),
                    (Container::Matroska, _)
                        | (Container::Mp4, "mov_text" | "dvd_subtitle" | "subrip" | "webvtt" | "text")
                        | (Container::WebM, "webvtt")
                );
                if !ok {
                    bad_sub = true;
                }
            }
            StreamKind::Attachment if container != Container::Matroska => has_attachment = true,
            StreamKind::Data | StreamKind::Other => has_data = true,
            _ => {}
        }
    }
    if has_data {
        out.losses.push("Drops timecode/GPS data".into());
    }
    if has_attachment {
        out.losses.push("Drops attachments".into());
    }
    if bad_sub {
        out.losses.push("Drops subtitles".into());
    }
    if bad_cover {
        out.losses.push("Drops cover art".into());
    }

    if v.codec == "av1" {
        out.already_compact = true;
        out.losses.push("Already AV1".into());
    } else if preset.is_h264() && is_modern_codec(&v.codec) {
        out.already_compact = true;
        let label = match v.codec.as_str() {
            "hevc" => "H.265",
            "vp9" => "VP9",
            "vvc" => "VVC",
            other => other,
        };
        out.losses.push(format!("Already {label} (more efficient than H.264)"));
    } else if preset.is_hevc() && matches!(v.codec.as_str(), "hevc" | "av1") {
        out.already_compact = true;
        let label = if v.codec == "hevc" { "H.265" } else { "AV1" };
        out.losses.push(format!("Already {label}"));
    } else if super::probe::compact_reason_for_av1(info).is_some() {
        out.already_compact = true;
        out.losses.push("Already compact".into());
    }
    out
}

/// Video file extensions this shrinker looks at.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "mts", "3gp",
];

/// Settings a plan is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanOptions {
    pub preset: Preset,
    /// Needed for H.264 presets (`PlaysEverywhere`, `H264Fast`, `H264Slow`).
    pub hw_h264: Option<HwH264>,
    /// Needed for H.265 presets (`HevcFast`, `HevcSlow`).
    pub hw_hevc: Option<HwHevc>,
    /// Optional GPU AV1 encoder used by `Av1Fast` (falls back to fast SVT-AV1 CPU if `None`).
    pub hw_av1: Option<HwAv1>,
    /// Optional manual Expert Mode overrides (CRF, speed preset, audio bitrate).
    pub expert: Option<ExpertVideo>,
    /// CRF/CQ to use instead of the preset's or the expert one.
    pub crf: Option<u32>,
    /// Bring high frame rates down (see [`lowered_fps`]).
    pub lower_fps: bool,
    /// NVENC AV1 takes `-tune uhq` on this machine.
    pub nv_uhq: bool,
    /// Drop data / timecode / telemetry streams (e.g. GoPro GPS) instead of skipping the file.
    pub drop_data_streams: bool,
    /// Allow encoding even when features/streams would be lost (Dolby Vision, HDR, incompatible
    /// subtitles, attachments, cover art in WebM, legacy container conversion, modern codecs).
    pub allow_lossy_features: bool,
    /// CPU threads FFmpeg may use (decode, filters, SVT-AV1 parallelism); 0 = no limit.
    pub threads: usize,
}

/// SVT-AV1 level of parallelism (`lp`, 1..=6 since SVT-AV1 3.0; higher = more threads and
/// more pictures in flight) for a thread budget. 0 = let the encoder decide.
pub fn svt_lp(threads: usize) -> u32 {
    match threads {
        0 => 0,
        1 => 1,
        2..=3 => 2,
        4..=5 => 3,
        6..=11 => 4,
        12..=23 => 5,
        _ => 6,
    }
}

/// The decided command line plus what it will produce.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodePlan {
    /// Arguments for ffmpeg (without the program name).
    pub args: Vec<OsString>,
    pub container: Container,
    pub video_encoder: &'static str,
    /// Replacement file extension (without leading dot, e.g. `"mp4"`) when container changed.
    pub target_extension: Option<&'static str>,
}

/// Picks the output container for `input`. WebM cannot hold H.264 or H.265.
pub fn container_for(input: &Path, preset: Preset) -> Result<Container, String> {
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
    let c = Container::for_extension(ext).ok_or_else(|| {
        format!(".{ext} cannot hold AV1 without renaming the file (container change not supported yet)")
    })?;
    if preset.is_h264() && c == Container::WebM {
        return Err("WebM cannot hold H.264".into());
    }
    if preset.is_hevc() && c == Container::WebM {
        return Err("WebM cannot hold H.265".into());
    }
    Ok(c)
}

fn audio_target_bps(s: &StreamInfo, per_pair: u64) -> u64 {
    let ch = u64::from(s.channels.max(1));
    if ch == 1 { per_pair / 2 } else { per_pair * ch / 2 }
}

/// How one input stream is carried into the output.
#[derive(Debug, Clone, PartialEq)]
enum StreamAction {
    EncodeVideo,
    Copy,
    EncodeAudio { encoder: &'static str, bps: u64 },
    /// Text subtitles that MP4 only takes as mov_text.
    ToMovText,
}

fn audio_ok_in(container: Container, codec: &str) -> bool {
    match container {
        Container::Mp4 => matches!(codec, "aac" | "mp3" | "opus" | "ac3" | "eac3" | "alac" | "flac"),
        Container::Matroska => true,
        Container::WebM => matches!(codec, "opus" | "vorbis"),
    }
}

fn stream_action(s: &StreamInfo, c: Container, opts: &PlanOptions) -> Result<Option<StreamAction>, String> {
    let h264 = opts.preset.uses_aac();
    Ok(Some(match s.kind {
        StreamKind::Video if s.attached_pic => {
            if c == Container::WebM {
                if opts.allow_lossy_features {
                    return Ok(None);
                }
                return Err("cover art cannot be kept in WebM".into());
            }
            StreamAction::Copy
        }
        StreamKind::Video => StreamAction::EncodeVideo,
        StreamKind::Audio => {
            let (preferred, encoder, default_per_pair) =
                if h264 { ("aac", "aac", AAC_BPS_PER_PAIR) } else { ("opus", "libopus", OPUS_BPS_PER_PAIR) };
            let per_pair = opts
                .expert
                .map(|ex| u64::from(ex.audio_kbps.clamp(64, 320)) * 1000)
                .unwrap_or(default_per_pair);
            let target = audio_target_bps(s, per_pair);
            let small_enough = s.bit_rate > 0 && s.bit_rate <= target;
            let lossy_compatible = matches!(s.codec.as_str(), "aac" | "mp3" | "opus" | "vorbis" | "ac3" | "eac3");
            if s.codec == preferred || (small_enough && lossy_compatible && audio_ok_in(c, &s.codec)) {
                StreamAction::Copy
            } else {
                StreamAction::EncodeAudio { encoder, bps: target }
            }
        }
        StreamKind::Subtitle => match (c, s.codec.as_str()) {
            (Container::Matroska, _) => StreamAction::Copy,
            (Container::Mp4, "mov_text" | "dvd_subtitle") => StreamAction::Copy,
            (Container::Mp4, "subrip" | "webvtt" | "text") => StreamAction::ToMovText,
            (Container::WebM, "webvtt") => StreamAction::Copy,
            (_, codec) => {
                if opts.allow_lossy_features {
                    return Ok(None);
                }
                return Err(format!("{codec} subtitles cannot be kept in {}", c.muxer()));
            }
        },
        StreamKind::Attachment if c == Container::Matroska => StreamAction::Copy,
        StreamKind::Data | StreamKind::Attachment | StreamKind::Other => {
            if opts.drop_data_streams || opts.allow_lossy_features {
                return Ok(None);
            }
            return Err(format!(
                "has a {} stream ({}) that cannot be carried over",
                match s.kind {
                    StreamKind::Attachment => "attachment",
                    _ => "data/timecode",
                },
                if s.codec.is_empty() { "unknown" } else { &s.codec }
            ));
        }
    }))
}

/// The GPU AV1 encoder `opts` picks for `main`, if it picks one.
fn gpu_av1(main: &StreamInfo, opts: &PlanOptions) -> Option<HwAv1> {
    match opts.preset {
        Preset::FastAv1(hw) => Some(hw),
        Preset::Av1Fast if !main.is_hdr() => opts.hw_av1,
        _ => None,
    }
}

/// The encoder for `main`, or why it is left alone.
fn encoder_for(main: &StreamInfo, opts: &PlanOptions) -> Result<&'static str, String> {
    Ok(match opts.preset {
        Preset::PlaysEverywhere | Preset::H264Fast | Preset::H264Slow => {
            if !opts.allow_lossy_features && is_modern_codec(&main.codec) {
                return Err(format!("{} is already more efficient than H.264", main.codec));
            }
            if !opts.allow_lossy_features && main.is_hdr() {
                return Err("HDR would be lost in 8-bit H.264".into());
            }
            opts.hw_h264.ok_or("no working hardware H.264 encoder (NVENC, Quick Sync or AMF) found")?.encoder()
        }
        Preset::HevcFast | Preset::HevcSlow => {
            if !opts.allow_lossy_features && matches!(main.codec.as_str(), "hevc" | "av1") {
                return Err(format!("{} is already as efficient as H.265", main.codec));
            }
            if !opts.allow_lossy_features && main.is_hdr() {
                return Err("HDR needs AV1 Slow (GPU H.265 would drop HDR metadata)".into());
            }
            opts.hw_hevc.ok_or("no working hardware H.265 encoder (NVENC, Quick Sync or AMF) found")?.encoder()
        }
        Preset::FastAv1(hw) => {
            // GPU encoders take no SVT-style HDR metadata parameters; keep HDR on SVT-AV1.
            if !opts.allow_lossy_features && main.is_hdr() {
                return Err("HDR needs the Keep quality preset (GPU AV1 would drop the HDR metadata)".into());
            }
            hw.encoder()
        }
        Preset::Av1Fast => gpu_av1(main, opts).map_or("libsvtav1", HwAv1::encoder),
        Preset::KeepQuality | Preset::SaveMore => "libsvtav1",
    })
}

/// Builds the full ffmpeg command line for `input` → `output`.
/// `Err` means "skip this file" with a human-readable reason.
pub fn build_plan(input: &Path, output: &Path, info: &ProbeInfo, opts: &PlanOptions) -> Result<EncodePlan, String> {
    let (container, changed) = if opts.allow_lossy_features {
        let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
        Container::for_extension_with_fallback(ext, opts.preset)
    } else {
        (container_for(input, opts.preset)?, false)
    };
    let target_extension = changed.then(|| container.extension());
    let main = info.video().ok_or("no video stream")?;

    let video_encoder = encoder_for(main, opts)?;

    let mut a: Vec<OsString> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(OsString::from));
    // -noautorotate keeps frames as stored and carries the display matrix over unchanged.
    push(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-noautorotate"]);
    if opts.threads > 0 {
        // Before -i: the decoder's threads; -filter_threads caps the filter graph.
        let n = opts.threads.to_string();
        a.extend(["-threads", n.as_str(), "-filter_threads", n.as_str()].map(OsString::from));
    }
    a.push("-i".into());
    a.push(crate::path_arg(input));

    let mut per_stream: Vec<OsString> = Vec::new();
    let mut out_idx = 0usize;
    for s in &info.streams {
        let Some(action) = stream_action(s, container, opts)? else { continue };
        a.push("-map".into());
        a.push(format!("0:{}", s.index).into());
        let spec = format!("-c:{out_idx}");
        match action {
            StreamAction::Copy => per_stream.extend([spec.into(), "copy".into()]),
            StreamAction::ToMovText => per_stream.extend([spec.into(), "mov_text".into()]),
            StreamAction::EncodeAudio { encoder, bps } => {
                per_stream.extend([spec.into(), encoder.into(), format!("-b:{out_idx}").into(), bps.to_string().into()]);
            }
            StreamAction::EncodeVideo => {
                per_stream.extend([spec.into(), video_encoder.into()]);
                per_stream.extend(video_args(s, out_idx, opts));
            }
        }
        out_idx += 1;
    }
    a.extend(per_stream);
    let mut push = |items: &[&str]| a.extend(items.iter().map(OsString::from));
    push(&["-map_metadata", "0", "-map_chapters", "0", "-max_muxing_queue_size", "4096"]);
    if container == Container::Mp4 {
        // Without this the MP4 muxer silently drops custom keys such as
        // com.apple.quicktime.location.ISO6709 or com.android.version.
        push(&["-movflags", "+use_metadata_tags"]);
    }
    push(&["-f", container.muxer()]);
    a.push(crate::path_arg(output));

    Ok(EncodePlan { args: a, container, video_encoder, target_extension })
}

/// Whether `info` can be encoded in resumable segments with `opts`: SVT-AV1 (the slow
/// encoder; GPU and H.264/H.265 presets are fast enough to redo) and exactly one main video stream.
pub fn segmentable(info: &ProbeInfo, opts: &PlanOptions) -> bool {
    let Some(main) = info.video() else { return false };
    // Lowering the frame rate changes the frame count the segments are checked by.
    encoder_for(main, opts) == Ok("libsvtav1") && info.main_videos().count() == 1 && !(opts.lower_fps && lowered_fps(main.fps).is_some())
}

/// Broad codec family used to keep segmented encodes compatible across LostByte updates.
pub fn preset_family(preset: Preset) -> &'static str {
    match preset {
        Preset::KeepQuality | Preset::SaveMore | Preset::Av1Fast | Preset::FastAv1(_) => "av1",
        Preset::HevcFast | Preset::HevcSlow => "hevc",
        Preset::PlaysEverywhere | Preset::H264Fast | Preset::H264Slow => "h264",
    }
}

/// Thread-neutral video encoder arguments (`-c:0 ...` through color tags) for a segmented encode.
/// Saved in `segments.json` so a newer LostByte version can finish remaining segments with the
/// exact encoder settings the earlier segments used.
pub fn segment_encoder_args(info: &ProbeInfo, opts: &PlanOptions) -> Result<Vec<String>, String> {
    let main = info.main_videos().next().ok_or("no video stream")?;
    let neutral = PlanOptions { threads: 0, ..*opts };
    let mut enc = vec!["-c:0".to_string(), encoder_for(main, opts)?.to_string()];
    enc.extend(video_args(main, 0, &neutral).into_iter().map(|s| s.to_string_lossy().into_owned()));
    Ok(enc)
}

/// Builds segment ffmpeg arguments using a previously saved thread-neutral `encoder_args` list,
/// injecting the live `threads` cap (including `:lp=<level>` for SVT-AV1 when present).
pub fn segment_args_with_encoder(
    input: &Path,
    output: &Path,
    info: &ProbeInfo,
    threads: usize,
    start: Option<f64>,
    frames: u64,
    encoder_args: &[String],
) -> Result<Vec<OsString>, String> {
    let main = info.main_videos().next().ok_or("no video stream")?;
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-noautorotate"]
        .map(OsString::from)
        .to_vec();
    if threads > 0 {
        let n = threads.to_string();
        a.extend(["-threads", n.as_str(), "-filter_threads", n.as_str()].map(OsString::from));
    }
    if let Some(ss) = start {
        a.extend(["-ss".into(), format!("{:.6}", ss.max(0.0)).into()]);
    }
    a.push("-i".into());
    a.push(crate::path_arg(input));
    a.extend(["-map".into(), format!("0:{}", main.index).into(), "-frames:0".into(), frames.to_string().into()]);
    a.extend(["-fps_mode:0", "passthrough"].map(OsString::from));
    let mut i = 0;
    while i < encoder_args.len() {
        let arg = &encoder_args[i];
        a.push(arg.into());
        if arg == "-svtav1-params:0" && threads > 0 && i + 1 < encoder_args.len() {
            let val = &encoder_args[i + 1];
            let has_lp = val.split(':').any(|kv| kv.starts_with("lp="));
            if has_lp {
                let updated: Vec<String> = val
                    .split(':')
                    .map(|kv| if kv.starts_with("lp=") { format!("lp={}", svt_lp(threads)) } else { kv.to_string() })
                    .collect();
                a.push(updated.join(":").into());
            } else if val.is_empty() {
                a.push(format!("lp={}", svt_lp(threads)).into());
            } else {
                a.push(format!("{val}:lp={}", svt_lp(threads)).into());
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    a.extend(["-map_metadata", "-1", "-map_chapters", "-1", "-an", "-sn", "-dn", "-f", "mp4"].map(OsString::from));
    a.push(crate::path_arg(output));
    Ok(a)
}

/// One segment of the main video: `frames` frames from `start` seconds into the file (`None`:
/// from the beginning), video only, as MP4. Timestamps are kept as the source has them
/// (`-fps_mode passthrough`), so the joined segments line up frame for frame.
pub fn segment_args(input: &Path, output: &Path, info: &ProbeInfo, opts: &PlanOptions, start: Option<f64>, frames: u64) -> Result<Vec<OsString>, String> {
    segment_args_with_encoder(input, output, info, opts.threads, start, frames, &segment_encoder_args(info, opts)?)
}

/// Joins encoded segments (the concat list `list`) with every other stream of `input`, as
/// [`build_plan`] would carry them: video copied from the segments, audio encoded in one
/// pass from the original (so no seams in the sound), tags, chapters and stream metadata
/// from the original. `offset` delays the video when it started after the file's start.
pub fn join_args(list: &Path, input: &Path, output: &Path, info: &ProbeInfo, opts: &PlanOptions, offset: f64) -> Result<EncodePlan, String> {
    let (container, changed) = if opts.allow_lossy_features {
        let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
        Container::for_extension_with_fallback(ext, opts.preset)
    } else {
        (container_for(input, opts.preset)?, false)
    };
    let target_extension = changed.then(|| container.extension());
    let main = info.main_videos().next().ok_or("no video stream")?.index;
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-noautorotate"]
        .map(OsString::from)
        .to_vec();
    if offset > 0.0005 {
        a.extend(["-itsoffset".into(), format!("{offset:.6}").into()]);
    }
    a.extend(["-f", "concat", "-safe", "0", "-i"].map(OsString::from));
    a.push(crate::path_arg(list));
    a.push("-noautorotate".into());
    a.push("-i".into());
    a.push(crate::path_arg(input));

    let mut per_stream: Vec<OsString> = Vec::new();
    let mut out_idx = 0usize;
    for s in &info.streams {
        if s.index == main {
            a.extend(["-map", "0:0"].map(OsString::from));
            per_stream.extend([format!("-c:{out_idx}").into(), "copy".into(), format!("-map_metadata:s:{out_idx}").into(), format!("1:s:{}", s.index).into()]);
            out_idx += 1;
            continue;
        }
        let action = match stream_action(s, container, opts)? {
            Some(StreamAction::EncodeVideo) => return Err("more than one video stream to encode".into()),
            Some(action) => action,
            None => continue,
        };
        a.push("-map".into());
        a.push(format!("1:{}", s.index).into());
        let spec = format!("-c:{out_idx}");
        match action {
            StreamAction::Copy => per_stream.extend([spec.into(), "copy".into()]),
            StreamAction::ToMovText => per_stream.extend([spec.into(), "mov_text".into()]),
            StreamAction::EncodeAudio { encoder, bps } => {
                per_stream.extend([spec.into(), encoder.into(), format!("-b:{out_idx}").into(), bps.to_string().into()]);
            }
            StreamAction::EncodeVideo => unreachable!(),
        }
        out_idx += 1;
    }
    a.extend(per_stream);
    a.extend(["-map_metadata", "1", "-map_chapters", "1", "-max_muxing_queue_size", "4096"].map(OsString::from));
    if container == Container::Mp4 {
        a.extend(["-movflags", "+use_metadata_tags"].map(OsString::from));
    }
    a.extend(["-f", container.muxer()].map(OsString::from));
    a.push(crate::path_arg(output));
    Ok(EncodePlan { args: a, container, video_encoder: "libsvtav1", target_extension })
}

fn nvenc_preset_for_speed(speed: u32) -> &'static str {
    match speed.clamp(1, 10) {
        1..=2 => "p7",
        3..=4 => "p6",
        5..=6 => "p5",
        7..=8 => "p4",
        9 => "p3",
        _ => "p1",
    }
}

fn qsv_preset_for_speed(speed: u32) -> &'static str {
    match speed.clamp(1, 10) {
        1..=2 => "veryslow",
        3..=4 => "slow",
        5..=6 => "medium",
        7..=8 => "fast",
        _ => "veryfast",
    }
}

fn amf_quality_for_speed(speed: u32) -> &'static str {
    match speed.clamp(1, 10) {
        1..=3 => "quality",
        4..=7 => "balanced",
        _ => "speed",
    }
}

fn expert_hw_args_nvenc(ex: ExpertVideo, idx: usize, maxrate: &str) -> Vec<String> {
    let cq = ex.crf.clamp(18, 40).to_string();
    let preset = nvenc_preset_for_speed(ex.speed);
    vec![
        format!("-preset:{idx}"), preset.into(),
        format!("-rc:{idx}"), "vbr".into(),
        format!("-cq:{idx}"), cq,
        format!("-b:{idx}"), "0".into(),
        format!("-maxrate:{idx}"), maxrate.into(),
    ]
}

fn expert_hw_args_qsv(ex: ExpertVideo, idx: usize) -> Vec<String> {
    let q = ex.crf.clamp(18, 40).to_string();
    let preset = qsv_preset_for_speed(ex.speed);
    vec![
        format!("-preset:{idx}"), preset.into(),
        format!("-global_quality:{idx}"), q,
    ]
}

fn expert_hw_args_amf(ex: ExpertVideo, idx: usize) -> Vec<String> {
    let qp_p = ex.crf.clamp(18, 40);
    let qp_i = qp_p.saturating_sub(2);
    let qp_b = (qp_p + 2).min(51);
    let q = amf_quality_for_speed(ex.speed);
    vec![
        format!("-quality:{idx}"), q.into(),
        format!("-rc:{idx}"), "cqp".into(),
        format!("-qp_i:{idx}"), qp_i.to_string(),
        format!("-qp_p:{idx}"), qp_p.to_string(),
        format!("-qp_b:{idx}"), qp_b.to_string(),
    ]
}

fn video_args(s: &StreamInfo, idx: usize, opts: &PlanOptions) -> Vec<OsString> {
    let mut v: Vec<String> = Vec::new();
    let odd = !s.width.is_multiple_of(2) || !s.height.is_multiple_of(2);
    // 4:2:0 needs even dimensions; drop the odd last row/column.
    let crop = odd.then(|| "crop=trunc(iw/2)*2:trunc(ih/2)*2".to_string());
    let fps = lowered_fps(s.fps).filter(|_| opts.lower_fps).map(|f| format!("fps={f:.6}"));
    let filters: Vec<String> = crop.into_iter().chain(fps).collect();
    if !filters.is_empty() {
        v.extend([format!("-filter:{idx}"), filters.join(",")]);
    }
    if let Some(hw) = gpu_av1(s, opts) {
        let ten_bit = s.bit_depth >= 10;
        v.extend([format!("-pix_fmt:{idx}"), hw.pix_fmt(ten_bit).into()]);
        if let Some(ex) = opts.expert {
            match hw {
                HwAv1::Nvenc => v.extend(expert_hw_args_nvenc(ex, idx, "100M")),
                HwAv1::Qsv => v.extend(expert_hw_args_qsv(ex, idx)),
                HwAv1::Amf => v.extend(expert_hw_args_amf(ex, idx)),
            }
        } else {
            v.extend(per_stream(hw.quality_args(opts.nv_uhq), idx));
        }
    } else if opts.preset.is_hevc() {
        if let Some(hw) = opts.hw_hevc {
            let ten_bit = s.bit_depth >= 10;
            v.extend([format!("-pix_fmt:{idx}"), hw.pix_fmt(ten_bit).into()]);
            if let Some(ex) = opts.expert {
                match hw {
                    HwHevc::Nvenc => v.extend(expert_hw_args_nvenc(ex, idx, "60M")),
                    HwHevc::Qsv => v.extend(expert_hw_args_qsv(ex, idx)),
                    HwHevc::Amf => v.extend(expert_hw_args_amf(ex, idx)),
                }
            } else {
                v.extend(per_stream(hw.quality_args(opts.preset == Preset::HevcFast), idx));
            }
        }
    } else if opts.preset.is_h264() {
        if let Some(hw) = opts.hw_h264 {
            v.extend([format!("-pix_fmt:{idx}"), hw.pix_fmt().into()]);
            if let Some(ex) = opts.expert {
                match hw {
                    HwH264::Nvenc => v.extend(expert_hw_args_nvenc(ex, idx, "60M")),
                    HwH264::Qsv => v.extend(expert_hw_args_qsv(ex, idx)),
                    HwH264::Amf => v.extend(expert_hw_args_amf(ex, idx)),
                }
            } else if opts.preset == Preset::PlaysEverywhere {
                v.extend(per_stream(hw.quality_args(), idx));
            } else {
                v.extend(per_stream(hw.quality_args_for(opts.preset == Preset::H264Fast), idx));
            }
        }
    } else if let Some(default_crf) = opts.preset.av1_crf() {
        let crf = opts.crf.or(opts.expert.map(|ex| ex.crf.clamp(18, 40))).unwrap_or(default_crf);
        let svt_preset = opts
            .expert
            .map(|ex| ex.speed.clamp(1, 10))
            .unwrap_or(if opts.preset == Preset::Av1Fast { 8 } else { SVT_PRESET });
        v.extend([
            format!("-pix_fmt:{idx}"),
            "yuv420p10le".into(),
            format!("-crf:{idx}"),
            crf.to_string(),
            format!("-preset:{idx}"),
            svt_preset.to_string(),
        ]);
        let mut svt: Vec<String> = vec![
            "tune=1".into(),
            "enable-variance-boost=1".into(),
            "keyint=10s".into(),
        ];
        if opts.threads > 0 {
            svt.push(format!("lp={}", svt_lp(opts.threads)));
        }
        if s.is_hdr() {
            if let Some(md) = &s.mastering_display {
                svt.push(format!("mastering-display={md}"));
            }
            if let Some((cll, fall)) = s.content_light {
                svt.push(format!("content-light={cll},{fall}"));
            }
        }
        if !svt.is_empty() {
            v.extend([format!("-svtav1-params:{idx}"), svt.join(":")]);
        }
    }
    if let Some(q) = opts.crf {
        for (name, value) in [
            ("-cq", q),
            ("-global_quality", q),
            ("-qp_i", q.saturating_sub(2)),
            ("-qp_p", q),
            ("-qp_b", q + 2),
            ("-qvbr_quality_level", AMF_AV1_SCALE.saturating_sub(q).max(1)),
        ] {
            if let Some(i) = v.iter().position(|a| *a == format!("{name}:{idx}")) {
                v[i + 1] = value.to_string();
            }
        }
    }
    // Carry colour description explicitly (encoders do not always pick it up from frames).
    for (opt, val) in [
        ("-color_primaries", &s.color_primaries),
        ("-color_trc", &s.color_transfer),
        ("-colorspace", &s.color_space),
    ] {
        if !val.is_empty() && val != "unknown" && val != "reserved" {
            v.extend([format!("{opt}:{idx}"), val.clone()]);
        }
    }
    v.into_iter().map(OsString::from).collect()
}

/// Adds the per-stream specifier `:idx` to every option name.
fn per_stream(args: &[&str], idx: usize) -> impl Iterator<Item = String> {
    args.iter().map(move |x| if x.starts_with('-') { format!("{x}:{idx}") } else { (*x).to_string() })
}

// ---- size estimate ----------------------------------------------------------------------

/// CRF/CQ values worth trying for `main`; `None` for encoders without a quality search.
pub fn quality_range(opts: &PlanOptions, main: &StreamInfo) -> Option<(u32, u32)> {
    match encoder_for(main, opts).ok()? {
        "libsvtav1" => Some((18, 55)),
        "av1_nvenc" => Some((15, 50)),
        "hevc_nvenc" | "h264_nvenc" => Some((16, 38)),
        _ => None,
    }
}

/// Typical near-lossless result for a kind of video, measured on samples at the target of
/// [`super::auto::find_quality`]:
/// (SVT-AV1 CRF, NVENC AV1 CQ, SVT-AV1 bits/pixel/frame at 1080p).
fn typical(kind: VideoKind) -> (u32, u32, f64) {
    match kind {
        VideoKind::Phone => (40, 35, 0.12),
        VideoKind::Screen => (52, 44, 0.011),
        VideoKind::Game => (40, 34, 0.11),
        VideoKind::Film => (40, 38, 0.033),
        VideoKind::Animation => (37, 30, 0.146),
        VideoKind::Hdr => (33, 33, 0.039),
        VideoKind::Other => (43, 38, 0.049),
    }
}

/// AMD's AV1 quality level is this minus the CRF-like number: 1..51, higher is better.
const AMF_AV1_SCALE: u32 = 52;

/// How much further the quality number goes for [`Quality::Smaller`].
const SMALLER_STEP: u32 = 6;

/// The CRF/CQ to try first, and to use when samples cannot be scored.
pub fn start_quality(opts: &PlanOptions, main: &StreamInfo, tuning: Tuning) -> u32 {
    let (svt, nvenc, _) = typical(tuning.kind);
    let near = match encoder_for(main, opts) {
        Ok("av1_nvenc") => nvenc,
        Ok("libsvtav1") | Err(_) => svt,
        // As in their `quality_args`; not measured per kind.
        Ok("av1_qsv") => 28,
        Ok("av1_amf") => AMF_AV1_SCALE - 25,
        Ok(_) => opts.preset.default_crf(),
    };
    near + if tuning.quality == Quality::Smaller { SMALLER_STEP } else { 0 }
}

/// Typical bits/pixel/frame a video lands at for 1080p content.
fn target_bpp(preset: Preset, expert: Option<ExpertVideo>, tuning: Tuning) -> f64 {
    let (crf, _, bpp) = typical(tuning.kind);
    // Against SVT-AV1 at preset 4, at the same quality.
    let codec = match preset {
        Preset::KeepQuality => 1.0,
        Preset::SaveMore => 0.7,
        Preset::FastAv1(_) | Preset::Av1Fast => 1.25,
        Preset::HevcSlow => 1.6,
        Preset::HevcFast => 1.8,
        Preset::H264Slow => 2.2,
        Preset::H264Fast | Preset::PlaysEverywhere => 2.5,
    };
    let steps = match (tuning.quality, expert) {
        (Quality::Smaller, _) => -f64::from(SMALLER_STEP),
        (Quality::Fixed(q), _) | (Quality::NearLossless, Some(ExpertVideo { crf: q, .. })) => {
            f64::from(if preset.av1_crf().is_some() { crf } else { preset.default_crf() }) - f64::from(q)
        }
        (Quality::NearLossless, None) => 0.0,
    };
    bpp * codec * 2.0_f64.powf(steps / 8.0).clamp(0.25, 6.0)
}

/// Expected output size as a fraction of the input, from the probe. Smaller frames need more
/// bits per pixel, so the target is scaled by (1080p area / area)^0.25.
pub fn estimate_ratio_for(info: &ProbeInfo, preset: Preset) -> f64 {
    estimate_ratio_with(info, preset, None, Tuning::default())
}

/// Like [`estimate_ratio_for`], for the chosen tuning and Expert Mode overrides.
pub fn estimate_ratio_with(info: &ProbeInfo, preset: Preset, expert: Option<ExpertVideo>, tuning: Tuning) -> f64 {
    let Some(v) = info.video() else { return 1.0 };
    let total = info.total_bit_rate() as f64;
    let src_video = info.video_bit_rate() as f64;
    if total <= 0.0 || src_video <= 0.0 || v.fps <= 0.0 {
        return fallback_ratio_with_expert(&v.codec, preset, expert);
    }
    let area = f64::from(v.width.max(1)) * f64::from(v.height.max(1));
    let scale = (1920.0 * 1080.0 / area).powf(0.25).clamp(0.5, 3.0);
    let videos = info.main_videos().count() as f64;
    // Frames close together in time cost less each.
    let fps = lowered_fps(v.fps).filter(|_| tuning.lower_fps).unwrap_or(v.fps);
    let rate = 30.0 * (fps / 30.0).powf(0.7);
    let new_video = (target_bpp(preset, expert, tuning) * scale * area * rate).min(src_video) * videos;
    let default_per_pair = if preset.uses_aac() { AAC_BPS_PER_PAIR } else { OPUS_BPS_PER_PAIR };
    let per_pair = expert
        .map(|ex| u64::from(ex.audio_kbps.clamp(64, 320)) * 1000)
        .unwrap_or(default_per_pair);
    let (mut old_audio, mut new_audio) = (0.0, 0.0);
    for s in info.audios() {
        let old = ProbeInfo::audio_bit_rate(s) as f64;
        old_audio += old;
        new_audio += old.min(audio_target_bps(s, per_pair) as f64);
    }
    let other = (total - src_video * videos - old_audio).max(0.0);
    ((new_video + new_audio + other) / total).clamp(0.05, 1.0)
}

/// Ratio when nothing is known but the codec (or not even that).
pub fn fallback_ratio(codec: &str, preset: Preset) -> f64 {
    fallback_ratio_with_expert(codec, preset, None)
}

/// Like [`fallback_ratio`], accounting for Expert Mode CRF overrides.
pub fn fallback_ratio_with_expert(codec: &str, preset: Preset, expert: Option<ExpertVideo>) -> f64 {
    let base: f64 = match codec {
        "av1" => 1.0,
        "hevc" | "vp9" => 0.75,
        "h264" => 0.45,
        "" => 0.5,
        _ => 0.3, // mpeg2, mpeg4/xvid, wmv, mjpeg, prores, dv ...
    };
    let preset_ratio = match preset {
        Preset::KeepQuality => base,
        Preset::SaveMore => base * 0.7,
        Preset::PlaysEverywhere => (base * 1.6).min(1.0),
        Preset::FastAv1(_) | Preset::Av1Fast => (base * 1.2).min(1.0),
        Preset::HevcSlow => (base * 1.25).min(1.0),
        Preset::HevcFast => (base * 1.4).min(1.0),
        Preset::H264Slow => (base * 1.5).min(1.0),
        Preset::H264Fast => (base * 1.75).min(1.0),
    };
    match expert {
        Some(ex) if preset_ratio < 1.0 => {
            let delta = f64::from(preset.default_crf()) - f64::from(ex.crf.clamp(18, 40));
            (preset_ratio * 2.0_f64.powf(delta / 6.0).clamp(0.45, 2.0)).clamp(0.05, 1.0)
        }
        _ => preset_ratio,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::probe::parse_probe_json;
    use std::path::PathBuf;

    const PHONE_JSON: &str = include_str!("fixtures/phone_h264.json");
    const MKV_JSON: &str = include_str!("fixtures/mkv_hevc_hdr.json");

    fn args_str(p: &EncodePlan) -> String {
        p.args.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    }

    fn opts(preset: Preset) -> PlanOptions {
        PlanOptions {
            preset,
            hw_h264: Some(HwH264::Nvenc),
            hw_hevc: Some(HwHevc::Nvenc),
            hw_av1: None,
            expert: None,
            crf: None,
            lower_fps: false,
            nv_uhq: true,
            drop_data_streams: false,
            allow_lossy_features: false,
            threads: 0,
        }
    }

    #[test]
    fn the_quality_choice_reaches_intel_and_amd_encoders() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let main = info.video().unwrap();
        let smaller = Tuning { quality: Quality::Smaller, ..Tuning::default() };
        let hevc = |hw| PlanOptions { hw_hevc: Some(hw), ..opts(Preset::HevcSlow) };
        let av1 = |hw| opts(Preset::FastAv1(hw));
        // (encoder, unchanged, "Smaller", "Manual" at 30); AMD's AV1 level counts the other way.
        for (o, near, small, manual) in [
            (hevc(HwHevc::Qsv), "-global_quality:0 23", "-global_quality:0 29", "-global_quality:0 30"),
            (hevc(HwHevc::Amf), "-qp_i:0 21 -qp_p:0 23 -qp_b:0 25", "-qp_i:0 27 -qp_p:0 29 -qp_b:0 31", "-qp_i:0 28 -qp_p:0 30 -qp_b:0 32"),
            (av1(HwAv1::Qsv), "-global_quality:0 28", "-global_quality:0 34", "-global_quality:0 30"),
            (av1(HwAv1::Amf), "-qvbr_quality_level:0 25", "-qvbr_quality_level:0 19", "-qvbr_quality_level:0 22"),
        ] {
            for (crf, want) in [
                (None, near),
                (Some(start_quality(&o, main, Tuning::default())), near),
                (Some(start_quality(&o, main, smaller)), small),
                (Some(30), manual),
            ] {
                let s = args_str(&build_plan(Path::new("a.mp4"), Path::new("o"), &info, &PlanOptions { crf, ..o }).unwrap());
                assert!(s.contains(want), "{crf:?} {want}: {s}");
            }
        }
    }

    #[test]
    fn thread_limit_reaches_the_ffmpeg_arguments() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let o = PlanOptions { threads: 4, ..opts(Preset::KeepQuality) };
        let p = build_plan(&PathBuf::from("a.mp4"), &PathBuf::from("a.tmp"), &info, &o).unwrap();
        let s = args_str(&p);
        let input = format!("-i {}", crate::path_arg(Path::new("a.mp4")).to_string_lossy());
        let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle} missing in {s}"));
        assert!(at("-threads 4 -filter_threads 4") < at(&input), "{s}");
        assert!(s.contains("-svtav1-params:0 tune=1:enable-variance-boost=1:keyint=10s:lp=3"), "{s}");
        // No limit: nothing added.
        let p = build_plan(&PathBuf::from("a.mp4"), &PathBuf::from("a.tmp"), &info, &opts(Preset::KeepQuality)).unwrap();
        let s = args_str(&p);
        assert!(s.contains("-svtav1-params:0 tune=1:enable-variance-boost=1:keyint=10s"), "{s}");
        assert!(!s.contains("-threads") && !s.contains("lp="), "{s}");
        assert_eq!(svt_lp(0), 0);
        assert_eq!(svt_lp(1), 1);
        assert_eq!(svt_lp(8), 4);
        assert_eq!(svt_lp(64), 6);
    }

    #[test]
    fn keep_quality_phone_mp4() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let p = build_plan(&PathBuf::from("a.mp4"), &PathBuf::from("a.mp4.lostbyte-tmp"), &info, &opts(Preset::KeepQuality)).unwrap();
        let s = args_str(&p);
        assert_eq!(p.container, Container::Mp4);
        assert!(s.contains(&format!("-noautorotate -i {}", crate::path_arg(Path::new("a.mp4")).to_string_lossy())), "{s}");
        assert!(s.contains("-map 0:0 -map 0:1"), "{s}");
        assert!(s.contains("-c:0 libsvtav1 -pix_fmt:0 yuv420p10le -crf:0 33 -preset:0 4 -svtav1-params:0 tune=1:enable-variance-boost=1:keyint=10s"), "{s}");
        assert!(s.contains("-c:1 libopus -b:1 96000"), "{s}");
        assert!(s.contains("-map_metadata 0 -map_chapters 0"), "{s}");
        assert!(s.contains("-color_primaries:0 bt709"), "{s}");
        assert!(s.ends_with(&format!("-movflags +use_metadata_tags -f mp4 {}", crate::path_arg(Path::new("a.mp4.lostbyte-tmp")).to_string_lossy())), "{s}");
        assert!(!s.contains("libx264"));
    }

    #[test]
    fn save_more_uses_crf_37() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let p = build_plan(Path::new("a.MOV"), Path::new("o"), &info, &opts(Preset::SaveMore)).unwrap();
        assert!(args_str(&p).contains("-crf:0 37"));
        assert_eq!(p.container, Container::Mp4);
    }

    #[test]
    fn plays_everywhere_uses_hardware_and_aac() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        for hw in HwH264::ALL {
            let o = PlanOptions { hw_h264: Some(hw), ..opts(Preset::PlaysEverywhere) };
            let s = args_str(&build_plan(Path::new("a.mp4"), Path::new("o"), &info, &o).unwrap());
            assert!(s.contains(&format!("-c:0 {}", hw.encoder())), "{s}");
            // 192k AAC is already the target codec, so it is copied.
            assert!(s.contains("-c:1 copy"), "{s}");
            assert!(!s.contains("libx264"), "{s}");
        }
        let none = PlanOptions { hw_h264: None, ..opts(Preset::PlaysEverywhere) };
        assert!(build_plan(Path::new("a.mp4"), Path::new("o"), &info, &none).is_err());
        let mut opus = info.clone();
        opus.streams[1].codec = "opus".into();
        let o = PlanOptions { hw_h264: Some(HwH264::Qsv), ..opts(Preset::PlaysEverywhere) };
        let s = args_str(&build_plan(Path::new("a.mp4"), Path::new("o"), &opus, &o).unwrap());
        assert!(s.contains("-c:1 aac -b:1 160000"), "{s}");
        assert!(s.contains("-pix_fmt:0 nv12"), "{s}");
    }

    #[test]
    fn mkv_hdr_keeps_everything() {
        let info = parse_probe_json(MKV_JSON).unwrap();
        let p = build_plan(Path::new("film.mkv"), Path::new("o"), &info, &opts(Preset::KeepQuality)).unwrap();
        let s = args_str(&p);
        assert_eq!(p.container, Container::Matroska);
        assert!(s.contains("-pix_fmt:0 yuv420p10le"), "{s}");
        assert!(s.contains("mastering-display=G(0.2650,0.6900)B(0.1500,0.0600)R(0.6800,0.3200)WP(0.3127,0.3290)L(1000.0000,0.0050)"), "{s}");
        assert!(s.contains("content-light=1000,400"), "{s}");
        assert!(s.contains("-color_trc:0 smpte2084"), "{s}");
        // Opus audio is copied, 5.1 AC-3 becomes Opus at 288k (3 stereo pairs * 96k), subtitles + font copied.
        assert!(s.contains("-c:1 copy"), "{s}");
        assert!(s.contains("-c:2 libopus -b:2 288000"), "{s}");
        assert!(s.contains("-c:3 copy -c:4 copy"), "{s}");
        // HDR can't go to H.264.
        assert!(build_plan(Path::new("film.mkv"), Path::new("o"), &info, &opts(Preset::PlaysEverywhere)).is_err());
    }

    #[test]
    fn unsupported_containers_and_streams() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        assert!(build_plan(Path::new("a.avi"), Path::new("o"), &info, &opts(Preset::KeepQuality)).is_err());
        let mkv = parse_probe_json(MKV_JSON).unwrap();
        // PGS-free mkv into mp4 container would fail on the ASS subtitle.
        assert!(build_plan(Path::new("a.mp4"), Path::new("o"), &mkv, &opts(Preset::KeepQuality)).is_err());
    }

    #[test]
    fn data_streams_skip_or_drop() {
        let mut info = parse_probe_json(PHONE_JSON).unwrap();
        let mut d = info.streams[0].clone();
        d.index = 2;
        d.kind = StreamKind::Data;
        d.codec = "bin_data".into();
        info.streams.push(d);
        let o = opts(Preset::KeepQuality);
        assert!(build_plan(Path::new("a.mp4"), Path::new("o"), &info, &o).unwrap_err().contains("data"));
        let o = PlanOptions { drop_data_streams: true, ..o };
        let s = args_str(&build_plan(Path::new("a.mp4"), Path::new("o"), &info, &o).unwrap());
        assert!(!s.contains("0:2"), "{s}");
    }

    #[test]
    fn fast_av1_uses_gpu_encoder_and_opus() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let expect = [
            (
                HwAv1::Nvenc,
                "-c:0 av1_nvenc -pix_fmt:0 p010le -preset:0 p7 -tune:0 uhq -rc:0 vbr -cq:0 34 -b:0 0 -maxrate:0 100M -bufsize:0 200M -multipass:0 fullres -spatial-aq:0 1",
            ),
            (HwAv1::Qsv, "-c:0 av1_qsv -pix_fmt:0 nv12 -preset:0 slower -global_quality:0 28"),
            (
                HwAv1::Amf,
                "-c:0 av1_amf -pix_fmt:0 yuv420p -usage:0 transcoding -quality:0 quality -rc:0 qvbr \
                 -qvbr_quality_level:0 25 -preanalysis:0 1",
            ),
        ];
        for (hw, want) in expect {
            // hw_h264 is set but must be ignored outside Plays everywhere.
            let p = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::FastAv1(hw))).unwrap();
            let s = args_str(&p);
            assert_eq!(p.video_encoder, hw.encoder());
            assert!(s.contains(want), "{s}");
            assert!(s.contains("-c:1 libopus -b:1 96000"), "{s}");
            assert!(s.contains("-color_primaries:0 bt709"), "{s}");
            assert!(!s.contains("libsvtav1") && !s.contains("-crf") && !s.contains("svtav1-params"), "{s}");
            assert!(!s.contains("nvenc") || hw == HwAv1::Nvenc, "{s}");
            assert!(!s.contains("libx264") && !s.contains("libx265") && !s.contains("h264"), "{s}");
            assert!(s.ends_with(&format!("-movflags +use_metadata_tags -f mp4 {}", crate::path_arg(Path::new("o")).to_string_lossy())), "{s}");
            assert_eq!(Preset::FastAv1(hw).hw_av1(), Some(hw));
        }
        assert_eq!(Preset::KeepQuality.hw_av1(), None);
        // 10-bit SDR stays 10-bit.
        let mut ten = info.clone();
        ten.streams[0].bit_depth = 10;
        let s = args_str(&build_plan(Path::new("a.mkv"), Path::new("o"), &ten, &opts(Preset::FastAv1(HwAv1::Qsv))).unwrap());
        assert!(s.contains("-pix_fmt:0 p010le"), "{s}");
        // HDR is left to SVT-AV1; WebM is fine for AV1.
        let mkv = parse_probe_json(MKV_JSON).unwrap();
        let e = build_plan(Path::new("film.mkv"), Path::new("o"), &mkv, &opts(Preset::FastAv1(HwAv1::Nvenc))).unwrap_err();
        assert!(e.contains("HDR"), "{e}");
        assert!(container_for(Path::new("a.webm"), Preset::FastAv1(HwAv1::Amf)).is_ok());
        let fast = estimate_ratio_for(&info, Preset::FastAv1(HwAv1::Nvenc));
        assert!(fast > estimate_ratio_for(&info, Preset::KeepQuality) && fast < 1.0, "{fast}");
    }

    #[test]
    fn estimates() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let keep = estimate_ratio_for(&info, Preset::KeepQuality);
        let more = estimate_ratio_for(&info, Preset::SaveMore);
        assert!(keep > 0.05 && keep < 0.4, "{keep}");
        assert!(more < keep);
        assert_eq!(fallback_ratio("av1", Preset::KeepQuality), 1.0);
    }

    #[test]
    fn input_and_output_are_passed_as_absolute_paths() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let p = build_plan(Path::new("-y.mp4"), Path::new("-out"), &info, &opts(Preset::KeepQuality)).unwrap();
        let i = p.args.iter().position(|a| a == "-i").unwrap();
        assert!(Path::new(&p.args[i + 1]).is_absolute());
        assert!(Path::new(p.args.last().unwrap()).is_absolute());
        assert!(!p.args.last().unwrap().to_string_lossy().starts_with('-'));
    }

    #[test]
    fn six_direct_modes_and_expert_overrides() {
        let info = parse_probe_json(PHONE_JSON).unwrap();

        // AV1 Fast without GPU falls back to SVT-AV1 preset 8 CRF 35.
        let av1_cpu = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::Av1Fast)).unwrap();
        let s = args_str(&av1_cpu);
        assert_eq!(av1_cpu.video_encoder, "libsvtav1");
        assert!(s.contains("-crf:0 35 -preset:0 8"), "{s}");
        assert!(s.contains("tune=1:enable-variance-boost=1:keyint=10s"), "{s}");

        // AV1 Fast with GPU uses GPU AV1.
        let av1_gpu = build_plan(
            Path::new("a.mp4"),
            Path::new("o"),
            &info,
            &PlanOptions { hw_av1: Some(HwAv1::Nvenc), ..opts(Preset::Av1Fast) },
        )
        .unwrap();
        assert_eq!(av1_gpu.video_encoder, "av1_nvenc");

        // H.265 Fast & Slow use hardware HEVC (never libx265) and reject WebM.
        let hevc_fast = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::HevcFast)).unwrap();
        let hevc_slow = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::HevcSlow)).unwrap();
        assert_eq!(hevc_fast.video_encoder, "hevc_nvenc");
        assert_eq!(hevc_slow.video_encoder, "hevc_nvenc");
        assert!(args_str(&hevc_fast).contains("-preset:0 p3 -rc:0 vbr -cq:0 26"));
        assert!(args_str(&hevc_slow).contains("-preset:0 p6 -tune:0 hq -rc:0 vbr -cq:0 23"));
        assert!(!args_str(&hevc_slow).contains("libx265"));
        assert!(container_for(Path::new("a.webm"), Preset::HevcFast).is_err());

        // H.264 Fast & Slow use hardware H.264 (never libx264).
        let h264_fast = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::H264Fast)).unwrap();
        let h264_slow = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &opts(Preset::H264Slow)).unwrap();
        assert!(args_str(&h264_fast).contains("-preset:0 p3 -rc:0 vbr -cq:0 25"));
        assert!(args_str(&h264_slow).contains("-preset:0 p6 -rc:0 vbr -cq:0 22"));
        assert!(!args_str(&h264_slow).contains("libx264"));

        // Expert overrides reach SVT-AV1 CRF, speed preset, and audio bitrate (when below source bitrate).
        let ex = ExpertVideo { crf: 22, speed: 3, audio_kbps: 128 };
        let ex_plan = build_plan(
            Path::new("a.mp4"),
            Path::new("o"),
            &info,
            &PlanOptions { expert: Some(ex), ..opts(Preset::KeepQuality) },
        )
        .unwrap();
        let s = args_str(&ex_plan);
        assert!(s.contains("-crf:0 22 -preset:0 3"), "{s}");
        assert!(s.contains("-c:1 libopus -b:1 128000"), "{s}");

        // Higher CRF yields smaller estimated output ratio.
        let r_sharp = estimate_ratio_with(&info, Preset::KeepQuality, Some(ExpertVideo { crf: 20, speed: 4, audio_kbps: 128 }), Tuning::default());
        let r_tiny = estimate_ratio_with(&info, Preset::KeepQuality, Some(ExpertVideo { crf: 36, speed: 4, audio_kbps: 128 }), Tuning::default());
        assert!(r_tiny < r_sharp, "{r_tiny} should be < {r_sharp}");
    }
}
