//! Smart settings: what kind of video a file is, and the quality number that keeps it looking
//! the same. The best number differs a lot between videos of one kind, so a few short samples
//! are encoded and scored first; the kind gives the starting point and the size estimate.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::encode::{FfmpegTools, quiet_command, run_capture_cancel};
use super::presets::{self, PlanOptions};
use super::probe::{ProbeInfo, StreamInfo};
use super::{quality, segments};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum VideoKind {
    Phone,
    Screen,
    Game,
    Film,
    Animation,
    Hdr,
    #[default]
    Other,
}

impl VideoKind {
    pub const ALL: [VideoKind; 7] =
        [VideoKind::Phone, VideoKind::Screen, VideoKind::Game, VideoKind::Film, VideoKind::Animation, VideoKind::Hdr, VideoKind::Other];

    pub fn label(self) -> &'static str {
        match self {
            VideoKind::Phone => "Phone",
            VideoKind::Screen => "Screen",
            VideoKind::Game => "Game",
            VideoKind::Film => "Film",
            VideoKind::Animation => "Animation",
            VideoKind::Hdr => "HDR",
            VideoKind::Other => "General",
        }
    }
}

/// How much quality to give up for space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Quality {
    /// Looks the same as the original (VMAF 95).
    #[default]
    NearLossless,
    /// Softer when you look closely (VMAF 90).
    Smaller,
    /// This CRF/CQ, without trying samples.
    Fixed(u32),
}

/// What is chosen for one video besides the codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Tuning {
    pub kind: VideoKind,
    pub quality: Quality,
    /// Brings 45 fps and more down to about 30.
    pub lower_fps: bool,
}

/// The frame rate `fps` is lowered to: a whole fraction near 30, so motion stays even.
pub fn lowered_fps(fps: f64) -> Option<f64> {
    let n = (fps / 30.0).round();
    (fps >= 45.0 && fps.is_finite()).then(|| fps / n.max(2.0))
}

const PHONE_TAGS: [&str; 5] = ["com.android.", "com.apple.quicktime.make", "com.apple.quicktime.model", "make", "model"];
const SCREEN_WORDS: [&str; 5] = ["screen recording", "screen record", "screenrecord", "screencast", "screen capture"];
const GAME_WORDS: [&str; 7] = ["shadowplay", ".dvr", "geforce", "medal", "outplayed", "gameplay", "replays"];
const ANIMATION_WORDS: [&str; 4] = ["anime", "animation", "cartoon", "subsplease"];
const FILM_WORDS: [&str; 9] = ["movies", "films", "tv shows", "series", "bluray", "blu-ray", "web-dl", "webrip", "hdtv"];
const PHONE_NAMES: [&str; 7] = ["vid_", "vid-", "pxl_", "img_", "dji_", "mvi_", "whatsapp video"];

