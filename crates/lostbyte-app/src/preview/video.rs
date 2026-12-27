//! Videos: ffmpeg (the same LGPL sidecar the shrinker uses) decodes frames at preview size to
//! raw RGBA on a pipe; frames go to the window as they come, paced to their timestamps.
//! Their sound goes through `audio`.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use lostbyte_shrink::video::FfmpegTools;

use super::Pixels;
use super::audio::Gate;

/// Highest frame rate the preview plays at.
pub const MAX_FPS: f64 = 30.0;

/// Lowest one: a slide show with a picture every ten seconds must still stop when asked, as a
/// file that is being played cannot be deleted.
pub const MIN_FPS: f64 = 2.0;

/// What a media file holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Info {
    /// In seconds; 0 when the file does not say.
    pub duration: f64,
    /// The moving picture; `None` for a file with sound only.
    pub picture: Option<Picture>,
    pub sound: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture {
    /// Upright size (rotation applied).
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

pub fn tools() -> Option<&'static FfmpegTools> {
    static TOOLS: OnceLock<Option<FfmpegTools>> = OnceLock::new();
    TOOLS.get_or_init(|| FfmpegTools::locate(None)).as_ref()
}

pub fn probe(tools: &FfmpegTools, path: &Path) -> Result<Info, String> {
    let p = lostbyte_shrink::video::probe::probe(tools, path)?;
    let sound = p.audios().next().is_some();
    let picture = p.video().map(|v| {
        let turned = v.rotation.rem_euclid(180) == 90;
        let (width, height) = if turned { (v.height, v.width) } else { (v.width, v.height) };
        Picture { width, height, fps: if v.fps > 0.0 { v.fps } else { 25.0 } }
    });
    match picture {
        None if !sound => Err("it has no picture or sound".into()),
        Some(p) if p.width == 0 || p.height == 0 => Err("the video has no picture size".into()),
        _ => Ok(Info { duration: p.duration.max(0.0), picture, sound }),
    }
}

/// The start of every ffmpeg command line: quiet, reading `path` from `start` seconds.
pub fn input_args(path: &Path, start: f64) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-loglevel", "error", "-nostdin"].iter().map(OsString::from).collect();
    if start > 0.0 {
        a.push("-ss".into());
        a.push(format!("{start:.3}").into());
    }
    a.push("-i".into());
    a.push(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).into_os_string());
    a
}

/// A running ffmpeg that writes to `out`; ended when dropped, so the file is let go.
pub struct Decoder {
    child: Child,
    pub out: ChildStdout,
}

