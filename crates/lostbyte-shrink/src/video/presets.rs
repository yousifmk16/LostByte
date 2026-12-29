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
            Preset::Av1Fast => "AV1 · Fast",
            Preset::HevcFast => "H.265 · Fast",
            Preset::HevcSlow => "H.265 · Slow",
            Preset::H264Fast => "H.264 · Fast",
            Preset::H264Slow => "H.264 · Slow",
        }
    }

    /// The codec this preset encodes to.
    pub fn codec(self) -> VideoCodec {
        match self {
            Preset::KeepQuality | Preset::Av1Fast => VideoCodec::Av1,
            Preset::HevcFast | Preset::HevcSlow => VideoCodec::Hevc,
            Preset::H264Fast | Preset::H264Slow => VideoCodec::H264,
        }
    }

    pub fn is_h264(self) -> bool {
        self.codec() == VideoCodec::H264
    }

    pub fn is_hevc(self) -> bool {
        self.codec() == VideoCodec::Hevc
    }

    pub fn uses_aac(self) -> bool {
        self.is_h264()
    }

    pub fn default_crf(self) -> u32 {
        match self {
            Preset::KeepQuality => 33,
            Preset::Av1Fast => 35,
            Preset::HevcFast => 26,
            Preset::HevcSlow => 23,
            Preset::H264Fast => 25,
            Preset::H264Slow => 22,
        }
    }

    fn is_fast(self) -> bool {
        matches!(self, Preset::Av1Fast | Preset::HevcFast | Preset::H264Fast)
    }
}

/// SVT-AV1 speed preset (0 slowest .. 13 fastest).
pub const SVT_PRESET: u32 = 4;
/// Opus bitrate per stereo pair.
pub const OPUS_BPS_PER_PAIR: u64 = 96_000;
/// AAC bitrate per stereo pair for the H.264 presets.
pub const AAC_BPS_PER_PAIR: u64 = 160_000;

/// The video codecs LostByte encodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    /// The codec's name as saved in `segments.json`.
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        }
    }
}

/// GPU encoder families, in the order they are tried. An ffmpeg build lists them even without
/// such a GPU, so detection test-encodes ([`crate::video::encode::detect_hw`]). AV1 needs an
/// RTX 40+ (NVENC), Arc / Core Ultra (Quick Sync) or RX 7000+ (AMF) GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoder {
    Nvenc,
    Qsv,
    Amf,
}

impl HwEncoder {
    pub const ALL: [HwEncoder; 3] = [HwEncoder::Nvenc, HwEncoder::Qsv, HwEncoder::Amf];

