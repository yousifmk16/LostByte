//! In-app preview of files from any list (Analyze tree, Biggest files, Shrink, History):
//! pictures, PDF pages, videos with muted playback and a seek bar, and for anything else the
//! thumbnail Explorer shows. Files are read on worker threads; results reach the window
//! through `invoke_from_event_loop` and are dropped when the preview moved on meanwhile.

pub mod picture;
pub mod video;
#[cfg(windows)]
pub mod pdf;
#[cfg(windows)]
pub mod shell;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use lostbyte_core::format;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, Weak};

use crate::{AppWindow, PreviewState, TempFilesState};

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

/// Long side of pictures and PDF pages, in pixels.
pub const MAX_SIDE: u32 = 1600;
/// Long side of video frames (decoded live, so smaller).
const VIDEO_SIDE: u32 = 960;
const THUMB_SIDE: i32 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Other,
    Picture,
    Pdf,
    Video,
}

impl Kind {
    fn index(self) -> i32 {
        match self {
            Kind::Other => 0,
            Kind::Picture => 1,
            Kind::Pdf => 2,
            Kind::Video => 3,
        }
    }
}

const PICTURES: &[&str] = &["jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", "ico"];
const MORE_VIDEOS: &[&str] = &["avi", "wmv", "flv", "ts", "mts", "m2ts", "mpg", "mpeg", "vob", "3gp", "ogv", "asf"];

pub fn kind_of(path: &Path) -> Kind {
    let Some(ext) = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase) else {
        return Kind::Other;
    };
    let ext = ext.as_str();
    if PICTURES.contains(&ext) {
        Kind::Picture
    } else if ext == "pdf" {
        Kind::Pdf
    } else if lostbyte_shrink::video::presets::VIDEO_EXTENSIONS.contains(&ext) || MORE_VIDEOS.contains(&ext) {
        Kind::Video
    } else {
        Kind::Other
    }
}

struct Video {
    info: video::Info,
    size: (u32, u32),
    fps: f64,
    pos: f64,
    playing: bool,
    resume_after_scrub: bool,
    seek_serial: u64,
    /// Set to end the running stream.
    stop: Arc<AtomicBool>,
    scrubbing: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    ui: Option<Weak<AppWindow>>,
    items: Vec<PathBuf>,
    at: usize,
    /// Bumped for every new file or page, so late results are dropped.
    serial: u64,
    page: u32,
    pages: u32,
    video: Option<Video>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

fn with_ui(f: impl FnOnce(&AppWindow, PreviewState)) {
    if let Some(ui) = with(|s| s.ui.clone()).and_then(|w| w.upgrade()) {
        let p = ui.global::<PreviewState>();
        f(&ui, p);
    }
}

/// Runs `f` on the UI thread if the preview still shows what `serial` was made for.
fn deliver(serial: u64, f: impl FnOnce(PreviewState) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if with(|s| s.serial) == serial {
            with_ui(|_, p| f(p));
        }
    });
}

pub fn connect(ui: &AppWindow) {
    with(|s| s.ui = Some(ui.as_weak()));
    let p = ui.global::<PreviewState>();
    p.on_close(close);
    p.on_step(|d| {
        let len = with(|s| s.items.len());
        if len > 1 {
            with(|s| s.at = (s.at as i64 + i64::from(d)).rem_euclid(len as i64) as usize);
            show_current(0);
        }
    });
    p.on_page_step(|d| {
        let (page, pages, pdf) = with(|s| (s.page, s.pages, s.items.get(s.at).is_some_and(|p| kind_of(p) == Kind::Pdf)));
        let next = (i64::from(page) + i64::from(d)).clamp(0, i64::from(pages.max(1)) - 1) as u32;
        if pdf && next != page {
            show_current(next);
        }
    });
    p.on_open_file(|| {
        if let Some(path) = current() {
            let shown = path.display().to_string();
            if let Err(e) = crate::deep_scan::shell_open(&shown, "") {
                with_ui(|_, p| p.set_note(e.to_string().into()));
            }
        }
    });
    p.on_delete_file(|| {
        let Some(path) = current() else { return };
        let mut asking = false;
        with_ui(|ui, _| asking = ui.global::<TempFilesState>().get_confirm_open());
        if asking {
            return;
        }
        if crate::shrink_view::is_queued(&path) {
            with_ui(|_, p| p.set_note("This file is being shrunk or waits for it. Leave it out of the run first.".into()));
            return;
        }
        // Nothing here may hold the file open while it is moved.
        pause();
        #[cfg(windows)]
        pdf::clear();
        crate::analyze_lists::recycle_files(&[path]);
    });
    p.on_open_folder(|| {
        if let Some(path) = current() {
            crate::temp_files_view::open_folder(&path);
        }
    });
    p.on_play_toggle(|| {
        let playing = with(|s| s.video.as_ref().map(|v| v.playing));
        match playing {
            Some(true) => pause(),
            Some(false) => play(),
            None => {}
        }
    });
    p.on_seek(|f| seek(f64::from(f), true));
    p.on_scrub(|f| seek(f64::from(f), false));
}

