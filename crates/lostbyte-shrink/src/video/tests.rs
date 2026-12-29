//! Unit tests on fixtures, plus integration tests that run the real ffmpeg when it is on PATH
//! (they print "skipped" and pass when it is not; install FFmpeg with libsvtav1 + libopus to
//! run them for real).

use super::*;
use std::process::Command;

const PHONE_JSON: &str = include_str!("fixtures/phone_h264.json");
const MKV_JSON: &str = include_str!("fixtures/mkv_hevc_hdr.json");

#[test]
fn parses_phone_mp4() {
    let info = probe::parse_probe_json(PHONE_JSON).unwrap();
    assert!((info.duration - 60.06).abs() < 1e-9);
    assert_eq!(info.bit_rate, 16_204_000);
    assert_eq!(info.streams.len(), 2);
    let v = info.video().unwrap();
    assert_eq!((v.width, v.height, v.codec.as_str()), (1920, 1080, "h264"));
    assert!((v.fps - 29.97).abs() < 0.01);
    assert_eq!(v.rotation, -90);
    assert_eq!(v.bit_depth, 8);
    assert!(!v.is_hdr());
    assert_eq!(info.audios().next().unwrap().channels, 2);
    assert_eq!(info.tags["location"], "+37.7749-122.4194/");
    let bpp = info.bits_per_pixel();
    assert!(bpp > 0.25 && bpp < 0.27, "{bpp}");
    assert!(probe::check_worth_it(&info).is_ok());
}

#[test]
fn parses_mkv_hdr() {
    let info = probe::parse_probe_json(MKV_JSON).unwrap();
    let v = info.video().unwrap();
    assert!(v.is_hdr());
    assert_eq!(v.bit_depth, 10);
    assert_eq!(v.bit_rate, 39_000_000, "from the Matroska BPS tag");
    assert_eq!(v.content_light, Some((1000, 400)));
    assert!(v.mastering_display.as_deref().unwrap().starts_with("G(0.2650,0.6900)"));
    assert_eq!(info.chapters, 2);
    assert_eq!(info.count(StreamKind::Audio), 2);
    assert_eq!(info.count(StreamKind::Attachment), 1);
    // Opus without a bitrate counts as 64k per channel.
    assert_eq!(ProbeInfo::audio_bit_rate(info.audios().next().unwrap()), 128_000);
}

#[test]
fn worth_it_rules() {
    let base = probe::parse_probe_json(PHONE_JSON).unwrap();
    let with = |f: &dyn Fn(&mut ProbeInfo)| {
        let mut i = base.clone();
        f(&mut i);
        probe::check_worth_it(&i)
    };
    assert!(with(&|i| i.duration = 3.0).unwrap_err().contains("short"));
    assert!(with(&|i| i.streams[0].codec = "av1".into()).unwrap_err().contains("AV1"));
    // HEVC at 0.08 bpp: efficient codec, low bitrate.
    assert!(with(&|i| {
        i.streams[0].codec = "hevc".into();
        i.streams[0].bit_rate = 5_000_000;
    })
    .unwrap_err()
    .contains("hevc"));
    // HEVC at a high bitrate is still worth it.
    assert!(with(&|i| i.streams[0].codec = "hevc".into()).is_ok());
    // Any codec below 0.05 bpp.
    assert!(with(&|i| i.streams[0].bit_rate = 2_000_000).unwrap_err().contains("compact"));
    assert!(with(&|i| i.streams.retain(|s| s.kind != StreamKind::Video)).unwrap_err().contains("no video"));
    assert!(with(&|i| i.streams[0].dolby_vision = true).is_err());
}

#[test]
fn bad_json_is_an_error() {
    assert!(probe::parse_probe_json("not json").is_err());
    let empty = probe::parse_probe_json("{}").unwrap();
    assert!(empty.video().is_none());
}