/// The kind the file's own data, its name and its folders tell. `Other` when they do not.
pub fn kind_of(path: &Path, info: Option<&ProbeInfo>) -> VideoKind {
    if info.and_then(ProbeInfo::video).is_some_and(StreamInfo::is_hdr) {
        return VideoKind::Hdr;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    // The nearest folders only: a drive's top folders say little about one file.
    let folders: Vec<String> = path.ancestors().skip(1).take(3).filter_map(|p| Some(p.file_name()?.to_string_lossy().to_lowercase())).collect();
    let says = |words: &[&str]| words.iter().any(|w| name.contains(w) || folders.iter().any(|f| f == w));
    if says(&SCREEN_WORDS) || folders.iter().any(|f| f == "screen recordings") {
        VideoKind::Screen
    } else if says(&GAME_WORDS) {
        VideoKind::Game
    } else if info.is_some_and(|i| i.tags.keys().any(|k| PHONE_TAGS.iter().any(|t| k.to_lowercase().starts_with(t))))
        || PHONE_NAMES.iter().any(|p| name.starts_with(p))
    {
        VideoKind::Phone
    } else if says(&ANIMATION_WORDS) {
        VideoKind::Animation
    } else if says(&FILM_WORDS) || info.is_some_and(|i| i.duration >= 3600.0 && i.video().is_some_and(|v| v.fps < 31.0)) {
        VideoKind::Film
    } else {
        VideoKind::Other
    }
}

/// Side lengths and count of the frames [`looks_like_screen`] reads.
const LOOK: (usize, usize, usize) = (320, 180, 4);

/// Whether the picture itself is a screen recording: large flat areas, hard edges, and most
/// of it unchanged half a second later. Decodes two seconds from the middle.
pub fn looks_like_screen(tools: &FfmpegTools, path: &Path, info: &ProbeInfo) -> bool {
    let (w, h, frames) = LOOK;
    let mut cmd = quiet_command(&tools.ffmpeg);
    cmd.args(["-v", "error", "-nostdin", "-ss", &format!("{:.2}", (info.duration / 2.0 - 1.0).max(0.0)), "-i"])
        .arg(crate::path_arg(path))
        .args(["-an", "-sn", "-vf", &format!("fps=2,scale={w}:{h}:flags=neighbor,format=gray")])
        .args(["-frames:v", &frames.to_string(), "-f", "rawvideo", "-"]);
    crate::cpu::output(&mut cmd).is_ok_and(|out| is_screen(&out.stdout, w, h))
}

fn is_screen(gray: &[u8], w: usize, h: usize) -> bool {
    let frames: Vec<&[u8]> = gray.chunks_exact(w * h).collect();
    if frames.len() < 2 {
        return false;
    }
    let steps = || frames.iter().flat_map(|f| f.chunks_exact(w)).flat_map(|row| row.windows(2)).map(|p| p[0].abs_diff(p[1]));
    let all = (frames.len() * h * (w - 1)) as f64;
    let flat = steps().filter(|&d| d <= 1).count() as f64 / all;
    let edges = steps().filter(|&d| d > 50).count() as f64 / all;
    let same = frames.windows(2).flat_map(|f| f[0].iter().zip(f[1])).filter(|(a, b)| a.abs_diff(**b) <= 2).count() as f64
        / ((frames.len() - 1) * w * h) as f64;
    flat >= 0.55 && edges >= 0.05 && same >= 0.6
}

/// What the samples showed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Found {
    /// Encode with this CRF/CQ.
    Use(u32),
    /// A file that still looks good would be this fraction of the original.
    LittleToGain(f64),
    /// Not even the best setting keeps the wanted quality.
    OutOfReach,
}

/// Sample length in seconds.
const SAMPLE: f64 = 2.0;
/// Encodes tried per sample before settling for the best number that was good enough so far.
const TRIES: usize = 4;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Encodes short samples of `input` and looks for the highest CRF/CQ that still reaches the
/// wanted quality. `Err`: no samples could be made or scored (or cancelled).
pub fn find_quality(
    tools: &FfmpegTools,
    input: &Path,
    info: &ProbeInfo,
    opts: &PlanOptions,
    tuning: Tuning,
    min_saving: f64,
    cancel: &AtomicBool,
) -> Result<Found, String> {
    let main = info.main_videos().next().ok_or("no video stream")?;
    let range = presets::quality_range(opts, main).ok_or("this encoder has no quality search")?;
    let dir = TempDir(std::env::temp_dir().join(format!("lostbyte-sample-{:016x}", segments::fnv(input.to_string_lossy().as_bytes()))));
    std::fs::create_dir_all(&dir.0).map_err(|e| e.to_string())?;
    let samples = cut_samples(tools, input, info, main, &dir.0, cancel)?;
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let source: u64 = samples.iter().map(|p| size(p)).sum();
    let alone = ProbeInfo { streams: vec![StreamInfo { index: 0, ..main.clone() }], ..info.clone() };
    // Scored at the full frame rate: the lower one compares other frames.
    let sample_opts = |q: u32| PlanOptions { crf: Some(q), lower_fps: false, ..*opts };
    let out = dir.0.join("out.mp4");
    let target = if tuning.quality == Quality::Smaller { 90.0 } else { 95.0 };
    let measure = |q: u32| -> Result<(f64, f64), String> {
        let (mut scores, mut bytes) = (Vec::new(), 0);
        for s in &samples {
            let args = presets::segment_args(s, &out, &alone, &sample_opts(q), None, u64::from(u32::MAX))?;
            let run = run_capture_cancel(&tools.ffmpeg, &args, cancel)?;
            if !run.success {
                return Err(format!("sample encode failed: {}", run.stderr.trim()));
            }
            bytes += size(&out);
            scores.push(score(tools, &out, s, main, target, opts.threads, cancel)?);
        }
        let mean = scores.iter().sum::<f64>() / scores.len() as f64;
        let worst = scores.iter().copied().fold(f64::INFINITY, f64::min);
        let ratio = bytes as f64 / source.max(1) as f64;
        // The samples are only the picture. Smaller sound can make the whole file worth it.
        Ok((mean.min(worst + 2.0), ratio.min(presets::whole_ratio(info, opts, ratio))))
    };
    let start = presets::start_quality(opts, main, tuning);
    settle(start, range, target, 1.0 - min_saving, measure)
}