    pub fn encoder(self, codec: VideoCodec) -> &'static str {
        match (codec, self) {
            (VideoCodec::H264, HwEncoder::Nvenc) => "h264_nvenc",
            (VideoCodec::H264, HwEncoder::Qsv) => "h264_qsv",
            (VideoCodec::H264, HwEncoder::Amf) => "h264_amf",
            (VideoCodec::Hevc, HwEncoder::Nvenc) => "hevc_nvenc",
            (VideoCodec::Hevc, HwEncoder::Qsv) => "hevc_qsv",
            (VideoCodec::Hevc, HwEncoder::Amf) => "hevc_amf",
            (VideoCodec::Av1, HwEncoder::Nvenc) => "av1_nvenc",
            (VideoCodec::Av1, HwEncoder::Qsv) => "av1_qsv",
            (VideoCodec::Av1, HwEncoder::Amf) => "av1_amf",
        }
    }

    /// Input pixel format: 10-bit sources stay 10-bit (`p010le`), except in 8-bit H.264. NVENC
    /// AV1 always gets 10-bit, which avoids banding and makes smaller files.
    pub fn pix_fmt(self, codec: VideoCodec, ten_bit: bool) -> &'static str {
        match self {
            _ if ten_bit && codec != VideoCodec::H264 => "p010le",
            HwEncoder::Nvenc if codec == VideoCodec::Av1 => "p010le",
            HwEncoder::Qsv => "nv12",
            HwEncoder::Nvenc | HwEncoder::Amf => "yuv420p",
        }
    }

    /// Constant-quality settings, for the Fast or Slow preset of `codec` (AV1 has one set).
    /// AV1 is tuned for strong size reduction while preserving quality: NVENC VBR with target
    /// quality 34 of 0..63, full-res multipass and spatial AQ, with `-tune uhq` where the driver
    /// has it (`uhq`), else lookahead; Quick Sync ICQ 28 of 1..51 (lower is better); AMF QVBR
    /// level 25 of 1..51 (higher is better; QVBR needs pre-analysis).
    /// NVENC's `-b 0` alone still caps the bitrate far below what high qualities need, so it
    /// gets a `-maxrate`: 60M keeps H.264 and H.265 at levels common players take.
    pub fn quality_args(self, codec: VideoCodec, fast: bool, uhq: bool) -> &'static [&'static str] {
        match (codec, self, fast) {
            (VideoCodec::H264, HwEncoder::Nvenc, true) => &["-preset", "p3", "-rc", "vbr", "-cq", "25", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (VideoCodec::H264, HwEncoder::Nvenc, false) => &["-preset", "p6", "-rc", "vbr", "-cq", "22", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (VideoCodec::H264, HwEncoder::Qsv, true) => &["-preset", "fast", "-global_quality", "25"],
            (VideoCodec::H264, HwEncoder::Qsv, false) => &["-preset", "slow", "-global_quality", "22"],
            (VideoCodec::H264, HwEncoder::Amf, true) => &["-quality", "speed", "-rc", "cqp", "-qp_i", "23", "-qp_p", "25", "-qp_b", "27"],
            (VideoCodec::H264, HwEncoder::Amf, false) => &["-quality", "quality", "-rc", "cqp", "-qp_i", "20", "-qp_p", "22", "-qp_b", "24"],
            (VideoCodec::Hevc, HwEncoder::Nvenc, true) => &["-preset", "p3", "-rc", "vbr", "-cq", "26", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (VideoCodec::Hevc, HwEncoder::Nvenc, false) => &["-preset", "p6", "-tune", "hq", "-rc", "vbr", "-cq", "23", "-b", "0", "-maxrate", "60M", "-bufsize", "120M"],
            (VideoCodec::Hevc, HwEncoder::Qsv, true) => &["-preset", "fast", "-global_quality", "26"],
            (VideoCodec::Hevc, HwEncoder::Qsv, false) => &["-preset", "slow", "-global_quality", "23"],
            (VideoCodec::Hevc, HwEncoder::Amf, true) => &["-quality", "speed", "-rc", "cqp", "-qp_i", "24", "-qp_p", "26", "-qp_b", "28"],
            (VideoCodec::Hevc, HwEncoder::Amf, false) => &["-quality", "quality", "-rc", "cqp", "-qp_i", "21", "-qp_p", "23", "-qp_b", "25"],
            (VideoCodec::Av1, HwEncoder::Nvenc, _) if uhq => &[
                "-preset", "p7", "-tune", "uhq", "-rc", "vbr", "-cq", "34", "-b", "0",
                "-maxrate", "100M", "-bufsize", "200M", "-multipass", "fullres", "-spatial-aq", "1",
            ],
            (VideoCodec::Av1, HwEncoder::Nvenc, _) => &[
                "-preset", "p7", "-tune", "hq", "-rc", "vbr", "-cq", "34", "-b", "0",
                "-maxrate", "100M", "-bufsize", "200M", "-multipass", "fullres", "-spatial-aq", "1",
                "-temporal-aq", "1", "-rc-lookahead", "32", "-bf", "3", "-b_ref_mode", "middle",
            ],
            (VideoCodec::Av1, HwEncoder::Qsv, _) => &["-preset", "slower", "-global_quality", "28"],
            (VideoCodec::Av1, HwEncoder::Amf, _) => &[
                "-usage", "transcoding", "-quality", "quality", "-rc", "qvbr", "-qvbr_quality_level", "25",
                "-preanalysis", "1",
            ],
        }
    }

    /// Expert mode's quality and speed in this encoder's own options.
    fn expert_args(self, codec: VideoCodec, ex: ExpertVideo) -> Vec<String> {
        let q = ex.crf.clamp(18, 40);
        let speed = ex.speed.clamp(1, 10);
        match self {
            HwEncoder::Nvenc => {
                let preset = match speed {
                    1..=2 => "p7",
                    3..=4 => "p6",
                    5..=6 => "p5",
                    7..=8 => "p4",
                    9 => "p3",
                    _ => "p1",
                };
                let maxrate = if codec == VideoCodec::Av1 { "100M" } else { "60M" };
                ["-preset", preset, "-rc", "vbr", "-cq", &q.to_string(), "-b", "0", "-maxrate", maxrate].map(String::from).to_vec()
            }
            HwEncoder::Qsv => {
                let preset = match speed {
                    1..=2 => "veryslow",
                    3..=4 => "slow",
                    5..=6 => "medium",
                    7..=8 => "fast",
                    _ => "veryfast",
                };
                ["-preset", preset, "-global_quality", &q.to_string()].map(String::from).to_vec()
            }
            HwEncoder::Amf => {
                let quality = match speed {
                    1..=3 => "quality",
                    4..=7 => "balanced",
                    _ => "speed",
                };
                let (qp_i, qp_p, qp_b) = ((q - 2).to_string(), q.to_string(), (q + 2).to_string());
                ["-quality", quality, "-rc", "cqp", "-qp_i", &qp_i, "-qp_p", &qp_p, "-qp_b", &qp_b].map(String::from).to_vec()
            }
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
        } else if preset.is_hevc() {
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
    /// The working GPU encoder for the preset's codec. The H.264 and H.265 presets need one;
    /// `Av1Fast` falls back to fast SVT-AV1 on the CPU; `KeepQuality` ignores it.
    pub hw: Option<HwEncoder>,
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

/// The container of the output, and the new extension when it changes.
fn output_container(input: &Path, opts: &PlanOptions) -> Result<(Container, Option<&'static str>), String> {
    if !opts.allow_lossy_features {
        return Ok((container_for(input, opts.preset)?, None));
    }
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
    let (container, changed) = Container::for_extension_with_fallback(ext, opts.preset);
    Ok((container, changed.then(|| container.extension())))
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

impl StreamAction {
    /// The codec options of output stream `idx` ([`StreamAction::EncodeVideo`] has its own).
    fn args(self, idx: usize) -> Vec<OsString> {
        let mut a = vec![format!("-c:{idx}")];
        match self {
            StreamAction::Copy | StreamAction::EncodeVideo => a.push("copy".into()),
            StreamAction::ToMovText => a.push("mov_text".into()),
            StreamAction::EncodeAudio { encoder, bps } => {
                a.extend([encoder.to_string(), format!("-b:{idx}"), bps.to_string()]);
            }
        }
        a.into_iter().map(OsString::from).collect()
    }
}

/// The options every encode starts with. `threads` (0 = no limit) caps the decoder and the
/// filter graph. -noautorotate keeps frames as stored and carries the display matrix over
/// unchanged.
fn head_args(threads: usize) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-noautorotate"]
        .map(OsString::from)
        .to_vec();
    if threads > 0 {
        let n = threads.to_string();
        a.extend(["-threads", n.as_str(), "-filter_threads", n.as_str()].map(OsString::from));
    }
    a
}

/// Tags and chapters from input number `from`, the muxer and the output file.
fn tail_args(from: &str, container: Container, output: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> =
        ["-map_metadata", from, "-map_chapters", from, "-max_muxing_queue_size", "4096"].map(OsString::from).to_vec();
    if container == Container::Mp4 {
        // Without this the MP4 muxer silently drops custom keys such as
        // com.apple.quicktime.location.ISO6709 or com.android.version.
        a.extend(["-movflags", "+use_metadata_tags"].map(OsString::from));
    }
    a.extend(["-f", container.muxer()].map(OsString::from));
    a.push(crate::path_arg(output));
    a
}

/// The GPU encoder used for `main` with an AV1 preset; `None`: SVT-AV1. GPU encoders take no
/// SVT-style HDR metadata parameters, so HDR stays on SVT-AV1.
fn av1_gpu(main: &StreamInfo, opts: &PlanOptions) -> Option<HwEncoder> {
    opts.hw.filter(|_| opts.preset == Preset::Av1Fast && !main.is_hdr())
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


/// The encoder for `main`, or why it is left alone.
fn encoder_for(main: &StreamInfo, opts: &PlanOptions) -> Result<&'static str, String> {
    let codec = opts.preset.codec();
    let no_hw = |name: &str| format!("no working hardware {name} encoder (NVENC, Quick Sync or AMF) found");
    Ok(match codec {
        VideoCodec::H264 => {
            if !opts.allow_lossy_features && is_modern_codec(&main.codec) {
                return Err(format!("{} is already more efficient than H.264", main.codec));
            }
            if !opts.allow_lossy_features && main.is_hdr() {
                return Err("HDR would be lost in 8-bit H.264".into());
            }
            opts.hw.ok_or_else(|| no_hw("H.264"))?.encoder(codec)
        }
        VideoCodec::Hevc => {
            if !opts.allow_lossy_features && matches!(main.codec.as_str(), "hevc" | "av1") {
                return Err(format!("{} is already as efficient as H.265", main.codec));
            }
            if !opts.allow_lossy_features && main.is_hdr() {
                return Err("HDR needs AV1 Slow (GPU H.265 would drop HDR metadata)".into());
            }
            opts.hw.ok_or_else(|| no_hw("H.265"))?.encoder(codec)
        }
        VideoCodec::Av1 => av1_gpu(main, opts).map_or("libsvtav1", |hw| hw.encoder(codec)),
    })
}

/// Builds the full ffmpeg command line for `input` → `output`.
/// `Err` means "skip this file" with a human-readable reason.
pub fn build_plan(input: &Path, output: &Path, info: &ProbeInfo, opts: &PlanOptions) -> Result<EncodePlan, String> {
    let (container, target_extension) = output_container(input, opts)?;
    let main = info.video().ok_or("no video stream")?;

    let video_encoder = encoder_for(main, opts)?;

    let mut a = head_args(opts.threads);
    a.push("-i".into());
    a.push(crate::path_arg(input));

    let mut per_stream: Vec<OsString> = Vec::new();
    let mut out_idx = 0usize;
    for s in &info.streams {
        let Some(action) = stream_action(s, container, opts)? else { continue };
        a.push("-map".into());
        a.push(format!("0:{}", s.index).into());
        if action == StreamAction::EncodeVideo {
            per_stream.extend([format!("-c:{out_idx}").into(), video_encoder.into()]);
            per_stream.extend(video_args(s, out_idx, opts));
        } else {
            per_stream.extend(action.args(out_idx));
        }
        out_idx += 1;
    }
    a.extend(per_stream);
    a.extend(tail_args("0", container, output));
    Ok(EncodePlan { args: a, container, video_encoder, target_extension })
}

/// Whether `info` can be encoded in resumable segments with `opts`: SVT-AV1 (the slow
/// encoder; GPU and H.264/H.265 presets are fast enough to redo) and exactly one main video stream.
pub fn segmentable(info: &ProbeInfo, opts: &PlanOptions) -> bool {
    let Some(main) = info.video() else { return false };
    // Lowering the frame rate changes the frame count the segments are checked by.
    encoder_for(main, opts) == Ok("libsvtav1") && info.main_videos().count() == 1 && !(opts.lower_fps && lowered_fps(main.fps).is_some())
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
    let mut a = head_args(threads);
    if let Some(ss) = start {
        a.extend(["-ss".into(), format!("{:.6}", ss.max(0.0)).into()]);
    }
    a.push("-i".into());
    a.push(crate::path_arg(input));
    a.extend(["-map".into(), format!("0:{}", main.index).into(), "-frames:0".into(), frames.to_string().into()]);
    a.extend(["-fps_mode:0", "passthrough"].map(OsString::from));
    a.extend(encoder_args.iter().map(OsString::from));
    if threads > 0
        && let Some(i) = encoder_args.iter().position(|x| x == "-svtav1-params:0")
        && let Some(val) = encoder_args.get(i + 1)
    {
        let lp = format!("lp={}", svt_lp(threads));
        let kept = val.split(':').filter(|kv| !kv.is_empty() && !kv.starts_with("lp="));
        let at = a.len() - encoder_args.len() + i + 1;
        a[at] = kept.chain([lp.as_str()]).collect::<Vec<_>>().join(":").into();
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
    let (container, target_extension) = output_container(input, opts)?;
    let main = info.main_videos().next().ok_or("no video stream")?.index;
    let mut a = head_args(0);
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
        per_stream.extend(action.args(out_idx));
        out_idx += 1;
    }
    a.extend(per_stream);
    a.extend(tail_args("1", container, output));
    Ok(EncodePlan { args: a, container, video_encoder: "libsvtav1", target_extension })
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
    let codec = opts.preset.codec();
    let hw = if codec == VideoCodec::Av1 { av1_gpu(s, opts) } else { opts.hw };
    if let Some(hw) = hw {
        v.extend([format!("-pix_fmt:{idx}"), hw.pix_fmt(codec, s.bit_depth >= 10).into()]);
        match opts.expert {
            Some(ex) => v.extend(per_stream(&hw.expert_args(codec, ex), idx)),
            None => v.extend(per_stream(hw.quality_args(codec, opts.preset.is_fast(), opts.nv_uhq), idx)),
        }
    } else if codec == VideoCodec::Av1 {
        let crf = opts.crf.or(opts.expert.map(|ex| ex.crf.clamp(18, 40))).unwrap_or(opts.preset.default_crf());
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
        v.extend([format!("-svtav1-params:{idx}"), svt.join(":")]);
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
fn per_stream<S: AsRef<str>>(args: &[S], idx: usize) -> impl Iterator<Item = String> {
    args.iter().map(AsRef::as_ref).map(move |x: &str| if x.starts_with('-') { format!("{x}:{idx}") } else { x.to_string() })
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
fn target_bpp(preset: Preset, tuning: Tuning) -> f64 {
    let (crf, _, bpp) = typical(tuning.kind);
    // Against SVT-AV1 at preset 4, at the same quality.
    let codec = match preset {
        Preset::KeepQuality => 1.0,
        Preset::Av1Fast => 1.25,
        Preset::HevcSlow => 1.6,
        Preset::HevcFast => 1.8,
        Preset::H264Slow => 2.2,
        Preset::H264Fast => 2.5,
    };
    let steps = match tuning.quality {
        Quality::Smaller => -f64::from(SMALLER_STEP),
        Quality::Fixed(q) => f64::from(if preset.codec() == VideoCodec::Av1 { crf } else { preset.default_crf() }) - f64::from(q),
        Quality::NearLossless => 0.0,
    };
    bpp * codec * 2.0_f64.powf(steps / 8.0).clamp(0.25, 6.0)
}

/// Bitrates of the sound now and after shrinking.
fn audio_rates(info: &ProbeInfo, preset: Preset, expert: Option<ExpertVideo>) -> (f64, f64) {
    let (preferred, default_per_pair) = if preset.uses_aac() { ("aac", AAC_BPS_PER_PAIR) } else { ("opus", OPUS_BPS_PER_PAIR) };
    let per_pair = expert.map_or(default_per_pair, |ex| u64::from(ex.audio_kbps.clamp(64, 320)) * 1000);
    info.audios().fold((0.0, 0.0), |(old, new), s| {
        let rate = ProbeInfo::audio_bit_rate(s);
        // Sound in the wanted codec is copied, however big it is.
        let after = if s.codec == preferred { rate } else { rate.min(audio_target_bps(s, per_pair)) };
        (old + rate as f64, new + after as f64)
    })
}

/// Expected size of the whole output as a fraction of the input when its video, at its full
/// frame rate, shrinks to `video` of its size.
pub fn whole_ratio(info: &ProbeInfo, opts: &PlanOptions, video: f64) -> f64 {
    let old_video = info.video_bit_rate() as f64 * info.main_videos().count() as f64;
    let (old_audio, new_audio) = audio_rates(info, opts.preset, opts.expert);
    let total = (info.total_bit_rate() as f64).max(old_video + old_audio);
    if old_video <= 0.0 {
        return video;
    }
    let fps = info.video().map_or(0.0, |v| v.fps);
    let video = lowered_fps(fps).filter(|_| opts.lower_fps).map_or(video, |low| video * (low / fps).powf(0.7));
    (old_video * video + new_audio + (total - old_video - old_audio)) / total
}

/// Expected output size as a fraction of the input, from the probe. Smaller frames need more
/// bits per pixel, so the target is scaled by (1080p area / area)^0.25.
/// `expert`: Expert Mode's audio bitrate, when on; its CRF comes as [`Quality::Fixed`].
pub fn estimate_ratio(info: &ProbeInfo, preset: Preset, expert: Option<ExpertVideo>, tuning: Tuning) -> f64 {
    let Some(v) = info.video() else { return 1.0 };
    let total = info.total_bit_rate() as f64;
    let src_video = info.video_bit_rate() as f64;
    if total <= 0.0 || src_video <= 0.0 || v.fps <= 0.0 {
        return fallback_ratio(&v.codec, preset, tuning.quality);
    }
    let area = f64::from(v.width.max(1)) * f64::from(v.height.max(1));
    let scale = (1920.0 * 1080.0 / area).powf(0.25).clamp(0.5, 3.0);
    let videos = info.main_videos().count() as f64;
    // Frames close together in time cost less each.
    let fps = lowered_fps(v.fps).filter(|_| tuning.lower_fps).unwrap_or(v.fps);
    let rate = 30.0 * (fps / 30.0).powf(0.7);
    let new_video = (target_bpp(preset, tuning) * scale * area * rate).min(src_video) * videos;
    let (old_audio, new_audio) = audio_rates(info, preset, expert);
    let other = (total - src_video * videos - old_audio).max(0.0);
    ((new_video + new_audio + other) / total).clamp(0.05, 1.0)
}

/// Ratio when nothing is known but the codec (or not even that).
pub fn fallback_ratio(codec: &str, preset: Preset, quality: Quality) -> f64 {
    let base: f64 = match codec {
        "av1" => 1.0,
        "hevc" | "vp9" => 0.75,
        "h264" => 0.45,
        "" => 0.5,
        _ => 0.3, // mpeg2, mpeg4/xvid, wmv, mjpeg, prores, dv ...
    };
    let preset_ratio = match preset {
        Preset::KeepQuality => base,
        Preset::Av1Fast => (base * 1.2).min(1.0),
        Preset::HevcSlow => (base * 1.25).min(1.0),
        Preset::HevcFast => (base * 1.4).min(1.0),
        Preset::H264Slow => (base * 1.5).min(1.0),
        Preset::H264Fast => (base * 1.75).min(1.0),
    };
    match quality {
        Quality::Fixed(q) if preset_ratio < 1.0 => {
            let delta = f64::from(preset.default_crf()) - f64::from(q);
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
            hw: (preset.codec() != VideoCodec::Av1).then_some(HwEncoder::Nvenc),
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
        let hevc = |hw| PlanOptions { hw: Some(hw), ..opts(Preset::HevcSlow) };
        let av1 = |hw| PlanOptions { hw: Some(hw), ..opts(Preset::Av1Fast) };
        // (encoder, unchanged, "Smaller", "Manual" at 30); AMD's AV1 level counts the other way.
        for (o, near, small, manual) in [
            (hevc(HwEncoder::Qsv), "-global_quality:0 23", "-global_quality:0 29", "-global_quality:0 30"),
            (hevc(HwEncoder::Amf), "-qp_i:0 21 -qp_p:0 23 -qp_b:0 25", "-qp_i:0 27 -qp_p:0 29 -qp_b:0 31", "-qp_i:0 28 -qp_p:0 30 -qp_b:0 32"),
            (av1(HwEncoder::Qsv), "-global_quality:0 28", "-global_quality:0 34", "-global_quality:0 30"),
            (av1(HwEncoder::Amf), "-qvbr_quality_level:0 25", "-qvbr_quality_level:0 19", "-qvbr_quality_level:0 22"),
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
    fn h264_uses_hardware_and_aac() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        for hw in HwEncoder::ALL {
            let o = PlanOptions { hw: Some(hw), ..opts(Preset::H264Slow) };
            let s = args_str(&build_plan(Path::new("a.MOV"), Path::new("o"), &info, &o).unwrap());
            assert!(s.contains(&format!("-c:0 {}", hw.encoder(VideoCodec::H264))), "{s}");
            // 192k AAC is already the target codec, so it is copied.
            assert!(s.contains("-c:1 copy"), "{s}");
            assert!(!s.contains("libx264"), "{s}");
        }
        let none = PlanOptions { hw: None, ..opts(Preset::H264Slow) };
        assert!(build_plan(Path::new("a.mp4"), Path::new("o"), &info, &none).is_err());
        let mut opus = info.clone();
        opus.streams[1].codec = "opus".into();
        let o = PlanOptions { hw: Some(HwEncoder::Qsv), ..opts(Preset::H264Slow) };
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
        assert!(build_plan(Path::new("film.mkv"), Path::new("o"), &info, &opts(Preset::H264Slow)).is_err());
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
    fn see_through_videos_are_left_alone() {
        use crate::video::probe::{check_basic, check_structural};
        let base = parse_probe_json(PHONE_JSON).unwrap();
        let i = base.streams.iter().position(|s| s.kind == StreamKind::Video).unwrap();
        let check = |pix_fmt: &str, tag: Option<(&str, &str)>| {
            let mut info = base.clone();
            info.streams[i].pix_fmt = pix_fmt.into();
            info.streams[i].tags.extend(tag.map(|(k, v)| (k.to_string(), v.to_string())));
            assert_eq!(check_basic(&info).is_ok(), check_structural(&info).is_ok());
            check_basic(&info).is_ok()
        };
        // As ffprobe names them: ProRes 4444, QuickTime Animation, PNG, FFV1, Ut Video.
        for p in ["yuva420p", "yuva444p12le", "argb", "rgba", "rgba64be", "bgra", "gbrap", "gbrap12le"] {
            assert!(!check(p, None), "{p}");
        }
        for p in ["yuv420p", "yuvj420p", "yuv444p12le", "yuv420p10le", "bgr0", "0rgb", "rgb24", "gbrp", "nv12", "pal8", ""] {
            assert!(check(p, None), "{p}");
        }
        assert!(!check("yuv420p", Some(("alpha_mode", "1"))));
        assert!(!check("yuv420p", Some(("ALPHA_MODE", "1"))));
        assert!(check("yuv420p", Some(("alpha_mode", "0"))));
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
        let fast = |hw| PlanOptions { hw: Some(hw), ..opts(Preset::Av1Fast) };
        let expect = [
            (
                HwEncoder::Nvenc,
                "-c:0 av1_nvenc -pix_fmt:0 p010le -preset:0 p7 -tune:0 uhq -rc:0 vbr -cq:0 34 -b:0 0 -maxrate:0 100M -bufsize:0 200M -multipass:0 fullres -spatial-aq:0 1",
            ),
            (HwEncoder::Qsv, "-c:0 av1_qsv -pix_fmt:0 nv12 -preset:0 slower -global_quality:0 28"),
            (
                HwEncoder::Amf,
                "-c:0 av1_amf -pix_fmt:0 yuv420p -usage:0 transcoding -quality:0 quality -rc:0 qvbr \
                 -qvbr_quality_level:0 25 -preanalysis:0 1",
            ),
        ];
        for (hw, want) in expect {
            let p = build_plan(Path::new("a.mp4"), Path::new("o"), &info, &fast(hw)).unwrap();
            let s = args_str(&p);
            assert_eq!(p.video_encoder, hw.encoder(VideoCodec::Av1));
            assert!(s.contains(want), "{s}");
            assert!(s.contains("-c:1 libopus -b:1 96000"), "{s}");
            assert!(s.contains("-color_primaries:0 bt709"), "{s}");
            assert!(!s.contains("libsvtav1") && !s.contains("-crf") && !s.contains("svtav1-params"), "{s}");
            assert!(!s.contains("nvenc") || hw == HwEncoder::Nvenc, "{s}");
            assert!(!s.contains("libx264") && !s.contains("libx265") && !s.contains("h264"), "{s}");
            assert!(s.ends_with(&format!("-movflags +use_metadata_tags -f mp4 {}", crate::path_arg(Path::new("o")).to_string_lossy())), "{s}");
        }
        // AV1 Slow never uses the GPU.
        let slow = PlanOptions { hw: Some(HwEncoder::Nvenc), ..opts(Preset::KeepQuality) };
        assert_eq!(build_plan(Path::new("a.mp4"), Path::new("o"), &info, &slow).unwrap().video_encoder, "libsvtav1");
        // 10-bit SDR stays 10-bit.
        let mut ten = info.clone();
        ten.streams[0].bit_depth = 10;
        let s = args_str(&build_plan(Path::new("a.mkv"), Path::new("o"), &ten, &fast(HwEncoder::Qsv)).unwrap());
        assert!(s.contains("-pix_fmt:0 p010le"), "{s}");
        // HDR is left to SVT-AV1; WebM is fine for AV1.
        let mkv = parse_probe_json(MKV_JSON).unwrap();
        let p = build_plan(Path::new("film.mkv"), Path::new("o"), &mkv, &fast(HwEncoder::Nvenc)).unwrap();
        assert_eq!(p.video_encoder, "libsvtav1");
        assert!(container_for(Path::new("a.webm"), Preset::Av1Fast).is_ok());
        let fast = estimate_ratio(&info, Preset::Av1Fast, None, Tuning::default());
        assert!(fast > estimate_ratio(&info, Preset::KeepQuality, None, Tuning::default()) && fast < 1.0, "{fast}");
    }

    #[test]
    fn estimates() {
        let info = parse_probe_json(PHONE_JSON).unwrap();
        let keep = estimate_ratio(&info, Preset::KeepQuality, None, Tuning::default());
        assert!(keep > 0.05 && keep < 0.4, "{keep}");
        assert_eq!(fallback_ratio("av1", Preset::KeepQuality, Quality::NearLossless), 1.0);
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
            &PlanOptions { hw: Some(HwEncoder::Nvenc), ..opts(Preset::Av1Fast) },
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
        let ratio = |crf, quality| {
            estimate_ratio(&info, Preset::KeepQuality, Some(ExpertVideo { crf, speed: 4, audio_kbps: 128 }), Tuning { quality, ..Tuning::default() })
        };
        let (r_sharp, r_tiny) = (ratio(20, Quality::Fixed(20)), ratio(36, Quality::Fixed(36)));
        assert!(r_tiny < r_sharp, "{r_tiny} should be < {r_sharp}");
        assert_eq!(ratio(20, Quality::NearLossless), ratio(36, Quality::NearLossless), "the search ignores expert mode's CRF");
    }

    #[test]
    fn smaller_sound_counts_toward_the_whole_file() {
        let mut info = parse_probe_json(PHONE_JSON).unwrap();
        let sound = info.streams.iter_mut().find(|s| s.kind == StreamKind::Audio).unwrap();
        sound.bit_rate = 0;
        let quiet = whole_ratio(&info, &opts(Preset::KeepQuality), 0.95);
        let video = info.video_bit_rate();
        let sound = info.streams.iter_mut().find(|s| s.kind == StreamKind::Audio).unwrap();
        sound.bit_rate = video;
        info.bit_rate = 2 * video;
        let loud = whole_ratio(&info, &opts(Preset::KeepQuality), 0.95);
        assert!(loud < 0.6 && quiet > 0.9, "{loud} with sound as big as the picture, {quiet} without");
        info.streams.iter_mut().find(|s| s.kind == StreamKind::Audio).unwrap().codec = "opus".into();
        let copied = whole_ratio(&info, &opts(Preset::KeepQuality), 0.95);
        assert!(copied > 0.9, "{copied}: Opus is copied, so it saves nothing");
    }
}