impl Decoder {
    pub fn start(tools: &FfmpegTools, args: &[OsString]) -> Result<Self, String> {
        let mut cmd = Command::new(&tools.ffmpeg);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        }
        let mut child = cmd.spawn().map_err(|e| format!("could not start ffmpeg: {e}"))?;
        let out = child.stdout.take().ok_or("no ffmpeg output")?;
        Ok(Decoder { child, out })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Frame size for a `w`×`h` video inside a `max`×`max` box: same shape, even sides, never larger.
pub fn out_size(w: u32, h: u32, max: u32) -> (u32, u32) {
    let scale = (f64::from(max) / f64::from(w.max(h).max(1))).min(1.0);
    let even = |x: f64| ((x.round() as u32) / 2 * 2).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

/// The ffmpeg command line: from `start` seconds, frames of `size` as raw RGBA on stdout at
/// `fps`, only `frames` of them when given. Sound, subtitles and data are left out.
pub fn args(path: &Path, start: f64, size: (u32, u32), fps: f64, frames: Option<u32>) -> Vec<OsString> {
    let mut a = input_args(path, start);
    // The capital V leaves out cover art, which can come before the video.
    for s in ["-map", "0:V:0", "-an", "-sn", "-dn"] {
        a.push(s.into());
    }
    a.push("-vf".into());
    a.push(format!("fps={fps:.3},scale={}:{}:flags=bilinear", size.0, size.1).into());
    if let Some(n) = frames {
        a.push("-frames:v".into());
        a.push(n.to_string().into());
    }
    for s in ["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"] {
        a.push(s.into());
    }
    a
}

/// What to decode: from `start` seconds, frames of `size` at `fps`; only `frames` of them
/// when given; `paced`: at playback speed, from when `gate` opens.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub start: f64,
    pub size: (u32, u32),
    pub fps: f64,
    pub frames: Option<u32>,
    pub paced: bool,
    pub gate: Option<&'a Gate>,
}

/// Decodes `r` and calls `on_frame(pixels, time)` for each frame until the video ends, the
/// frames asked for were sent, `stop` is set or `on_frame` returns false. Returns how many
/// frames were sent.
pub fn stream(
    tools: &FfmpegTools,
    path: &Path,
    r: Request,
    stop: &AtomicBool,
    mut on_frame: impl FnMut(Pixels, f64) -> bool,
) -> Result<usize, String> {
    let Request { start, size, fps, frames, paced, gate } = r;
    let mut decoder = Decoder::start(tools, &args(path, start, size, fps, frames))?;
    let frame_bytes = size.0 as usize * size.1 as usize * 4;
    let mut buf = vec![0u8; frame_bytes];
    let mut began = Instant::now();
    let mut sent = 0usize;
    while !stop.load(Ordering::Relaxed) {
        if decoder.out.read_exact(&mut buf).is_err() {
            break;
        }
        if sent == 0
            && let Some(g) = gate
        {
            g.wait();
            began = Instant::now();
        }
        let t = sent as f64 / fps;
        if paced {
            let due = began + Duration::from_secs_f64(t);
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        let px = Pixels::clone_from_slice(&buf, size.0, size.1);
        sent += 1;
        if !on_frame(px, start + t) {
            break;
        }
    }
    Ok(sent)
}

/// "1:05", "12:30", "1:02:03".
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0).floor() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_sizes_keep_the_shape_and_stay_even() {
        assert_eq!(out_size(1920, 1080, 960), (960, 540));
        assert_eq!(out_size(1080, 1920, 960), (540, 960));
        assert_eq!(out_size(640, 360, 960), (640, 360), "never scaled up");
        assert_eq!(out_size(1001, 333, 1001), (1000, 332));
        assert_eq!(out_size(0, 0, 100), (2, 2));
    }

    #[test]
    fn command_line_asks_for_raw_frames_without_sound() {
        let a: Vec<String> = args(Path::new("clip.mp4"), 12.5, (640, 360), 30.0, Some(1))
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert!(at("-ss") < at("-i"), "fast seek before the input");
        assert_eq!(a[at("-ss") + 1], "12.500");
        assert!(Path::new(&a[at("-i") + 1]).is_absolute(), "an absolute path cannot look like an option");
        assert_eq!(a[at("-vf") + 1], "fps=30.000,scale=640:360:flags=bilinear");
        assert_eq!(a[at("-frames:v") + 1], "1");
        assert_eq!(a[at("-map") + 1], "0:V:0", "the video, not a cover before it");
        assert!(a.contains(&"-an".to_string()) && a.ends_with(&["pipe:1".to_string()]));
        let b = args(Path::new("clip.mp4"), 0.0, (2, 2), 25.0, None);
        assert!(!b.iter().any(|x| x == "-ss" || x == "-frames:v"));
    }

    #[test]
    fn clock_texts() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(65.9), "1:05");
        assert_eq!(clock(3723.0), "1:02:03");
        assert_eq!(clock(-3.0), "0:00");
    }

    #[test]
    fn decodes_real_frames_when_ffmpeg_is_here() {
        let Some(t) = tools() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let dir = std::env::temp_dir().join(format!("lostbyte-preview-vid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("bars.mp4");
        let made = Command::new(&t.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=25:duration=2"])
            .arg(&clip)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("skipped: ffmpeg could not make a test clip");
            return;
        }
        let info = probe(t, &clip).unwrap();
        let picture = info.picture.unwrap();
        assert_eq!((picture.width, picture.height, info.sound), (320, 180, false));
        assert!((info.duration - 2.0).abs() < 0.2, "{info:?}");
        let stop = AtomicBool::new(false);
        let mut got = Vec::new();
        let r = Request { start: 0.5, size: (160, 90), fps: 10.0, frames: Some(3), paced: false, gate: None };
        let n = stream(t, &clip, r, &stop, |px, time| {
            got.push((px.width(), px.height(), time));
            true
        })
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!((got[0].0, got[0].1), (160, 90));
        assert!((got[2].2 - 0.7).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