#[test]
fn verify_probe_comparisons() {
    let a = probe::parse_probe_json(PHONE_JSON).unwrap();
    assert!(verify_probes(&a, &a, true).is_ok());
    let changed = |f: &dyn Fn(&mut ProbeInfo)| {
        let mut b = a.clone();
        f(&mut b);
        verify_probes(&a, &b, true)
    };
    assert!(changed(&|b| b.duration += 0.4).is_ok());
    assert!(changed(&|b| b.duration += 0.6).unwrap_err().contains("duration"));
    assert!(changed(&|b| b.streams.pop().map(drop).unwrap_or(())).unwrap_err().contains("Audio"));
    assert!(changed(&|b| b.streams[0].rotation = 0).unwrap_err().contains("rotation"));
    assert!(changed(&|b| b.streams[0].rotation = 270).is_ok(), "-90 == 270");
    assert!(changed(&|b| b.streams[0].width = 1280).unwrap_err().contains("size"));
    assert!(changed(&|b| { b.tags.remove("location"); }).unwrap_err().contains("location"));
    assert!(changed(&|b| { b.tags.remove("compatible_brands"); }).is_ok());
    // Long files get 0.5 % slack.
    let mut long = a.clone();
    long.duration = 7200.0;
    let mut long_b = long.clone();
    long_b.duration = 7230.0;
    assert!(verify_probes(&long, &long_b, true).is_ok());
}

#[test]
fn accepts_by_extension() {
    let s = VideoShrinker::default();
    assert!(s.accepts(Path::new("C:/v/Clip.MP4")));
    assert!(s.accepts(Path::new("a.mkv")));
    assert!(s.accepts(Path::new("a.webm")));
    assert!(s.accepts(Path::new("a.mov")));
    assert!(!s.accepts(Path::new("a.avi")));
    assert!(!s.accepts(Path::new("a.jpg")));
    assert!(!s.accepts(Path::new("noext")));
    let h264 = VideoShrinker::new(VideoConfig { preset: Preset::H264Slow, ..Default::default() });
    assert!(!h264.accepts(Path::new("a.webm")));
}

// ---- integration (real ffmpeg) ---------------------------------------------------------

fn ffmpeg_with(encoders: &[&str]) -> Option<FfmpegTools> {
    let tools = FfmpegTools::locate(None)?;
    let list = encode::list_encoders(&tools.ffmpeg);
    encoders.iter().all(|e| list.iter().any(|l| l == e)).then_some(tools)
}

