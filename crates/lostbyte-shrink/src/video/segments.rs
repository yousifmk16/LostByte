//! Resumable video encodes. The main video is encoded in segments of a few minutes, cut on
//! the source's keyframes; each finished segment is kept in a work folder (next to the
//! journal) with a manifest, so a stopped encode picks up at the first missing segment.
//! When every segment is there they are joined without re-encoding (FFmpeg's concat
//! demuxer, `-c copy`) with the other streams of the original (audio encoded in one pass,
//! so the sound has no seams), and the joined file is checked at every seam.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::encode::{self, EncodeError, FfmpegTools, Progress, run_capture_cancel};
use super::presets::{self, PlanOptions};
use super::probe::ProbeInfo;

/// The manifest file in a work folder.
pub const MANIFEST: &str = "segments.json";
/// Share of the progress bar the segments take; the join is the rest.
const ENCODE_SHARE: f64 = 0.98;
/// Largest gap allowed between two audio packets of the joined file.
const AUDIO_GAP: f64 = 0.1;

/// The work folder for `input` under `root` (one per file; the manifest says which).
pub fn work_dir(root: &Path, input: &Path) -> PathBuf {
    let abs = crate::path_arg(input);
    root.join(format!("{:016x}", fnv(abs.to_string_lossy().to_lowercase().as_bytes())))
}

/// FNV-1a, for stable folder names and settings keys.
pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// One piece of the main video.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    /// Where the encode seeks to, in seconds from the start of the file (`None`: the start).
    pub seek: Option<f64>,
    /// Source time this segment covers up to the next one's first frame; 0 for the last.
    pub span: f64,
    pub frames: u64,
    pub done: bool,
}

/// What a work folder holds: which file and settings, and the segments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub source: PathBuf,
    pub size: u64,
    /// Modification time of the source, nanoseconds since 1970.
    pub modified: u64,
    /// Fingerprint of the encode settings; other settings start over.
    pub key: String,
    /// The video's start after the file's start, in seconds (kept when joining).
    pub offset: f64,
    /// Thread-neutral encoder args used for completed segments, enabling cross-update resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_args: Option<Vec<String>>,
    /// Codec family (`"av1"`, `"hevc"`, `"h264"`) corresponding to `encoder_args`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_family: Option<String>,
    pub segments: Vec<Segment>,
}

impl Manifest {
    pub fn kept(&self) -> usize {
        self.segments.iter().filter(|s| s.done).count()
    }

    /// The frames of the whole video, as they were listed for the plan.
    fn frames(&self) -> u64 {
        self.segments.iter().map(|s| s.frames).sum()
    }

    pub fn load(dir: &Path) -> Option<Manifest> {
        serde_json::from_slice(&fs::read(dir.join(MANIFEST)).ok()?).ok()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let tmp = dir.join(format!("{MANIFEST}.tmp"));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(self).map_err(io::Error::other)?)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dir.join(MANIFEST))
    }
}

/// `(pts seconds, keyframe)` of each video packet, from ffprobe's CSV
/// (`pts_time,flags`). `None` when a timestamp is missing.
pub fn parse_packets(csv: &str) -> Option<Vec<(f64, bool)>> {
    csv.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (pts, flags) = l.split_once(',').unwrap_or((l, ""));
            let pts: f64 = pts.trim().parse().ok().filter(|p: &f64| p.is_finite())?;
            Some((pts, flags.trim().starts_with('K')))
        })
        .collect()
}