/// Searches `range` from `start` for the highest number whose score reaches `target`.
/// `measure` gives (score, size ratio); both fall as the number grows. Only a number that was
/// measured and good enough is ever used, however many tries that takes.
fn settle(
    start: u32,
    (lo, hi): (u32, u32),
    target: f64,
    max_ratio: f64,
    mut measure: impl FnMut(u32) -> Result<(f64, f64), String>,
) -> Result<Found, String> {
    let (mut good, mut bad) = (None::<(u32, f64, f64)>, None::<(u32, f64)>);
    let mut q = start.clamp(lo, hi);
    let mut tries = 0;
    loop {
        let (score, ratio) = measure(q)?;
        tries += 1;
        if score >= target {
            good = Some((q, score, ratio));
        } else {
            bad = Some((q, score));
            if ratio >= max_ratio {
                return Ok(Found::LittleToGain(ratio));
            }
        }
        if tries >= TRIES && good.is_some() {
            break;
        }
        q = match (good, bad) {
            (Some(g), Some(b)) if b.0 - g.0 <= 2 => break,
            (Some(g), Some(b)) => {
                let at = f64::from(g.0) + f64::from(b.0 - g.0) * (g.1 - target) / (g.1 - b.1).max(0.01);
                (at.floor() as u32).clamp(g.0 + 1, b.0 - 1)
            }
            (Some(g), None) if g.0 == hi => break,
            (Some(g), None) => (g.0 + ((g.1 - target) * 1.5).clamp(4.0, 10.0) as u32).min(hi),
            (None, Some(b)) if b.0 > lo => b.0.saturating_sub(((target - b.1) * 1.5).clamp(3.0, 12.0) as u32).max(lo),
            (None, _) => break,
        };
    }
    match good {
        Some((_, _, ratio)) if ratio >= max_ratio => Ok(Found::LittleToGain(ratio)),
        Some((q, ..)) => Ok(Found::Use(q)),
        None => Ok(Found::OutOfReach),
    }
}

/// VMAF of `candidate`, corrected where it is known to be off. It marks grain and dark pictures
/// down although no difference shows, so a very high PSNR is good enough from five points lower.
/// And it hardly sees noisy phone videos lose their fine texture, so a low PSNR never is.
fn score(tools: &FfmpegTools, candidate: &Path, original: &Path, v: &StreamInfo, target: f64, threads: usize, cancel: &AtomicBool) -> Result<f64, String> {
    let (w, h) = (v.width - v.width % 2, v.height - v.height % 2);
    let vmaf = quality::vmaf_score(&tools.ffmpeg, candidate, original, w, h, threads, cancel)?;
    if vmaf < target - 5.0 {
        return Ok(vmaf);
    }
    Ok(corrected(vmaf, quality::psnr_cancel(&tools.ffmpeg, candidate, original, w, h, threads, cancel)?, target))
}

fn corrected(vmaf: f64, psnr: f64, target: f64) -> f64 {
    let (alike, floor) = if target >= 95.0 { (45.0, 35.0) } else { (42.0, 32.0) };
    if psnr >= alike {
        vmaf.max(target)
    } else if psnr < floor {
        vmaf.min(target - 2.0 * (floor - psnr))
    } else {
        vmaf
    }
}