fn current() -> Option<PathBuf> {
    with(|s| s.items.get(s.at).cloned())
}

/// Shows `items[at]`; ← and → move through the others. Callers pass files only.
pub fn open(files: Vec<PathBuf>, at: usize) {
    if files.is_empty() {
        return;
    }
    let at = at.min(files.len() - 1);
    with(|s| {
        s.items = files;
        s.at = at;
    });
    with_ui(|_, p| p.set_open(true));
    show_current(0);
}

/// "2 of 5", or nothing for a single file.
fn counter(s: &State) -> String {
    if s.items.len() > 1 { format!("{} of {}", s.at + 1, s.items.len()) } else { String::new() }
}

/// Something was deleted at `paths`: what is gone leaves the preview. When that is the file on
/// show, the next one takes its place, and after the last the preview closes. `error`: why it
/// could not be deleted.
pub fn on_deleted(paths: &[PathBuf], error: Option<&str>) {
    let Some(path) = current() else { return };
    let hit = |p: &Path| paths.iter().any(|d| p.starts_with(d));
    let (left, stays, counter) = with(|s| {
        let stays: Vec<bool> = s.items.iter().map(|p| !(hit(p) && lostbyte_core::deleted::is_gone(p))).collect();
        let shown_stays = stays[s.at];
        s.at = stays[..s.at].iter().filter(|&&k| k).count();
        let mut keep = stays.into_iter();
        s.items.retain(|_| keep.next().unwrap_or(true));
        s.at = s.at.min(s.items.len().saturating_sub(1));
        (s.items.len(), shown_stays, counter(s))
    });
    if left == 0 {
        close();
    } else if !stays {
        show_current(0);
    } else {
        with_ui(|_, p| {
            p.set_counter(counter.into());
            if hit(&path) {
                p.set_note(error.unwrap_or_default().into());
            }
        });
    }
}

fn stop_video(s: &mut State) {
    if let Some(v) = s.video.take() {
        v.stop.store(true, Ordering::Relaxed);
    }
}

fn close() {
    with(|s| {
        s.serial += 1;
        s.items.clear();
        stop_video(s);
    });
    #[cfg(windows)]
    pdf::clear();
    with_ui(|_, p| {
        p.set_open(false);
        p.set_picture(Image::default());
        p.set_has_picture(false);
    });
}

/// Detail line: size, when it changed and when it was made.
fn detail(path: &Path) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return "Not found: it may have been moved or deleted.".into();
    };
    let now = crate::clock::now();
    let secs = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
    let mut parts = vec![format::bytes(meta.len())];
    if let Some(t) = secs(meta.modified()) {
        parts.push(format!("changed {}", crate::clock::when_text(t, now)));
    }
    if let Some(t) = secs(meta.created()) {
        parts.push(format!("made {}", crate::clock::when_text(t, now)));
    }
    parts.join(" · ")
}

