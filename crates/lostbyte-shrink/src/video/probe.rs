//! Runs `ffprobe` and turns its JSON into a small [`ProbeInfo`], plus the "is this worth
//! re-encoding?" rules.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use super::encode::{FfmpegTools, run_capture};

/// Everything LostByte needs to know about a video file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeInfo {
    /// ffprobe's `format_name`, e.g. "mov,mp4,m4a,3gp,3g2,mj2" or "matroska,webm".
    pub format_name: String,
    /// Duration in seconds (0 when unknown).
    pub duration: f64,
    /// File size in bytes as ffprobe saw it (0 when unknown).
    pub size: u64,
    /// Overall bitrate in bits/s (0 when unknown).
    pub bit_rate: u64,
    /// Container-level tags (creation_time, location, title, ...).
    pub tags: BTreeMap<String, String>,
    pub streams: Vec<StreamInfo>,
    pub chapters: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Data,
    Attachment,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub index: usize,
    pub kind: StreamKind,
    pub codec: String,
    /// Bits/s, 0 when the container does not say (common for Matroska).
    pub bit_rate: u64,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    /// Average frame rate (frames/s), 0 when unknown.
    pub fps: f64,
    /// Bit depth of the video samples (8, 10, 12), 0 when unknown.
    pub bit_depth: u32,
    pub channels: u32,
    /// Display rotation in degrees from the display matrix (or the old `rotate` tag).
    pub rotation: i32,
    pub color_transfer: String,
    pub color_primaries: String,
    pub color_space: String,
    /// Cover art stored as a video stream (MP4 `covr`, Matroska attachment picture).
    pub attached_pic: bool,
    /// HDR10 mastering display metadata, already in SVT-AV1 `mastering-display` syntax.
    pub mastering_display: Option<String>,
    /// HDR10 content light level as (MaxCLL, MaxFALL).
    pub content_light: Option<(u32, u32)>,
    /// Dolby Vision configuration record present.
    pub dolby_vision: bool,
    pub tags: BTreeMap<String, String>,
}

impl StreamInfo {
    /// A real moving-picture stream (not cover art).
    pub fn is_main_video(&self) -> bool {
        self.kind == StreamKind::Video && !self.attached_pic
    }

    /// PQ (HDR10) or HLG transfer.
    pub fn is_hdr(&self) -> bool {
        matches!(self.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
    }
}

impl ProbeInfo {
    pub fn main_videos(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|s| s.is_main_video())
    }

    pub fn audios(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|s| s.kind == StreamKind::Audio)
    }

    /// The first real video stream.
    pub fn video(&self) -> Option<&StreamInfo> {
        self.main_videos().next()
    }

    pub fn count(&self, kind: StreamKind) -> usize {
        self.streams.iter().filter(|s| s.kind == kind && !s.attached_pic).count()
    }

    /// Total bitrate in bits/s, from the container or from size and duration.
    pub fn total_bit_rate(&self) -> u64 {
        if self.bit_rate > 0 {
            self.bit_rate
        } else if self.size > 0 && self.duration > 0.0 {
            (self.size as f64 * 8.0 / self.duration) as u64
        } else {
            0
        }
    }

    /// Bitrate of one audio stream; 128 kb/s per stereo pair when the container does not say.
    pub fn audio_bit_rate(s: &StreamInfo) -> u64 {
        if s.bit_rate > 0 { s.bit_rate } else { 64_000 * u64::from(s.channels.max(1)) }
    }

    /// Bitrate of the main video stream: its own if known, else total minus audio.
    pub fn video_bit_rate(&self) -> u64 {
        let Some(v) = self.video() else { return 0 };
        if v.bit_rate > 0 {
            return v.bit_rate;
        }
        let audio: u64 = self.audios().map(Self::audio_bit_rate).sum();
        let videos = self.main_videos().count().max(1) as u64;
        self.total_bit_rate().saturating_sub(audio) / videos
    }

    /// Bits per pixel per frame of the main video, the usual "how compressed is it" number
    /// (phone H.264 1080p ≈ 0.25, AV1 at a good CRF ≈ 0.03–0.06). 0 when unknown.
    pub fn bits_per_pixel(&self) -> f64 {
        let Some(v) = self.video() else { return 0.0 };
        let px = f64::from(v.width) * f64::from(v.height) * v.fps;
        if px <= 0.0 { 0.0 } else { self.video_bit_rate() as f64 / px }
    }
}