/// Cuts the video into segments of at least `every` seconds, each starting on a keyframe.
/// `format_start` is the file's start time (FFmpeg seeks relative to it). Empty when there
/// would be fewer than two segments.
pub fn plan_segments(packets: &[(f64, bool)], every: f64, format_start: f64) -> Vec<Segment> {
    if packets.is_empty() || every <= 0.0 {
        return Vec::new();
    }
    let mut pts: Vec<f64> = packets.iter().map(|p| p.0).collect();
    pts.sort_by(f64::total_cmp);
    let first = pts[0];
    // Seek half the smallest frame gap early, so rounding never drops the keyframe itself.
    let gap = pts.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 1e-7).fold(f64::INFINITY, f64::min);
    let half = if gap.is_finite() { gap / 2.0 } else { 0.0 };
    let mut keys: Vec<f64> = packets.iter().filter(|p| p.1).map(|p| p.0).collect();
    keys.sort_by(f64::total_cmp);
    let mut cuts: Vec<f64> = Vec::new();
    for k in keys {
        let last = cuts.last().copied().unwrap_or(first);
        if k >= last + every && k > first {
            cuts.push(k);
        }
    }
    if cuts.is_empty() {
        return Vec::new();
    }
    let mut segments = Vec::with_capacity(cuts.len() + 1);
    let bounds: Vec<f64> = std::iter::once(f64::NEG_INFINITY).chain(cuts.iter().copied()).collect();
    for (i, &lo) in bounds.iter().enumerate() {
        let hi = bounds.get(i + 1).copied().unwrap_or(f64::INFINITY);
        let frames = pts.iter().filter(|&&p| p >= lo && p < hi).count() as u64;
        let begin = if i == 0 { first } else { lo };
        segments.push(Segment {
            seek: (i > 0).then(|| (lo - format_start - half).max(0.0)),
            span: if hi.is_finite() { hi - begin } else { 0.0 },
            frames,
            done: false,
        });
    }
    if segments.iter().any(|s| s.frames == 0) {
        return Vec::new();
    }
    segments
}

/// The concat demuxer's list: every segment with the source time it covers, so the joined
/// timeline matches the original's frame for frame.
pub fn concat_list(files: &[PathBuf], segments: &[Segment]) -> String {
    let mut out = String::from("ffconcat version 1.0\n");
    for (f, s) in files.iter().zip(segments) {
        let p = crate::path_arg(f).to_string_lossy().replace('\'', r"'\''");
        out.push_str(&format!("file '{p}'\n"));
        if s.span > 0.0 {
            out.push_str(&format!("duration {:.6}\n", s.span));
        }
    }
    out
}

/// Why a segmented encode did not produce the output.
#[derive(Debug, Clone, PartialEq)]
pub enum SegError {
    /// Stopped or cancelled; finished segments stay in the work folder.
    Cancelled,
    /// The encode itself failed; the file is left alone.
    Failed(String),
    /// This file cannot be done in segments; encode it in one go instead.
    Fallback(String),
}

/// Callbacks and limits of one segmented encode.
pub struct Run<'a> {
    pub tools: &'a FfmpegTools,
    pub opts: PlanOptions,
    /// `VideoConfig::threads`: 0 = each segment follows the live CPU limit.
    pub fixed_threads: usize,
    pub every: f64,
    pub stall_timeout: Duration,
    pub on_progress: &'a dyn Fn(Progress),
    /// (segments kept, segments in all), after the plan and after each segment.
    pub on_segments: &'a dyn Fn(usize, usize),
    pub cancel: &'a AtomicBool,
}