fn show_current(page: u32) {
    let Some(path) = current() else { return };
    let kind = kind_of(&path);
    let (serial, counter) = with(|s| {
        s.serial += 1;
        stop_video(s);
        if page == 0 {
            s.pages = 0;
        }
        s.page = page;
        (s.serial, counter(s))
    });
    #[cfg(windows)]
    if kind != Kind::Pdf {
        pdf::clear();
    }
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    with_ui(|_, p| {
        p.set_name(name.into());
        if page == 0 {
            p.set_detail("".into());
        }
        p.set_counter(counter.into());
        p.set_kind(kind.index());
        p.set_loading(true);
        p.set_note("".into());
        p.set_can_play(false);
        p.set_playing(false);
        p.set_page(page as i32);
        if page == 0 {
            p.set_kind_text("".into());
            p.set_pages(0);
            p.set_has_picture(false);
            p.set_picture(Image::default());
        }
    });
    let spawned = std::thread::Builder::new().name("preview-load".into()).spawn(move || load(serial, path, kind, page));
    if spawned.is_err() {
        with_ui(|_, p| {
            p.set_loading(false);
            p.set_note("Could not start reading the file.".into());
        });
    }
}

fn show_pixels(p: &PreviewState, px: Option<Pixels>) {
    p.set_loading(false);
    match px {
        Some(px) => {
            p.set_picture(Image::from_rgba8(px));
            p.set_has_picture(true);
        }
        None => p.set_has_picture(false),
    }
}

/// Explorer's thumbnail, for files with no preview of their own or when one failed.
fn thumbnail(path: &Path) -> Option<Pixels> {
    #[cfg(windows)]
    {
        shell::thumbnail(path, THUMB_SIDE).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (path, THUMB_SIDE);
        None
    }
}

fn fallback(serial: u64, path: &Path, note: String) {
    let px = thumbnail(path);
    deliver(serial, move |p| {
        p.set_kind(0);
        show_pixels(&p, px);
        p.set_note(note.into());
    });
}

fn load(serial: u64, path: PathBuf, kind: Kind, page: u32) {
    if page == 0 {
        let info = detail(&path);
        deliver(serial, move |p| p.set_detail(info.into()));
    }
    match kind {
        Kind::Picture => match picture::load(&path, MAX_SIDE) {
            Ok((px, w, h)) => deliver(serial, move |p| {
                p.set_kind_text(format!("Picture · {w} × {h}").into());
                show_pixels(&p, Some(px));
            }),
            Err(e) => fallback(serial, &path, format!("This picture could not be read ({e}). Explorer's thumbnail is shown instead.")),
        },
        Kind::Pdf => load_pdf(serial, &path, page),
        Kind::Video => load_video(serial, &path),
        Kind::Other => fallback(serial, &path, "There is no preview for this kind of file. Open shows it in its usual app.".into()),
    }
}

#[cfg(windows)]
fn load_pdf(serial: u64, path: &Path, page: u32) {
    match pdf::render(path, page, MAX_SIDE) {
        Ok((px, pages)) => deliver(serial, move |p| {
            with(|s| {
                s.pages = pages;
                s.page = page.min(pages.saturating_sub(1));
            });
            p.set_pages(pages as i32);
            p.set_page(page.min(pages.saturating_sub(1)) as i32);
            p.set_kind_text(format!("PDF · {} {}", pages, if pages == 1 { "page" } else { "pages" }).into());
            show_pixels(&p, Some(px));
        }),
        Err(e) => fallback(serial, path, format!("Windows could not show this PDF ({e}). It may be protected or damaged.")),
    }
}

#[cfg(not(windows))]
fn load_pdf(serial: u64, path: &Path, _page: u32) {
    fallback(serial, path, "PDF pages are shown on Windows only.".into());
}

fn load_video(serial: u64, path: &Path) {
    let Some(tools) = video::tools() else {
        return fallback(
            serial,
            path,
            "FFmpeg was not found, so only the thumbnail shows. Open plays it in your usual player.".into(),
        );
    };
    let info = match video::probe(tools, path) {
        Ok(i) => i,
        Err(e) => return fallback(serial, path, format!("This video could not be read ({e}).")),
    };
    let size = video::out_size(info.width, info.height, VIDEO_SIDE);
    let fps = info.fps.min(video::MAX_FPS);
    let start = (info.duration * 0.1).min(1.0);
    let stop = AtomicBool::new(false);
    let mut poster = None;
    let r = video::Request { start, size, fps, frames: Some(1), paced: false };
    let _ = video::stream(tools, path, r, &stop, |px, _| {
        poster = Some(px);
        false
    });
    let duration = info.duration;
    deliver(serial, move |p| {
        with(|s| {
            s.video = Some(Video {
                info,
                size,
                fps,
                pos: start,
                playing: false,
                resume_after_scrub: false,
                seek_serial: 0,
                stop: Arc::new(AtomicBool::new(true)),
                scrubbing: Arc::new(AtomicBool::new(false)),
            });
        });
        let secs = duration.round() as u64;
        p.set_kind_text(format!("Video · {} × {} · {}", info.width, info.height, video::clock(secs as f64)).into());
        p.set_can_play(duration > 0.0);
        p.set_position(if duration > 0.0 { (start / duration) as f32 } else { 0.0 });
        p.set_time_text(format!("{} / {}", video::clock(start), video::clock(duration)).into());
        let none = poster.is_none();
        show_pixels(&p, poster);
        if none {
            p.set_note("No picture could be decoded from this video.".into());
        }
    });
}