/// A 6 s 640x360 noisy H.264 (or MPEG-4) + AAC clip, rotated 90°, with location metadata.
fn make_clip(tools: &FfmpegTools, path: &Path) {
    let list = encode::list_encoders(&tools.ffmpeg);
    // High-quality source (like a phone's), so AV1 has something to save. libx264 is only
    // used here to make test input, never by LostByte itself.
    let vargs: &[&str] = if list.iter().any(|e| e == "libx264") { &["-c:v", "libx264", "-crf", "12"] } else { &["-c:v", "mpeg4", "-q:v", "2"] };
    let status = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=6"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
        .args(["-vf", "noise=alls=3:allf=t", "-pix_fmt", "yuv420p"])
        .args(vargs)
        .args(["-c:a", "aac", "-b:a", "192k"])
        .args(["-metadata", "creation_time=2021-06-01T12:00:00Z", "-metadata", "location=+48.8584+002.2945/"])
        .args(["-metadata", "com.android.version=14", "-movflags", "+use_metadata_tags"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    // Add a display rotation like a phone held upright.
    let rotated = path.with_extension("rot.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
        .arg(path)
        .args(["-map", "0", "-map_metadata", "0", "-c", "copy", "-movflags", "+use_metadata_tags"])
        .arg(&rotated)
        .status()
        .unwrap();
    if status.success() {
        std::fs::rename(&rotated, path).unwrap();
    } else {
        let _ = std::fs::remove_file(&rotated); // ffmpeg < 6.0 has no -display_rotation
    }
}

#[test]
fn real_ffmpeg_shrinks_to_av1() {
    let Some(tools) = ffmpeg_with(&["libsvtav1", "libopus"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 + libopus not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    make_clip(&tools, &input);
    let output = crate::temp_output_for(&input);

    let reports = std::cell::RefCell::new(Vec::<Progress>::new());
    let shrinker = VideoShrinker::new(VideoConfig { full_decode_check: true, ..Default::default() });
    let est = shrinker.estimate_ratio(&input);
    let cand = shrinker
        .shrink_resumable(&input, &output, None, &|p| reports.borrow_mut().push(p), &|_, _| {}, &AtomicBool::new(false))
        .expect("shrink");
    assert!(cand.lossy);
    shrinker.verify(&input, &output).expect("verify");

    let (a, b) = (std::fs::metadata(&input).unwrap().len(), std::fs::metadata(&output).unwrap().len());
    eprintln!("AV1: {a} -> {b} bytes ({:.1}%), estimated {:.1}%", b as f64 * 100.0 / a as f64, est * 100.0);
    assert!(b < a);
    let info = shrinker.probe(&output).unwrap();
    assert_eq!(info.video().unwrap().codec, "av1");
    assert_eq!(info.audios().next().unwrap().codec, "opus");
    let orig = shrinker.probe(&input).unwrap();
    assert_eq!(info.video().unwrap().rotation, orig.video().unwrap().rotation);
    let reports = reports.borrow();
    assert!(reports.last().is_some_and(|p| p.done), "progress ends with done");
    // A fast encode may report only 0 before the end (the encoder's lookahead holds output back).
    assert!(reports.windows(2).all(|w| w[0].fraction <= w[1].fraction), "progress never goes back");

    // A truncated output must fail verification.
    let bytes = std::fs::read(&output).unwrap();
    let cut = dir.path().join("cut.mp4");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    assert!(shrinker.verify(&input, &cut).is_err());
}

/// ffmpeg reports success for a video that ends too early. So little is missing here that the
/// check of the length would let it pass.
#[test]
fn a_video_that_is_cut_off_is_left_alone() {
    let Some(tools) = ffmpeg_with(&["libsvtav1", "libopus"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 + libopus not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mp4");
    make_clip(&tools, &clip);
    for ext in ["mp4", "mkv"] {
        let whole = dir.path().join(format!("whole.{ext}"));
        let mut copy = Command::new(&tools.ffmpeg);
        copy.args(["-v", "error", "-i"]).arg(&clip).args(["-map", "0", "-c", "copy"]);
        if ext == "mp4" {
            // What is needed to open it comes first, as in most downloads.
            copy.args(["-movflags", "+faststart"]);
        }
        assert!(copy.arg(&whole).status().unwrap().success());
        let bytes = std::fs::read(&whole).unwrap();
        let cut = dir.path().join(format!("cut.{ext}"));
        std::fs::write(&cut, &bytes[..bytes.len() * 96 / 100]).unwrap();
        let shrink = |input: &Path| {
            let output = crate::temp_output_for(input);
            let r = VideoShrinker::default().shrink(input, &output);
            (r.map(|_| ()), output.exists())
        };
        assert!(matches!(shrink(&whole), (Ok(()), true)), "{ext}");
        let (r, left) = shrink(&cut);
        assert!(matches!(&r, Err(Skip::Failed(m)) if m.contains("could not be read to its end")), "{ext}: {r:?}");
        assert!(!left, "{ext}: nothing is left behind");
    }
}

/// The same when all of the video is there but reading it fails near the end, as on a network
/// drive that goes away: the copy would lack what the original still has.
#[cfg(windows)]
#[test]
fn a_video_whose_end_cannot_be_read_is_left_alone() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::LockFile;
    let Some(tools) = ffmpeg_with(&["libsvtav1", "libopus"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 + libopus not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (clip, input) = (dir.path().join("clip.mp4"), dir.path().join("whole.mp4"));
    make_clip(&tools, &clip);
    let copy = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&clip)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .arg(&input)
        .status()
        .unwrap();
    assert!(copy.success());
    let file = std::fs::File::open(&input).unwrap();
    let len = file.metadata().unwrap().len() as u32;
    let from = len / 100 * 96;
    // SAFETY: a live handle; the lock goes with it.
    assert_ne!(unsafe { LockFile(file.as_raw_handle(), from, 0, len - from, 0) }, 0);
    let output = crate::temp_output_for(&input);
    let r = VideoShrinker::default().shrink(&input, &output);
    assert!(matches!(&r, Err(Skip::Failed(m)) if m.contains("could not be read to its end")), "{r:?}");
    assert!(!output.exists());
    drop(file);
    VideoShrinker::default().shrink(&input, &output).expect("shrinks once it can be read");
}

/// A 6 s clip without sound and with a keyframe every second, to be encoded in parts of 2 s.
fn make_silent_clip(tools: &FfmpegTools, path: &Path) {
    let made = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=6"])
        .args(["-vf", "noise=alls=3:allf=t", "-pix_fmt", "yuv420p", "-c:v", "mpeg4", "-q:v", "2", "-g", "30"])
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success());
}

fn in_parts() -> VideoShrinker {
    VideoShrinker::new(VideoConfig { segment_seconds: 2.0, ..Default::default() })
}

/// The end cannot be read while the parts are planned, and can be read again afterwards: no
/// encode ever fails, and the list of frames they are compared with is short as well.
#[cfg(windows)]
#[test]
fn a_video_planned_in_parts_from_a_short_list_is_left_alone() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::LockFile;
    let Some(tools) = ffmpeg_with(&["libsvtav1"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    // ffprobe says something about an MP4 and nothing about an MKV.
    for ext in ["mkv", "mp4"] {
        let clip = dir.path().join(format!("clip.{ext}"));
        make_silent_clip(&tools, &clip);
        let input = dir.path().join(format!("whole.{ext}"));
        let mut copy = Command::new(&tools.ffmpeg);
        copy.args(["-v", "error", "-i"]).arg(&clip).args(["-c", "copy"]);
        if ext == "mp4" {
            copy.args(["-movflags", "+faststart"]);
        }
        assert!(copy.arg(&input).status().unwrap().success());
        let file = std::fs::File::open(&input).unwrap();
        let len = file.metadata().unwrap().len() as u32;
        let from = len / 100 * 96;
        // SAFETY: a live handle; the lock goes with it.
        assert_ne!(unsafe { LockFile(file.as_raw_handle(), from, 0, len - from, 0) }, 0);
        let lock = std::cell::RefCell::new(Some(file));
        let work = dir.path().join("work");
        let output = crate::temp_output_for(&input);
        // The first report comes right after planning.
        let shrink = || in_parts().shrink_resumable(&input, &output, Some(&work), &|_| {}, &|_, _| drop(lock.borrow_mut().take()), &AtomicBool::new(false));
        let r = shrink();
        assert!(matches!(&r, Err(Skip::Failed(m)) if m.contains("could not be read to its end")), "{ext}: {r:?}");
        assert!(!output.exists());
        assert!(!segments::work_dir(&work, &input).join("segments.json").exists(), "{ext}: no plan is kept");
        drop(lock.borrow_mut().take());
        shrink().expect("shrinks once it can be read");
        let frames = |p: &Path| segments::count_frames(&tools, p, &AtomicBool::new(false)).unwrap();
        assert_eq!((frames(&input), frames(&output)), (180, 180), "{ext}");
    }
}

/// A plan kept by an older version, made from such a short list, is not used again.
#[test]
fn a_kept_plan_with_too_few_frames_is_made_again() {
    let Some(tools) = ffmpeg_with(&["libsvtav1"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mkv");
    make_silent_clip(&tools, &input);
    let (work, output) = (dir.path().join("work"), crate::temp_output_for(&input));
    let kept_at_start = |cancel_at: usize| {
        let (first, cancel) = (std::cell::Cell::new(None), AtomicBool::new(false));
        let r = in_parts().shrink_resumable(&input, &output, Some(&work), &|_| {}, &|kept, _| {
            first.set(first.get().or(Some(kept)));
            if kept >= cancel_at {
                cancel.store(true, Ordering::Relaxed);
            }
        }, &cancel);
        (r.is_ok(), first.get())
    };
    assert_eq!(kept_at_start(1), (false, Some(0)));
    // Stopped and picked up again: the part that was done is kept.
    assert_eq!(kept_at_start(2), (false, Some(1)));
    let plan = segments::work_dir(&work, &input);
    let mut m = segments::Manifest::load(&plan).unwrap();
    m.segments.last_mut().unwrap().frames -= 7;
    m.save(&plan).unwrap();
    assert_eq!(kept_at_start(usize::MAX), (true, Some(0)));
    assert_eq!(segments::count_frames(&tools, &output, &AtomicBool::new(false)), Ok(180));
}

#[test]
fn real_ffmpeg_vmaf_check() {
    let Some(tools) = ffmpeg_with(&["libsvtav1", "libopus"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 + libopus not on PATH");
        return;
    };
    if !VideoShrinker::default().has_vmaf() {
        eprintln!("skipped: ffmpeg has no libvmaf");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    make_clip(&tools, &input);
    let output = crate::temp_output_for(&input);
    let shrinker = |min| VideoShrinker::new(VideoConfig { vmaf_min: Some(min), ..Default::default() });
    shrinker(50.0).shrink(&input, &output).expect("shrink");
    let v = shrinker(50.0).probe(&input).unwrap().video().unwrap().clone();
    let score = super::quality::vmaf_score(&tools.ffmpeg, &output, &input, v.width, v.height, 0, &AtomicBool::new(false)).expect("score");
    eprintln!("VMAF {score:.2}");
    assert!((50.0..=100.0).contains(&score), "{score}");
    shrinker(50.0).verify(&input, &output).expect("passes a low bar");
    let err = shrinker(100.5).verify(&input, &output).unwrap_err();
    assert!(format!("{err:?}").contains("VMAF"), "{err:?}");
}

#[test]
fn real_ffmpeg_cancel_kills_encode() {
    let Some(tools) = ffmpeg_with(&["libsvtav1", "libopus"]) else {
        eprintln!("skipped: ffmpeg with libsvtav1 + libopus not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    make_clip(&tools, &input);
    let output = crate::temp_output_for(&input);
    let shrinker = VideoShrinker::default();
    let cancel = AtomicBool::new(false);
    let start = std::time::Instant::now();
    let r = shrinker.shrink_resumable(&input, &output, None, &|_| cancel.store(true, Ordering::Relaxed), &|_, _| {}, &cancel);
    assert!(matches!(r, Err(Skip::Failed(ref m)) if m.contains("cancelled")), "{r:?}");
    assert!(!output.exists(), "partial output removed");
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn real_ffmpeg_skips_tiny_clip() {
    let Some(tools) = ffmpeg_with(&["libopus"]) else {
        eprintln!("skipped: ffmpeg not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("short.mp4");
    let ok = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-c:v", "mpeg4"])
        .arg(&input)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let r = VideoShrinker::default().shrink(&input, &crate::temp_output_for(&input));
    assert!(matches!(r, Err(Skip::NotWorthIt(ref m)) if m.contains("short")), "{r:?}");
}

/// MKV rounds frame times and AVI counts them in whole frames; neither may pair frames with
/// their neighbours.
#[test]
fn the_same_video_in_another_container_scores_as_the_same() {
    let Some(tools) = ffmpeg_with(&["aac"]) else {
        eprintln!("skipped: ffmpeg not on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mp4 = dir.path().join("clip.mp4");
    make_clip(&tools, &mp4);
    let mkv = dir.path().join("clip.mkv");
    let copy = |from: &Path, to: &Path| {
        let copied = Command::new(&tools.ffmpeg).args(["-v", "error", "-noautorotate", "-i"]).arg(from).args(["-map", "0:v", "-c", "copy"]).arg(to).status().unwrap();
        assert!(copied.success());
    };
    copy(&mp4, &mkv);
    let avi = dir.path().join("old.avi");
    let made = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=60:duration=2", "-pix_fmt", "yuv420p", "-c:v", "mpeg4", "-q:v", "2"])
        .arg(&avi)
        .status()
        .unwrap();
    assert!(made.success());
    let avi_in_mkv = dir.path().join("old.mkv");
    copy(&avi, &avi_in_mkv);
    let never = std::sync::atomic::AtomicBool::new(false);
    for (a, b) in [(&mp4, &mkv), (&mkv, &mp4), (&avi_in_mkv, &avi)] {
        assert_eq!(quality::psnr_cancel(&tools.ffmpeg, a, b, 640, 360, 0, &never), Ok(f64::INFINITY));
    }
}