// ---- raw ffprobe JSON -------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawProbe {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    format: RawFormat,
    #[serde(default)]
    chapters: Vec<serde_json::Value>,
}

#[derive(Deserialize, Default)]
struct RawFormat {
    #[serde(default)]
    format_name: String,
    duration: Option<String>,
    size: Option<String>,
    bit_rate: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
struct RawStream {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    bit_rate: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    pix_fmt: String,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    bits_per_raw_sample: Option<String>,
    channels: Option<u32>,
    #[serde(default)]
    color_transfer: String,
    #[serde(default)]
    color_primaries: String,
    #[serde(default)]
    color_space: String,
    #[serde(default)]
    disposition: BTreeMap<String, i64>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    #[serde(default)]
    side_data_list: Vec<serde_json::Value>,
}

/// Parses `ffprobe -show_streams -show_format -show_chapters -of json` output.
pub fn parse_probe_json(json: &str) -> Result<ProbeInfo, String> {
    let raw: RawProbe =
        serde_json::from_str(json).map_err(|e| format!("bad ffprobe output: {e}"))?;
    let f = raw.format;
    Ok(ProbeInfo {
        format_name: f.format_name,
        duration: parse_f64(f.duration.as_deref()),
        size: parse_u64(f.size.as_deref()),
        bit_rate: parse_u64(f.bit_rate.as_deref()),
        tags: f.tags,
        chapters: raw.chapters.len(),
        streams: raw.streams.into_iter().map(convert_stream).collect(),
    })
}

fn convert_stream(s: RawStream) -> StreamInfo {
    let kind = match s.codec_type.as_str() {
        "video" => StreamKind::Video,
        "audio" => StreamKind::Audio,
        "subtitle" => StreamKind::Subtitle,
        "data" => StreamKind::Data,
        "attachment" => StreamKind::Attachment,
        _ => StreamKind::Other,
    };
    let fps = [s.avg_frame_rate.as_deref(), s.r_frame_rate.as_deref()]
        .into_iter()
        .map(parse_rational)
        .find(|f| *f > 0.0 && *f < 1000.0)
        .unwrap_or(0.0);
    let bit_depth = parse_u64(s.bits_per_raw_sample.as_deref()) as u32;
    let bit_depth = if bit_depth > 0 { bit_depth } else { depth_from_pix_fmt(&s.pix_fmt) };

    let mut rotation = s.tags.get("rotate").and_then(|r| r.trim().parse::<i32>().ok()).unwrap_or(0);
    let mut mastering_display = None;
    let mut content_light = None;
    let mut dolby_vision = false;
    for sd in &s.side_data_list {
        let ty = sd.get("side_data_type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "Display Matrix" => {
                if let Some(r) = sd.get("rotation").and_then(json_f64) {
                    rotation = r.round() as i32;
                }
            }
            "Mastering display metadata" => mastering_display = mastering_display_param(sd),
            "Content light level metadata" => {
                let max_cll = sd.get("max_content").and_then(json_f64).unwrap_or(0.0) as u32;
                let max_fall = sd.get("max_average").and_then(json_f64).unwrap_or(0.0) as u32;
                content_light = Some((max_cll, max_fall));
            }
            t if t.starts_with("DOVI") || t.contains("Dolby Vision") => dolby_vision = true,
            _ => {}
        }
    }