fn modified_nanos(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

fn probe_lines(tools: &FfmpegTools, args: &[&str], file: &Path, cancel: &AtomicBool) -> Result<String, String> {
    let mut a: Vec<OsString> = ["-v", "error"].iter().chain(args).map(Into::into).collect();
    a.push(crate::path_arg(file));
    let out = run_capture_cancel(&tools.ffprobe, &a, cancel)?;
    if !out.success {
        return Err(format!("ffprobe failed: {}", out.stderr.trim()));
    }
    Ok(out.stdout)
}

/// Video packets counted in `file` (its first non-cover video stream).
pub(crate) fn count_frames(tools: &FfmpegTools, file: &Path, cancel: &AtomicBool) -> Result<u64, String> {
    let out = probe_lines(tools, &["-select_streams", "V:0", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"], file, cancel)?;
    out.trim().trim_end_matches(',').parse().map_err(|_| format!("cannot count frames: {}", out.trim()))
}

/// Reads the main video of `input` from start to end and counts its frames. The plan relies on
/// a list from ffprobe, which is short without a word when reading fails near the end; every
/// segment is then cut to that list, and all later checks compare with it.
fn read_through(run: &Run<'_>, input: &Path, info: &ProbeInfo) -> Result<u64, SegError> {
    let index = info.main_videos().next().ok_or_else(|| SegError::Fallback("no video stream".into()))?.index;
    let map = format!("0:{index}");
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-i"].map(Into::into).to_vec();
    args.push(crate::path_arg(input));
    args.extend(["-map", &map, "-copyinkf:0", "-c", "copy", "-f", "null", "-"].map(OsString::from));
    let out = run_capture_cancel(&run.tools.ffmpeg, &args, run.cancel);
    if run.cancel.load(Ordering::Relaxed) {
        return Err(SegError::Cancelled);
    }
    let out = out.map_err(SegError::Fallback)?;
    if let Some(why) = encode::unread_input(&out.stderr) {
        return Err(SegError::Failed(why));
    }
    let frames = out.stdout.lines().rev().find_map(|l| l.trim().strip_prefix("frame=")?.trim().parse().ok());
    frames.filter(|_| out.success).ok_or_else(|| SegError::Fallback("cannot count the frames".into()))
}

fn max_audio_gap(tools: &FfmpegTools, file: &Path, cancel: &AtomicBool) -> Result<f64, String> {
    let audio = match probe_lines(tools, &["-select_streams", "a", "-show_entries", "packet=stream_index,pts_time,duration_time", "-of", "csv=p=0"], file, cancel) {
        Ok(a) => a,
        Err(_) if cancel.load(Ordering::Relaxed) => return Err("cancelled".into()),
        Err(_) => return Ok(0.0),
    };
    let mut ends: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let mut worst = 0.0f64;
    for line in audio.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split(',');
        let stream = parts.next().unwrap_or_default().to_string();
        let Some(pts) = parts.next().and_then(|p| p.trim().parse::<f64>().ok()) else { continue };
        let dur = parts.next().and_then(|p| p.trim().parse::<f64>().ok()).unwrap_or(0.0);
        if let Some(&end) = ends.get(&stream) {
            worst = worst.max(pts - end);
        }
        ends.insert(stream, pts + dur);
    }
    Ok(worst)
}

/// Checks the joined file at every seam: `frames` video frames (give or take `frame_tol`) with
/// decode times that always increase, and audio with no steps back and no gaps bigger than
/// `source` has.
pub(crate) fn check_seams(
    tools: &FfmpegTools,
    source: Option<&Path>,
    file: &Path,
    frames: u64,
    frame_tol: u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let video = probe_lines(tools, &["-select_streams", "V:0", "-show_entries", "packet=pts_time,dts_time", "-of", "csv=p=0"], file, cancel)?;
    let mut n = 0u64;
    let mut last_dts: Option<f64> = None;
    let mut pts_only: Vec<f64> = Vec::new();
    for line in video.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split(',');
        let pts = parts.next().and_then(|p| p.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
        let dts = parts.next().and_then(|p| p.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
        if let Some(dts) = dts {
            if last_dts.is_some_and(|l| dts <= l) {
                return Err(format!("video timestamps go back at {dts:.3} s"));
            }
            last_dts = Some(dts);
        } else if let Some(pts) = pts {
            // When the container omits DTS, B-frame PTS can be out of packet order; check after sorting.
            pts_only.push(pts);
        } else {
            return Err("a video frame has no timestamp".into());
        }
        n += 1;
    }
    if !pts_only.is_empty() {
        pts_only.sort_by(f64::total_cmp);
        if let Some(w) = pts_only.windows(2).find(|w| w[1] <= w[0]) {
            return Err(format!("video timestamps repeat at {:.3} s", w[1]));
        }
    }
    if n.abs_diff(frames) > frame_tol {
        return Err(format!("joined video has {n} frames, the original {frames}"));
    }
    let audio = probe_lines(tools, &["-select_streams", "a", "-show_entries", "packet=stream_index,pts_time,duration_time", "-of", "csv=p=0"], file, cancel)?;
    let mut ends: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let mut source_gap: Option<f64> = None;
    for line in audio.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split(',');
        let stream = parts.next().unwrap_or_default().to_string();
        let Some(pts) = parts.next().and_then(|p| p.trim().parse::<f64>().ok()) else { continue };
        let dur = parts.next().and_then(|p| p.trim().parse::<f64>().ok()).unwrap_or(0.0);
        if let Some(&end) = ends.get(&stream) {
            if pts + 1e-3 < end - dur.max(0.0) {
                return Err(format!("audio timestamps go back at {pts:.3} s"));
            }
            let gap = pts - end;
            if gap > AUDIO_GAP {
                let allowed = match source_gap {
                    Some(g) => g,
                    None => {
                        let g = match source {
                            Some(s) => max_audio_gap(tools, s, cancel)?,
                            None => 0.0,
                        }
                        .max(AUDIO_GAP);
                        source_gap = Some(g);
                        g
                    }
                };
                if gap > allowed + 0.05 {
                    return Err(format!("audio has a {:.0} ms gap at {end:.3} s", gap * 1000.0));
                }
            }
        }
        ends.insert(stream, pts + dur);
    }
    Ok(())
}

/// Encodes `input` to `output` in segments kept under `root`. On success the work folder
/// still holds the segments; the caller removes it once the file is swapped in.
pub fn encode(run: &Run<'_>, input: &Path, output: &Path, info: &ProbeInfo, root: &Path) -> Result<(), SegError> {
    let dir = work_dir(root, input);
    let meta = fs::metadata(input).map_err(|e| SegError::Failed(format!("cannot read the file: {e}")))?;
    let key = {
        let key_opts = PlanOptions { threads: 0, ..run.opts };
        let args = presets::segment_args(input, Path::new("out"), info, &key_opts, None, 0).map_err(SegError::Fallback)?;
        let text: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        format!("{:016x}-{}", fnv(text.join("\u{1f}").as_bytes()), run.every)
    };
    let source = PathBuf::from(crate::path_arg(input));
    let family = run.opts.preset.codec().name();
    let frames = read_through(run, input, info)?;
    // Versions before 1.0 could keep a list that is too short.
    let whole = |m: &Manifest| m.frames() >= frames;
    let mut manifest = match Manifest::load(&dir).filter(|m| can_reuse_manifest(m, &source, &meta, &key, family) && whole(m)) {
        Some(m) => m,
        None => {
            let _ = fs::remove_dir_all(&dir);
            let m = plan(run, input, info, &meta, source, key.clone())?;
            if !whole(&m) {
                return Err(SegError::Failed(format!("stopped, only {} of the {frames} frames could be listed", m.frames())));
            }
            fs::create_dir_all(&dir).and_then(|()| m.save(&dir)).map_err(|e| SegError::Fallback(format!("cannot use the work folder: {e}")))?;
            m
        }
    };
    let use_saved_encoder = manifest.key != key;
    let total = manifest.segments.len();
    (run.on_segments)(manifest.kept(), total);
    let file = |i: usize| dir.join(format!("seg-{i:04}.mp4"));
    let length = |s: &Segment| if s.span > 0.0 { s.span } else { (info.duration - s.seek.unwrap_or(0.0)).max(0.0) };
    let duration = info.duration.max(1e-3);

    for i in 0..total {
        if manifest.segments[i].done && file(i).is_file() {
            continue;
        }
        manifest.segments[i].done = false;
        if run.cancel.load(Ordering::Relaxed) {
            return Err(SegError::Cancelled);
        }
        let seg = manifest.segments[i].clone();
        let part = dir.join(format!("seg-{i:04}.part"));
        let _ = fs::remove_file(&part);
        // The CPU limit may have changed since the last segment.
        let threads = match run.fixed_threads {
            0 => crate::cpu::current().map_or(0, |l| l.child_threads()),
            n => n,
        };
        let opts = PlanOptions { threads, ..run.opts };
        let args = if use_saved_encoder
            && let Some(enc) = manifest.encoder_args.as_deref()
        {
            presets::segment_args_with_encoder(input, &part, info, threads, seg.seek, seg.frames, enc)
        } else {
            presets::segment_args(input, &part, info, &opts, seg.seek, seg.frames)
        }
        .map_err(SegError::Fallback)?;
        let before: f64 = manifest.segments.iter().filter(|s| s.done).map(length).sum();
        let report = |p: Progress| {
            let out_time = before + p.out_time.min(length(&seg));
            let f = (out_time / duration).clamp(0.0, 1.0) * ENCODE_SHARE;
            (run.on_progress)(Progress { fraction: f, out_time, done: false, ..p });
        };
        let result = encode::run_ffmpeg(&run.tools.ffmpeg, &args, length(&seg), &report, run.cancel, run.stall_timeout, run.fixed_threads);
        match result {
            Ok(()) => {}
            Err(EncodeError::Cancelled) => {
                let _ = fs::remove_file(&part);
                return Err(SegError::Cancelled);
            }
            Err(EncodeError::Stalled(d)) => {
                let _ = fs::remove_file(&part);
                return Err(SegError::Fallback(format!("segment {} stalled after {} s", i + 1, d.as_secs())));
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(SegError::Failed(e.to_string()));
            }
        }
        let got = count_frames(run.tools, &part, run.cancel).map_err(|e| {
            let _ = fs::remove_file(&part);
            if run.cancel.load(Ordering::Relaxed) { SegError::Cancelled } else { SegError::Fallback(e) }
        })?;
        if got == 0 || got.abs_diff(seg.frames) > 4 {
            let _ = fs::remove_file(&part);
            return Err(SegError::Fallback(format!("segment {} has {got} frames, expected {}", i + 1, seg.frames)));
        }
        fs::rename(&part, file(i)).map_err(|e| SegError::Failed(format!("cannot keep segment {}: {e}", i + 1)))?;
        manifest.segments[i].done = true;
        manifest.save(&dir).map_err(|e| SegError::Failed(format!("cannot save the segment list: {e}")))?;
        (run.on_segments)(manifest.kept(), total);
    }

    let files: Vec<PathBuf> = (0..total).map(file).collect();
    let list = dir.join("join.ffconcat");
    fs::write(&list, concat_list(&files, &manifest.segments)).map_err(|e| SegError::Failed(format!("cannot write the join list: {e}")))?;
    let plan = presets::join_args(&list, input, output, info, &run.opts, manifest.offset).map_err(SegError::Fallback)?;
    let report = |p: Progress| {
        (run.on_progress)(Progress { fraction: ENCODE_SHARE + p.fraction * (1.0 - ENCODE_SHARE), done: false, ..p });
    };
    let result = encode::run_ffmpeg(&run.tools.ffmpeg, &plan.args, info.duration, &report, run.cancel, run.stall_timeout, run.fixed_threads);
    let fail = |e: SegError| {
        let _ = fs::remove_file(output);
        Err(e)
    };
    match result {
        Ok(()) => {}
        Err(EncodeError::Cancelled) => return fail(SegError::Cancelled),
        Err(e) => return fail(SegError::Fallback(format!("joining the segments failed: {e}"))),
    }
    let frames = manifest.frames();
    let frame_tol = (total as u64).saturating_mul(4).max(4);
    if let Err(e) = check_seams(run.tools, Some(input), output, frames, frame_tol, run.cancel) {
        return fail(if run.cancel.load(Ordering::Relaxed) {
            SegError::Cancelled
        } else {
            SegError::Fallback(format!("the joined video did not pass the seam check: {e}"))
        });
    }
    (run.on_progress)(Progress { fraction: 1.0, out_time: info.duration, speed: None, done: true });
    Ok(())
}

fn can_reuse_manifest(m: &Manifest, source: &Path, meta: &fs::Metadata, key: &str, family: &str) -> bool {
    if m.source != source || m.size != meta.len() || m.modified != modified_nanos(meta) {
        return false;
    }
    if m.key == key {
        return true;
    }
    // Cross-update resume: keep completed segments only if we know the exact encoder args
    // that produced them and they belong to the same codec family.
    m.kept() > 0 && m.encoder_args.is_some() && m.preset_family.as_deref() == Some(family)
}

fn plan(run: &Run<'_>, input: &Path, info: &ProbeInfo, meta: &fs::Metadata, source: PathBuf, key: String) -> Result<Manifest, SegError> {
    let main = info.main_videos().next().ok_or_else(|| SegError::Fallback("no video stream".into()))?;
    let index = main.index.to_string();
    let csv = probe_lines(run.tools, &["-select_streams", &index, "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"], input, run.cancel)
        .map_err(|e| if run.cancel.load(Ordering::Relaxed) { SegError::Cancelled } else { SegError::Fallback(e) })?;
    let packets = parse_packets(&csv).ok_or_else(|| SegError::Fallback("some video frames have no timestamp".into()))?;
    let start = match probe_lines(run.tools, &["-show_entries", "format=start_time", "-of", "csv=p=0"], input, run.cancel) {
        Ok(s) => s.trim().trim_end_matches(',').parse::<f64>().unwrap_or(0.0),
        Err(_) if run.cancel.load(Ordering::Relaxed) => return Err(SegError::Cancelled),
        Err(_) => 0.0,
    };
    let segments = plan_segments(&packets, run.every, start);
    if segments.is_empty() {
        return Err(SegError::Fallback("too few keyframes to split".into()));
    }
    let first = packets.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let encoder_args = presets::segment_encoder_args(info, &run.opts).ok();
    let preset_family = Some(run.opts.preset.codec().name().to_string());
    Ok(Manifest {
        source,
        size: meta.len(),
        modified: modified_nanos(meta),
        key,
        offset: (first - start).max(0.0),
        encoder_args,
        preset_family,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_parse_and_reject_missing_times() {
        let p = parse_packets("0.000000,K__\n0.100100,___\n0.033367,___\n\n").unwrap();
        assert_eq!(p, vec![(0.0, true), (0.1001, false), (0.033367, false)]);
        assert!(parse_packets("N/A,K__\n").is_none());
    }

    #[test]
    fn segments_start_on_keyframes_and_cover_every_frame() {
        // 30 fps, a keyframe every 2 s, 20 s long, B-frames out of order within each GOP.
        let mut packets = Vec::new();
        for gop in 0..10 {
            let base = gop * 60;
            packets.push((f64::from(base) / 30.0, true));
            for f in 1..60 {
                let f = if f % 2 == 1 && f < 59 { f + 1 } else if f % 2 == 0 { f - 1 } else { f };
                packets.push((f64::from(base + f) / 30.0, false));
            }
        }
        let segs = plan_segments(&packets, 5.0, 0.0);
        assert_eq!(segs.len(), 4, "{segs:?}");
        assert_eq!(segs.iter().map(|s| s.frames).sum::<u64>(), 600);
        assert_eq!(segs[0].seek, None);
        assert_eq!(segs[0].frames, 180);
        assert!((segs[0].span - 6.0).abs() < 1e-9);
        let seek = segs[1].seek.unwrap();
        assert!(seek < 6.0 && seek > 6.0 - 1.0 / 30.0, "{seek}");
        assert_eq!(segs[3].span, 0.0);
        assert_eq!(segs[3].frames, 60);
        // Seeks are relative to the file's start time.
        let shifted: Vec<(f64, bool)> = packets.iter().map(|&(p, k)| (p + 1.5, k)).collect();
        let s2 = plan_segments(&shifted, 5.0, 1.5);
        assert!((s2[1].seek.unwrap() - seek).abs() < 1e-9);
    }

    #[test]
    fn too_short_or_no_keyframes_means_one_piece() {
        let packets: Vec<(f64, bool)> = (0..300).map(|i| (f64::from(i) / 30.0, i == 0)).collect();
        assert!(plan_segments(&packets, 2.0, 0.0).is_empty());
        assert!(plan_segments(&packets, 0.0, 0.0).is_empty());
        assert!(plan_segments(&[], 2.0, 0.0).is_empty());
    }

    #[test]
    fn concat_list_quotes_and_spans() {
        let segs = vec![
            Segment { seek: None, span: 6.0, frames: 1, done: true },
            Segment { seek: Some(5.98), span: 0.0, frames: 1, done: true },
        ];
        let list = concat_list(&[PathBuf::from("/w/it's/seg-0000.mp4"), PathBuf::from("/w/seg-0001.mp4")], &segs);
        assert!(list.contains(r"it'\''s"), "{list}");
        assert!(list.contains("duration 6.000000"));
        assert_eq!(list.matches("duration").count(), 1);
    }

    #[test]
    fn work_dirs_are_per_file() {
        let root = Path::new("/w");
        assert_eq!(work_dir(root, Path::new("/v/a.mp4")), work_dir(root, Path::new("/v/A.MP4")));
        assert_ne!(work_dir(root, Path::new("/v/a.mp4")), work_dir(root, Path::new("/v/b.mp4")));
    }

    #[test]
    fn manifest_reuse_preserves_matching_family_and_rejects_legacy_or_other_codec() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("movie.mp4");
        fs::write(&src, b"12345").unwrap();
        let meta = fs::metadata(&src).unwrap();
        let base = Manifest {
            source: src.clone(),
            size: meta.len(),
            modified: modified_nanos(&meta),
            key: "old-key".into(),
            offset: 0.0,
            encoder_args: Some(vec!["-c:0".into(), "libsvtav1".into(), "-svtav1-params:0".into(), "tune=2".into()]),
            preset_family: Some("av1".into()),
            segments: vec![
                Segment { seek: None, span: 10.0, frames: 300, done: true },
                Segment { seek: Some(9.98), span: 0.0, frames: 300, done: false },
            ],
        };
        assert!(can_reuse_manifest(&base, &src, &meta, "new-key", "av1"));
        assert!(!can_reuse_manifest(&base, &src, &meta, "new-key", "hevc"));

        let legacy = Manifest { encoder_args: None, preset_family: None, ..base.clone() };
        assert!(!can_reuse_manifest(&legacy, &src, &meta, "new-key", "av1"));
        assert!(can_reuse_manifest(&legacy, &src, &meta, "old-key", "av1"));

        let info = super::super::probe::ProbeInfo {
            duration: 20.0,
            size: 1000,
            bit_rate: 400,
            format_name: "mp4".into(),
            streams: vec![super::super::probe::StreamInfo {
                index: 0,
                kind: super::super::probe::StreamKind::Video,
                codec: "h264".into(),
                bit_rate: 0,
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p".into(),
                fps: 30.0,
                bit_depth: 8,
                channels: 0,
                rotation: 0,
                color_transfer: String::new(),
                color_primaries: String::new(),
                color_space: String::new(),
                attached_pic: false,
                mastering_display: None,
                content_light: None,
                dolby_vision: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };
        let args = presets::segment_args_with_encoder(
            &src,
            &dir.path().join("out.mp4"),
            &info,
            4,
            Some(9.98),
            300,
            base.encoder_args.as_deref().unwrap(),
        )
        .unwrap();
        let joined: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let idx = joined.iter().position(|x| x == "-svtav1-params:0").unwrap();
        assert_eq!(joined[idx + 1], "tune=2:lp=3");
    }
}