fn play() {
    let Some(path) = current() else { return };
    let Some(tools) = video::tools() else { return };
    let started = with(|s| {
        let serial = s.serial;
        let v = s.video.as_mut()?;
        v.stop.store(true, Ordering::Relaxed);
        if v.pos >= v.info.duration - 0.05 {
            v.pos = 0.0;
        }
        v.stop = Arc::new(AtomicBool::new(false));
        v.playing = true;
        v.resume_after_scrub = false;
        v.seek_serial += 1;
        Some((serial, v.stop.clone(), video::Request { start: v.pos, size: v.size, fps: v.fps, frames: None, paced: true }, v.info.duration))
    });
    let Some((serial, stop, req, duration)) = started else { return };
    with_ui(|_, p| p.set_playing(true));
    let path2 = path.clone();
    let _ = std::thread::Builder::new().name("preview-play".into()).spawn(move || {
        // One frame on its way to the window at a time; frames that would queue are dropped.
        let in_flight = Arc::new(AtomicBool::new(false));
        let _ = video::stream(tools, &path2, req, &stop, |px, t| {
            if in_flight.swap(true, Ordering::AcqRel) {
                return true;
            }
            let (flag, stop2) = (in_flight.clone(), stop.clone());
            deliver(serial, move |p| {
                flag.store(false, Ordering::Release);
                if stop2.load(Ordering::Relaxed) {
                    return;
                }
                with(|s| {
                    if let Some(v) = s.video.as_mut() {
                        v.pos = t;
                    }
                });
                p.set_picture(Image::from_rgba8(px));
                p.set_has_picture(true);
                p.set_position(if duration > 0.0 { (t / duration).clamp(0.0, 1.0) as f32 } else { 0.0 });
                p.set_time_text(format!("{} / {}", video::clock(t), video::clock(duration)).into());
            });
            true
        });
        let ended = stop.clone();
        deliver(serial, move |p| {
            if ended.load(Ordering::Relaxed) {
                return;
            }
            with(|s| {
                if let Some(v) = s.video.as_mut() {
                    v.playing = false;
                    v.pos = v.info.duration;
                }
            });
            p.set_playing(false);
            p.set_position(1.0);
        });
    });
}

