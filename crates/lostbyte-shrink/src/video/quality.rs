//! Automatic quality check: scores the re-encoded video against the original with FFmpeg's
//! `libvmaf` filter (0 to 100; about 93 and up is hard to tell apart from the original).

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::encode::{run_capture, run_capture_cancel};

/// Filter names this ffmpeg build offers (`ffmpeg -filters`).
pub fn list_filters(ffmpeg: &Path) -> Vec<String> {
    let args: Vec<OsString> = ["-hide_banner", "-filters"].iter().map(OsString::from).collect();
    run_capture(ffmpeg, &args).map(|c| parse_filter_list(&c.stdout)).unwrap_or_default()
}

pub fn parse_filter_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let flags = parts.next()?;
            let name = parts.next()?;
            let arrow = parts.next()?;
            ((2..=3).contains(&flags.len()) && flags.chars().all(|c| matches!(c, 'T' | 'S' | 'C' | '.')) && arrow.contains("->"))
                .then(|| name.to_string())
        })
        .collect()
}

/// Every `subsample`-th frame is scored; 1 scores them all.
/// `threads` caps libvmaf's threads (0 = up to 8).
pub fn vmaf_args(candidate: &Path, original: &Path, width: u32, height: u32, subsample: u32, threads: usize) -> Vec<OsString> {
    let threads = match threads {
        0 => std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 8)),
        n => n.min(8),
    };
    compare_args(candidate, original, width, height, &format!("libvmaf=n_subsample={}:n_threads={threads}", subsample.max(1)))
}

/// ffmpeg arguments that run `filter` on the two videos, frame against frame. Each frame meets
/// the latest one of the original up to its time, and MKV rounds times to milliseconds: the
/// original runs 2 ms ahead, or a third of the frames would meet the one before theirs.
fn compare_args(candidate: &Path, original: &Path, width: u32, height: u32, filter: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-noautorotate", "-i"].iter().map(OsString::from).collect();
    args.push(crate::path_arg(candidate));
    args.extend(["-noautorotate", "-i"].iter().map(OsString::from));
    args.push(crate::path_arg(original));
    let graph = format!(
        "[0:V:0]setpts=PTS-STARTPTS,format=yuv420p[d];\
         [1:V:0]setpts=PTS-STARTPTS-0.002/TB,crop=min(iw\\,{width}):min(ih\\,{height}):0:0,scale={width}:{height}:flags=bicubic,format=yuv420p[r];\
         [d][r]{filter}"
    );
    for a in ["-lavfi", graph.as_str(), "-f", "null", "-"] {
        args.push(OsStr::new(a).to_owned());
    }
    args
}

/// The score from ffmpeg's log, e.g. "[Parsed_libvmaf_4 @ 0x..] VMAF score: 94.512345".
pub fn parse_vmaf(log: &str) -> Option<f64> {
    log.lines().rev().find_map(|l| {
        let (_, rest) = l.split_once("VMAF score:")?;
        rest.trim().parse::<f64>().ok().filter(|v| v.is_finite())
    })
}

/// Runs the comparison and returns the mean VMAF score.
pub fn vmaf_score(
    ffmpeg: &Path,
    candidate: &Path,
    original: &Path,
    width: u32,
    height: u32,
    threads: usize,
) -> Result<f64, String> {
    vmaf_score_cancel(ffmpeg, candidate, original, width, height, threads, &AtomicBool::new(false))
}

/// Cancellable [`vmaf_score`].
pub fn vmaf_score_cancel(
    ffmpeg: &Path,
    candidate: &Path,
    original: &Path,
    width: u32,
    height: u32,
    threads: usize,
    cancel: &AtomicBool,
) -> Result<f64, String> {
    let out = run_capture_cancel(ffmpeg, &vmaf_args(candidate, original, width, height, 5, threads), cancel)?;
    match parse_vmaf(&out.stderr) {
        Some(v) if out.success => Ok(v),
        _ => Err(format!(
            "quality check could not run: {}",
            out.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no output")
        )),
    }
}

/// Mean PSNR of the brightness, in dB.
pub fn psnr_cancel(ffmpeg: &Path, candidate: &Path, original: &Path, width: u32, height: u32, threads: usize, cancel: &AtomicBool) -> Result<f64, String> {
    let mut args = compare_args(candidate, original, width, height, "psnr");
    if threads > 0 {
        args.splice(0..0, ["-filter_threads".into(), threads.to_string().into()]);
    }
    let out = run_capture_cancel(ffmpeg, &args, cancel)?;
    parse_psnr(&out.stderr).ok_or_else(|| "quality check could not run".into())
}

/// From "... PSNR y:46.12 u:50.01 ..."; the same picture gives infinity.
fn parse_psnr(log: &str) -> Option<f64> {
    log.lines().rev().find_map(|l| l.split_once("PSNR y:")?.1.split_whitespace().next()?.parse().ok())
}

/// Fails when `score` is under `min`.
pub fn check_score(score: f64, min: f64) -> Result<(), String> {
    if score + 1e-9 < min {
        Err(format!("quality check failed: VMAF {score:.1} is below {min:.0}"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psnr_line() {
        assert_eq!(parse_psnr("x\n[Parsed_psnr_4 @ 01] PSNR y:46.12 u:50.0 v:51.0 average:47.0"), Some(46.12));
        assert_eq!(parse_psnr("PSNR y:inf u:inf"), Some(f64::INFINITY));
        assert_eq!(parse_psnr("nothing"), None);
    }

    #[test]
    fn parses_the_score_line() {
        let log = "frame=  100 fps=50\n[Parsed_libvmaf_4 @ 000001] VMAF score: 94.512345\n";
        assert_eq!(parse_vmaf(log), Some(94.512345));
        assert_eq!(parse_vmaf("no score here"), None);
        assert_eq!(parse_vmaf("VMAF score: nan"), None);
    }

    #[test]
    fn parses_the_filter_list() {
        let text = "Filters:\n  T.. = Timeline support\n ... libvmaf           VV->V      Calculate the VMAF\n T.C scale             V->V       Scale the input video\n";
        assert_eq!(parse_filter_list(text), vec!["libvmaf".to_string(), "scale".to_string()]);
        let v9 = "Filters:\n  T.. = Timeline support\n TS aap               AA->A      Apply\n .. libvmaf           VV->V      Calculate the VMAF\n";
        assert_eq!(parse_filter_list(v9), vec!["aap".to_string(), "libvmaf".to_string()]);
    }

    #[test]
    fn args_compare_candidate_to_scaled_original() {
        let a = vmaf_args(Path::new("new.tmp"), Path::new("old.mp4"), 1920, 1080, 5, 3);
        let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
        let graph = &s[s.iter().position(|x| x == "-lavfi").unwrap() + 1];
        assert!(graph.contains("[0:V:0]"), "{graph}");
        assert!(graph.contains("[1:V:0]"), "{graph}");
        assert!(graph.contains("crop=min(iw\\,1920):min(ih\\,1080):0:0"), "{graph}");
        assert!(graph.contains("scale=1920:1080"));
        assert!(graph.contains("libvmaf=n_subsample=5"));
        assert!(graph.contains("n_threads=3"), "{graph}");
        assert!(s.iter().position(|x| x.ends_with("new.tmp")) < s.iter().position(|x| x.ends_with("old.mp4")));
        assert_eq!(s.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn threshold() {
        assert!(check_score(93.0, 93.0).is_ok());
        assert!(check_score(92.4, 93.0).unwrap_err().contains("92.4"));
    }
}