    // Matroska keeps per-stream bitrates only as statistics tags.
    let bit_rate = [s.bit_rate.as_deref(), s.tags.get("BPS").map(String::as_str), s.tags.get("BPS-eng").map(String::as_str)]
        .into_iter()
        .map(parse_u64)
        .find(|b| *b > 0)
        .unwrap_or(0);
    StreamInfo {
        index: s.index,
        kind,
        codec: s.codec_name,
        bit_rate,
        width: s.width.unwrap_or(0),
        height: s.height.unwrap_or(0),
        pix_fmt: s.pix_fmt,
        fps,
        bit_depth,
        channels: s.channels.unwrap_or(0),
        rotation,
        color_transfer: s.color_transfer,
        color_primaries: s.color_primaries,
        color_space: s.color_space,
        attached_pic: s.disposition.get("attached_pic").copied().unwrap_or(0) != 0,
        mastering_display,
        content_light,
        dolby_vision,
        tags: s.tags,
    }
}

/// ffprobe prints mastering display values as rationals ("13250/50000"); SVT-AV1 wants
/// `G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)` with plain decimals.
fn mastering_display_param(sd: &serde_json::Value) -> Option<String> {
    let v = |k: &str| sd.get(k).and_then(json_f64);
    let (gx, gy, bx, by, rx, ry) =
        (v("green_x")?, v("green_y")?, v("blue_x")?, v("blue_y")?, v("red_x")?, v("red_y")?);
    let (wx, wy, lmax, lmin) =
        (v("white_point_x")?, v("white_point_y")?, v("max_luminance")?, v("min_luminance")?);
    Some(format!(
        "G({gx:.4},{gy:.4})B({bx:.4},{by:.4})R({rx:.4},{ry:.4})WP({wx:.4},{wy:.4})L({lmax:.4},{lmin:.4})"
    ))
}

/// A JSON number, or a string holding a number or "a/b" rational.
fn json_f64(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => {
            let r = parse_rational(Some(s));
            if r != 0.0 || s.trim() == "0" || s.starts_with("0/") { Some(r) } else { None }
        }
        _ => None,
    }
}

fn depth_from_pix_fmt(p: &str) -> u32 {
    if p.is_empty() {
        0
    } else if p.contains("p10") || p == "p010le" || p.contains("x2rgb10") {
        10
    } else if p.contains("p12") {
        12
    } else {
        8
    }
}

fn parse_f64(s: Option<&str>) -> f64 {
    s.and_then(|s| s.trim().parse::<f64>().ok()).filter(|f| f.is_finite() && *f >= 0.0).unwrap_or(0.0)
}

fn parse_u64(s: Option<&str>) -> u64 {
    s.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0)
}

/// "30000/1001" → 29.97; "0/0" or junk → 0.
pub(crate) fn parse_rational(s: Option<&str>) -> f64 {
    let Some(s) = s else { return 0.0 };
    let r = match s.split_once('/') {
        Some((a, b)) => {
            let (a, b) = (a.trim().parse::<f64>().unwrap_or(0.0), b.trim().parse::<f64>().unwrap_or(0.0));
            if b == 0.0 { 0.0 } else { a / b }
        }
        None => s.trim().parse::<f64>().unwrap_or(0.0),
    };
    if r.is_finite() { r } else { 0.0 }
}

/// Runs ffprobe on `path`.
pub fn probe(tools: &FfmpegTools, path: &Path) -> Result<ProbeInfo, String> {
    let mut args: Vec<std::ffi::OsString> = ["-v", "error", "-show_streams", "-show_format", "-show_chapters", "-of", "json"]
        .iter()
        .map(Into::into)
        .collect();
    args.push("-i".into());
    args.push(crate::path_arg(path));
    let out = run_capture(&tools.ffprobe, &args)?;
    if !out.success {
        return Err(format!("ffprobe failed: {}", out.stderr.trim()));
    }
    parse_probe_json(&out.stdout)
}

// ---- worth-it rules ---------------------------------------------------------------------