fn pause() {
    with(|s| {
        if let Some(v) = s.video.as_mut() {
            v.stop.store(true, Ordering::Relaxed);
            v.playing = false;
            v.resume_after_scrub = false;
        }
    });
    with_ui(|_, p| p.set_playing(false));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekAction {
    Resume,
    Coalesced,
    Decode(u64),
}

fn plan_seek(
    seek_serial: &mut u64,
    playing: &mut bool,
    resume_after_scrub: &mut bool,
    scrubbing: &AtomicBool,
    done: bool,
) -> SeekAction {
    if done {
        let should_resume = *playing || *resume_after_scrub;
        *resume_after_scrub = false;
        *seek_serial += 1;
        if should_resume { SeekAction::Resume } else { SeekAction::Decode(*seek_serial) }
    } else {
        if *playing {
            *resume_after_scrub = true;
            *playing = false;
        }
        if scrubbing.swap(true, Ordering::AcqRel) {
            SeekAction::Coalesced
        } else {
            *seek_serial += 1;
            SeekAction::Decode(*seek_serial)
        }
    }
}

/// Moves to `fraction` of the video. `done`: the seek bar was let go (playback resumes if it
/// was playing before the drag); otherwise it is being dragged and one frame is shown when the
/// decoder is free.
fn seek(fraction: f64, done: bool) {
    let Some(path) = current() else { return };
    let Some(tools) = video::tools() else { return };
    let job = with(|s| {
        let serial = s.serial;
        let v = s.video.as_mut()?;
        v.pos = (fraction.clamp(0.0, 1.0) * v.info.duration).max(0.0);
        if !done && v.playing {
            v.stop.store(true, Ordering::Relaxed);
        }
        let action = plan_seek(&mut v.seek_serial, &mut v.playing, &mut v.resume_after_scrub, &v.scrubbing, done);
        Some((serial, action, v.pos, v.info.duration, v.size, v.fps, v.scrubbing.clone()))
    });
    let Some((serial, action, pos, duration, size, fps, scrubbing)) = job else { return };
    with_ui(|_, p| {
        p.set_playing(false);
        p.set_position(fraction.clamp(0.0, 1.0) as f32);
        p.set_time_text(format!("{} / {}", video::clock(pos), video::clock(duration)).into());
    });
    let seek_serial = match action {
        SeekAction::Resume => {
            play();
            return;
        }
        SeekAction::Coalesced => return,
        SeekAction::Decode(n) => n,
    };
    let _ = std::thread::Builder::new().name("preview-seek".into()).spawn(move || {
        let stop = AtomicBool::new(false);
        let mut frame = None;
        let r = video::Request { start: pos, size, fps, frames: Some(1), paced: false };
        let _ = video::stream(tools, &path, r, &stop, |px, _| {
            frame = Some(px);
            false
        });
        scrubbing.store(false, Ordering::Release);
        if let Some(px) = frame {
            deliver(serial, move |p| {
                let fresh = with(|s| s.video.as_ref().is_some_and(|v| v.seek_serial == seek_serial && !v.playing));
                if fresh {
                    p.set_picture(Image::from_rgba8(px));
                    p.set_has_picture(true);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_by_extension() {
        assert_eq!(kind_of(Path::new(r"C:\p\IMG_1.JPG")), Kind::Picture);
        assert_eq!(kind_of(Path::new("a.webp")), Kind::Picture);
        assert_eq!(kind_of(Path::new("book.pdf")), Kind::Pdf);
        assert_eq!(kind_of(Path::new("clip.mkv")), Kind::Video);
        assert_eq!(kind_of(Path::new("old.avi")), Kind::Video);
        assert_eq!(kind_of(Path::new("setup.exe")), Kind::Other);
        assert_eq!(kind_of(Path::new("README")), Kind::Other);
        assert_eq!([Kind::Other, Kind::Picture, Kind::Pdf, Kind::Video].map(Kind::index), [0, 1, 2, 3]);
    }

    #[test]
    fn detail_names_size_and_dates() {
        let p = std::env::temp_dir().join(format!("lostbyte-preview-detail-{}.bin", std::process::id()));
        std::fs::write(&p, vec![0u8; 2048]).unwrap();
        let d = detail(&p);
        assert!(d.starts_with("2.0 KB · changed "), "{d}");
        let _ = std::fs::remove_file(&p);
        assert!(detail(&p).starts_with("Not found"));
    }

    #[test]
    fn scrub_coalescing_preserves_inflight_seek_serial() {
        let mut serial = 0;
        let mut playing = true;
        let mut resume = false;
        let scrubbing = AtomicBool::new(false);
        assert_eq!(plan_seek(&mut serial, &mut playing, &mut resume, &scrubbing, false), SeekAction::Decode(1));
        assert!(!playing && resume);
        // Rapid drag ticks while decoder is busy must not bump `serial`.
        assert_eq!(plan_seek(&mut serial, &mut playing, &mut resume, &scrubbing, false), SeekAction::Coalesced);
        assert_eq!(serial, 1);
        // Letting go resumes playback and bumps `serial`.
        assert_eq!(plan_seek(&mut serial, &mut playing, &mut resume, &scrubbing, true), SeekAction::Resume);
        assert_eq!(serial, 2);
        assert!(!resume);
        // Seeking to a spot while paused decodes and bumps `serial`.
        assert_eq!(plan_seek(&mut serial, &mut playing, &mut resume, &scrubbing, true), SeekAction::Decode(3));
        assert_eq!(serial, 3);
    }
}