/// Copies one to three short pieces of the main video, spread over the file, without
/// re-encoding, so their size tells the source's real bitrate there.
fn cut_samples(tools: &FfmpegTools, input: &Path, info: &ProbeInfo, main: &StreamInfo, dir: &Path, cancel: &AtomicBool) -> Result<Vec<PathBuf>, String> {
    let n = if info.duration < 8.0 { 1 } else if info.duration < 60.0 { 2 } else { 3 };
    let fps = if main.fps > 0.0 { main.fps } else { 30.0 };
    (0..n)
        .map(|i| {
            let at = (info.duration * (f64::from(i) + 0.5) / f64::from(n) - SAMPLE / 2.0).max(0.0);
            let out = dir.join(format!("{i}.mkv"));
            let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-v", "error", "-noautorotate", "-ss", &format!("{at:.3}"), "-i"].map(OsString::from).to_vec();
            a.push(crate::path_arg(input));
            a.extend(["-map", &format!("0:{}", main.index), "-c", "copy", "-frames:v", &format!("{:.0}", fps * SAMPLE), "-f", "matroska"].map(OsString::from));
            a.push(crate::path_arg(&out));
            let run = run_capture_cancel(&tools.ffmpeg, &a, cancel)?;
            if run.success { Ok(out) } else { Err(format!("could not cut a sample: {}", run.stderr.trim())) }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::probe::parse_probe_json;

    #[test]
    fn kinds_from_names_folders_and_tags() {
        let k = |p: &str| kind_of(Path::new(p), None);
        assert_eq!(k("C:/Users/a/Videos/Screen Recordings/x.mp4"), VideoKind::Screen);
        assert_eq!(k("C:/v/Valorant 2026.01.02 - 20.10.11.02.DVR.mp4"), VideoKind::Game);
        assert_eq!(k("D:/DCIM/VID_20260102_101112.mp4"), VideoKind::Phone);
        assert_eq!(k("D:/Movies/Heat (1995)/Heat.mkv"), VideoKind::Film);
        assert_eq!(k("D:/Anime/Show/01.mkv"), VideoKind::Animation);
        assert_eq!(k("D:/work/intro.mp4"), VideoKind::Other);
        let hdr = parse_probe_json(include_str!("fixtures/mkv_hevc_hdr.json")).unwrap();
        assert_eq!(kind_of(Path::new("D:/Movies/a.mkv"), Some(&hdr)), VideoKind::Hdr);
    }

    #[test]
    fn frame_rates_halve_evenly() {
        assert_eq!(lowered_fps(60.0), Some(30.0));
        assert_eq!(lowered_fps(50.0), Some(25.0));
        assert_eq!(lowered_fps(120.0), Some(30.0));
        assert_eq!([lowered_fps(30.0), lowered_fps(24.0), lowered_fps(0.0)], [None; 3]);
    }

    #[test]
    fn a_still_page_of_text_is_a_screen_and_noise_is_not() {
        let (w, h) = (320, 180);
        let page: Vec<u8> = (0..w * h).map(|i| if i % w % 16 == 3 { 20 } else { 240 }).collect();
        assert!(is_screen(&[page.clone(), page].concat(), w, h));
        let noise: Vec<u8> = (0..2 * w * h).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        assert!(!is_screen(&noise, w, h));
        assert!(!is_screen(&[], w, h));
    }

    #[test]
    fn psnr_corrects_vmaf_at_both_ends() {
        assert_eq!(corrected(92.0, 46.0, 95.0), 95.0, "dark and grainy, but no difference shows");
        assert_eq!(corrected(98.0, 34.0, 95.0), 93.0, "noisy: the texture is gone");
        assert_eq!(corrected(96.0, 40.0, 95.0), 96.0);
        assert_eq!(corrected(92.0, 34.0, 90.0), 92.0);
    }

    #[test]
    fn the_search_lands_on_the_highest_number_that_is_good_enough() {
        // Score falls one point per step from 100 at 20: 95 is reached at 25.
        let run = |start, size: f64| {
            settle(start, (18, 55), 95.0, 0.9, |q| Ok((120.0 - f64::from(q), size * 0.9f64.powi(q as i32 - 20)))).unwrap()
        };
        for start in [18, 30, 45] {
            assert!(matches!(run(start, 0.8), Found::Use(23..=25)), "{start}: {:?}", run(start, 0.8));
        }
        assert!(matches!(run(30, 4.0), Found::LittleToGain(_)));
    }

    #[test]
    fn the_search_never_uses_a_number_that_was_not_good_enough() {
        // Just under the target down to 31: four small steps are not enough.
        let near = |q: u32| Ok((if q > 30 { 94.9 } else { 95.5 }, 0.5));
        assert_eq!(settle(43, (18, 55), 95.0, 0.9, near), Ok(Found::Use(28)));
        assert_eq!(settle(43, (18, 55), 95.0, 0.9, |_| Ok((94.0, 0.5))), Ok(Found::OutOfReach));
    }
}