/// Shortest video worth re-encoding.
pub const MIN_DURATION_SECS: f64 = 5.0;
/// Below this bits-per-pixel the video is already compact, whatever the codec.
pub const MIN_BPP_ANY: f64 = 0.05;
/// HEVC / VP9 below this bits-per-pixel would gain too little from AV1.
pub const MIN_BPP_EFFICIENT_CODEC: f64 = 0.10;

/// Codecs that are at least as efficient as H.264 by a wide margin.
pub fn is_modern_codec(codec: &str) -> bool {
    matches!(codec, "hevc" | "vp9" | "av1" | "vvc")
}

const SEE_THROUGH: &str = "its see-through parts would be lost";

/// Whether the video can have see-through parts. The encoders used here have no place for them.
fn see_through(v: &StreamInfo) -> bool {
    let p = v.pix_fmt.as_str();
    ["yuva", "rgba", "bgra", "argb", "abgr", "gbrap", "ya8", "ya16", "ayuv", "vuya", "uyva"].iter().any(|a| p.starts_with(a))
        // VP8 and VP9 keep them in a second picture that only this tag tells of.
        || v.tags.iter().any(|(k, t)| k.eq_ignore_ascii_case("alpha_mode") && t.trim() != "0")
}

/// Structural-only checks used when the user explicitly opts in to encoding a video that would
/// otherwise be skipped (Dolby Vision, already compact/modern, short clip).
pub fn check_structural(info: &ProbeInfo) -> Result<(), String> {
    let Some(v) = info.video() else {
        return Err("no video stream".into());
    };
    if info.duration <= 0.0 {
        return Err("unknown duration (cannot verify the result)".into());
    }
    if v.width < 64 || v.height < 64 {
        return Err(format!("resolution too small ({}x{})", v.width, v.height));
    }
    if see_through(v) {
        return Err(SEE_THROUGH.into());
    }
    Ok(())
}

/// Basic checks every video preset requires before re-encoding.
pub fn check_basic(info: &ProbeInfo) -> Result<(), String> {
    let Some(v) = info.video() else {
        return Err("no video stream".into());
    };
    if info.duration > 0.0 && info.duration < MIN_DURATION_SECS {
        return Err(format!("too short ({:.1} s)", info.duration));
    }
    if info.duration <= 0.0 {
        return Err("unknown duration (cannot verify the result)".into());
    }
    if v.width < 64 || v.height < 64 {
        return Err(format!("resolution too small ({}x{})", v.width, v.height));
    }
    if see_through(v) {
        return Err(SEE_THROUGH.into());
    }
    if v.dolby_vision {
        return Err("Dolby Vision would be lost on re-encode".into());
    }
    Ok(())
}

/// Returns `Some(reason)` when the video is already too compact for AV1 re-encoding,
/// accounting for higher frame rates (>= 48 fps) that need more bits per pixel.
pub fn compact_reason_for_av1(info: &ProbeInfo) -> Option<String> {
    let v = info.video()?;
    if v.codec == "av1" {
        return Some("already AV1".into());
    }
    let bpp = info.bits_per_pixel();
    if bpp <= 0.0 {
        return None;
    }
    let (min_any, min_modern) = if v.fps >= 48.0 {
        (0.065, 0.12)
    } else {
        (MIN_BPP_ANY, MIN_BPP_EFFICIENT_CODEC)
    };
    if bpp < min_any {
        return Some(format!("already compact ({bpp:.3} bits/pixel)"));
    }
    if is_modern_codec(&v.codec) && bpp < min_modern {
        return Some(format!("already {} at a low bitrate ({bpp:.3} bits/pixel)", v.codec));
    }
    None
}

/// Returns `Err(reason)` when the file should be skipped as not worth re-encoding to AV1.
pub fn check_worth_it(info: &ProbeInfo) -> Result<(), String> {
    check_basic(info)?;
    if let Some(reason) = compact_reason_for_av1(info) {
        return Err(reason);
    }
    Ok(())
}
