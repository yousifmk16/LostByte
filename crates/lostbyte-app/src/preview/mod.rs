//! In-app preview of files from any list (Analyze tree, Biggest files, Shrink, History):
//! pictures, PDF pages, videos, audio files (which play as soon as they show), and for anything
//! else the thumbnail Explorer shows. Files are read on worker threads; results reach the window
//! through `invoke_from_event_loop` and are dropped when the preview moved on meanwhile.

pub mod audio;
pub mod picture;
pub mod video;
#[cfg(windows)]
pub mod pdf;
#[cfg(windows)]
pub mod shell;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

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
    Audio,
}

impl Kind {
    fn index(self) -> i32 {
        match self {
            Kind::Other => 0,
            Kind::Picture => 1,
            Kind::Pdf => 2,
            Kind::Video => 3,
            Kind::Audio => 4,
        }
    }
}

const PICTURES: &[&str] = &["jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", "ico"];
const MORE_VIDEOS: &[&str] = &["avi", "wmv", "flv", "ts", "mts", "m2ts", "mpg", "mpeg", "vob", "3gp", "ogv", "asf"];
const SOUNDS: &[&str] = &[
    "mp3", "m4a", "m4b", "aac", "flac", "wav", "ogg", "oga", "opus", "wma", "aif", "aiff", "ape", "wv", "mka", "mp2", "ac3", "dts", "amr", "caf", "au",
];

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
    } else if SOUNDS.contains(&ext) {
        Kind::Audio
    } else {
        Kind::Other
    }
}

/// The video or audio file on show.
struct Media {
    info: video::Info,
    pos: f64,
    playing: bool,
    resume_after_scrub: bool,
    seek_serial: u64,
    /// Set to end the running playback.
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
    media: Option<Media>,
    /// The `serial` whose file was let go of to be deleted: it does not start to play by itself.
    released: Option<u64>,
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
    let job = move || {
        if with(|s| s.serial) == serial {
            with_ui(|_, p| f(p));
        }
    };
    #[cfg(not(test))]
    let _ = slint::invoke_from_event_loop(job);
    #[cfg(test)]
    in_tests::post(serial, Box::new(job));
}

/// Tests have no event loop, and each has a window on a thread of its own: what was delivered
/// waits here until the test runs it.
#[cfg(test)]
pub mod in_tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    type Job = Box<dyn FnOnce() + Send>;

    static JOBS: Mutex<Vec<(u64, Job)>> = Mutex::new(Vec::new());
    static WINDOWS: AtomicU64 = AtomicU64::new(1);

    /// A first serial that no other test's window comes near.
    pub fn first_serial() -> u64 {
        WINDOWS.fetch_add(1, Ordering::Relaxed) << 32
    }

    pub fn post(serial: u64, job: Job) {
        JOBS.lock().unwrap().push((serial >> 32, job));
    }

    /// Runs what was delivered to this test's window.
    pub fn run_delivered() {
        let own = super::with(|s| s.serial) >> 32;
        let mine: Vec<(u64, Job)> = JOBS.lock().unwrap().extract_if(.., |j| j.0 == own).collect();
        mine.into_iter().for_each(|(_, job)| job());
    }
}

pub fn connect(ui: &AppWindow) {
    with(|s| s.ui = Some(ui.as_weak()));
    #[cfg(test)]
    with(|s| s.serial = in_tests::first_serial());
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
            // Two players at once would talk over each other.
            pause();
            let shown = path.display().to_string();
            if let Err(e) = crate::deep_scan::shell_open(&shown, "") {
                with_ui(|_, p| p.set_note(e.to_string().into()));
            }
        }
    });
    p.on_delete_file(|forever| {
        let Some(path) = current() else { return };
        if asking() || not_on_the_map(&path) {
            return;
        }
        if crate::shrink_view::is_queued(&path) {
            with_ui(|_, p| p.set_note("This file is being shrunk or waits for it. Leave it out of the run first.".into()));
            return;
        }
        release_file();
        if forever {
            crate::analyze_lists::erase_files(&[path]);
        } else {
            crate::analyze_lists::recycle_files(&[path]);
        }
    });
    p.on_open_folder(|| {
        if let Some(path) = current() {
            crate::temp_files_view::open_folder(&path);
        }
    });
    p.on_shrink_file(|| {
        let Some(path) = current() else { return };
        if not_on_the_map(&path) {
            return;
        }
        let note = match crate::shrink_view::add_to_list(vec![path.clone()]) {
            Ok(_) => "Added to the Shrink list. Start it on the Shrink page when you are ready.".to_string(),
            Err(e) => e,
        };
        with_ui(|_, p| {
            p.set_note(note.into());
            p.set_shrink_state(shrink_state(&path));
        });
    });
    p.on_play_toggle(|| {
        let playing = with(|s| s.media.as_ref().map(|m| m.playing));
        match playing {
            Some(true) => pause(),
            Some(false) => play(),
            None => {}
        }
    });
    p.on_seek(|f| seek(f64::from(f), true));
    p.on_scrub(|f| seek(f64::from(f), false));
}

/// ← and → go through all files of a folder, also those that the map leaves out while it shows
/// one part. Those stay as they are, and the preview says why.
fn not_on_the_map(path: &Path) -> bool {
    let mut why = None;
    with_ui(|ui, _| {
        if ui.get_page() == 0 && ui.get_explore() {
            why = crate::map::view::refusal(&[path]);
        }
    });
    let refused = why.is_some();
    if let Some(why) = why {
        with_ui(|_, p| p.set_note(why.into()));
    }
    refused
}

/// The Shrink button: 0 not for this file, 1 adds it to the list, 2 it is on the list.
fn shrink_state(path: &Path) -> i32 {
    if !crate::shrink_view::can_shrink(path) {
        0
    } else if crate::shrink_view::is_listed(path) {
        2
    } else {
        1
    }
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

/// Says `text` where it is seen: on the preview when it is open, on the Shrink page, else in the
/// status line.
pub fn note(text: &str) {
    with_ui(|ui, p| {
        if p.get_open() {
            p.set_note(text.into());
        } else if ui.get_page() == 1 {
            // Later: the list that asks is still in use here.
            let text = text.to_string();
            slint::Timer::single_shot(Duration::ZERO, move || crate::shrink_view::on_deleted(&[], Some(&text)));
        } else {
            ui.set_status(text.into());
        }
    });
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

fn stop_media(s: &mut State) {
    if let Some(m) = s.media.take() {
        m.stop.store(true, Ordering::Relaxed);
    }
}

fn close() {
    with(|s| {
        s.serial += 1;
        s.items.clear();
        stop_media(s);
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
        stop_media(s);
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
            p.set_shrink_state(shrink_state(&path));
            p.set_pages(0);
            p.set_has_picture(false);
            p.set_picture(Image::default());
        }
    });
    if !read_on_thread("preview-load", move || load(serial, path, kind, page)) {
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
        Kind::Video | Kind::Audio => load_media(serial, &path),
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

/// A question (delete this file?) is on show over the preview.
fn asking() -> bool {
    let mut open = false;
    with_ui(|ui, _| open = ui.global::<TempFilesState>().get_confirm_open());
    open
}

/// Reads a video or an audio file. One with sound only starts to play at once.
fn load_media(serial: u64, path: &Path) {
    let Some(tools) = video::tools() else {
        return fallback(serial, path, "FFmpeg was not found, so this cannot play here. Open plays it in your usual player.".into());
    };
    let info = match video::probe(tools, path) {
        Ok(i) => i,
        Err(e) => return fallback(serial, path, format!("This file could not be played ({e}).")),
    };
    let duration = info.duration;
    let Some(shape) = info.picture else {
        let cover = thumbnail(path);
        return deliver(serial, move |p| {
            set_media(&p, info, 0.0);
            p.set_kind(Kind::Audio.index());
            let length = if duration > 0.0 { format!(" · {}", video::clock(duration.round())) } else { String::new() };
            p.set_kind_text(format!("Audio{length}").into());
            p.set_can_play(true);
            show_pixels(&p, cover);
            // Not behind a question about deleting it, which came while this was loading.
            if !asking() && with(|s| s.released) != Some(serial) {
                play();
            }
        });
    };
    let start = (duration * 0.1).min(1.0);
    let stop = AtomicBool::new(false);
    let mut poster = None;
    let (size, fps) = frames_of(shape);
    let r = video::Request { start, size, fps, frames: Some(1), paced: false, gate: None };
    let _ = video::stream(tools, path, r, &stop, |px, _| {
        poster = Some(px);
        false
    });
    deliver(serial, move |p| {
        set_media(&p, info, start);
        p.set_kind(Kind::Video.index());
        p.set_kind_text(format!("Video · {} × {} · {}", shape.width, shape.height, video::clock(duration.round())).into());
        p.set_can_play(duration > 0.0);
        let none = poster.is_none();
        show_pixels(&p, poster);
        if none {
            p.set_note("No picture could be decoded from this video.".into());
        }
    });
}

/// Size and rate of the frames a picture is shown with.
fn frames_of(p: video::Picture) -> ((u32, u32), f64) {
    (video::out_size(p.width, p.height, VIDEO_SIDE), p.fps.clamp(video::MIN_FPS, video::MAX_FPS))
}

fn set_media(p: &PreviewState, info: video::Info, pos: f64) {
    with(|s| {
        s.media = Some(Media {
            info,
            pos,
            playing: false,
            resume_after_scrub: false,
            seek_serial: 0,
            stop: Arc::new(AtomicBool::new(true)),
            scrubbing: Arc::new(AtomicBool::new(false)),
        });
    });
    p.set_has_sound(info.sound);
    show_time(p, pos, info.duration);
}

/// The seek bar and the "0:05 / 1:20" next to it.
fn show_time(p: &PreviewState, at: f64, duration: f64) {
    if duration > 0.0 {
        let at = at.clamp(0.0, duration);
        p.set_position((at / duration) as f32);
        p.set_time_text(format!("{} / {}", video::clock(at), video::clock(duration)).into());
    } else {
        p.set_position(0.0);
        p.set_time_text(video::clock(at).into());
    }
}

/// Playback that `stop` belongs to is at `at` seconds.
fn on_played(p: &PreviewState, stop: &AtomicBool, at: f64) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let duration = with(|s| {
        s.media.as_mut().map_or(0.0, |m| {
            m.pos = at;
            m.info.duration
        })
    });
    show_time(p, at, duration);
}

/// Playback that `stop` belongs to came to the end of the file.
fn on_ended(p: &PreviewState, stop: &AtomicBool) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let (at, duration) = with(|s| {
        s.media.as_mut().map_or((0.0, 0.0), |m| {
            m.playing = false;
            m.pos = m.info.duration;
            (m.pos, m.info.duration)
        })
    });
    p.set_playing(false);
    show_time(p, at, duration);
}

fn play() {
    let Some(path) = current() else { return };
    let Some(tools) = video::tools() else { return };
    let started = with(|s| {
        let serial = s.serial;
        let m = s.media.as_mut()?;
        m.stop.store(true, Ordering::Relaxed);
        if m.info.duration > 0.0 && m.pos >= m.info.duration - 0.05 {
            m.pos = 0.0;
        }
        m.stop = Arc::new(AtomicBool::new(false));
        m.playing = true;
        m.resume_after_scrub = false;
        m.seek_serial += 1;
        Some((serial, m.stop.clone(), m.pos, m.info))
    });
    let Some((serial, stop, start, info)) = started else { return };
    with_ui(|_, p| p.set_playing(true));
    let sides = u32::from(info.sound) + u32::from(info.picture.is_some());
    let gate = Arc::new(audio::Gate::new(sides));
    // Picture and sound can differ in length: the file ends with the longer one.
    let playing = Arc::new(AtomicU32::new(sides));
    if info.sound {
        let (path, stop, gate, playing) = (path.clone(), stop.clone(), gate.clone(), playing.clone());
        read_on_thread("preview-sound", move || {
            let result = audio::play(tools, &path, start, &stop, Some(&gate), |t| {
                // While there are frames, they tell the time.
                if playing.load(Ordering::Acquire) == 1 {
                    let stop = stop.clone();
                    deliver(serial, move |p| on_played(&p, &stop, t));
                }
            });
            gate.open();
            let last = playing.fetch_sub(1, Ordering::AcqRel) == 1;
            deliver(serial, move |p| {
                if let Err(e) = &result
                    && !stop.load(Ordering::Relaxed)
                {
                    p.set_note(format!("The sound could not be played: {e}.").into());
                }
                if last {
                    on_ended(&p, &stop);
                }
            });
        });
    }
    let Some(shape) = info.picture else { return };
    read_on_thread("preview-play", move || {
        let (size, fps) = frames_of(shape);
        let r = video::Request { start, size, fps, frames: None, paced: true, gate: Some(&gate) };
        // One frame on its way to the window at a time; frames that would queue are dropped.
        let in_flight = Arc::new(AtomicBool::new(false));
        let _ = video::stream(tools, &path, r, &stop, |px, t| {
            if in_flight.swap(true, Ordering::AcqRel) {
                return true;
            }
            let (flag, stop) = (in_flight.clone(), stop.clone());
            deliver(serial, move |p| {
                flag.store(false, Ordering::Release);
                if !stop.load(Ordering::Relaxed) {
                    p.set_picture(Image::from_rgba8(px));
                    p.set_has_picture(true);
                    on_played(&p, &stop, t);
                }
            });
            true
        });
        gate.open();
        if playing.fetch_sub(1, Ordering::AcqRel) == 1 {
            deliver(serial, move |p| on_ended(&p, &stop));
        }
    });
}

/// Threads that may hold the file on show open.
static READERS: AtomicUsize = AtomicUsize::new(0);

struct Reading;

impl Drop for Reading {
    fn drop(&mut self) {
        READERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs `f`, which reads the file on show, on a thread. Returns whether it started.
fn read_on_thread(name: &str, f: impl FnOnce() + Send + 'static) -> bool {
    READERS.fetch_add(1, Ordering::AcqRel);
    let reading = Reading;
    let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
        let _reading = reading;
        f();
    });
    spawned.is_ok()
}

/// Lets go of the file on show, so it can be moved or deleted.
pub fn release_file() {
    pause();
    with(|s| s.released = Some(s.serial));
    #[cfg(windows)]
    pdf::clear();
    // A little more than a reader waits for the sound and the picture to start together.
    let until = Instant::now() + Duration::from_millis(1600);
    while READERS.load(Ordering::Acquire) > 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pause() {
    with(|s| {
        if let Some(m) = s.media.as_mut() {
            m.stop.store(true, Ordering::Relaxed);
            m.playing = false;
            m.resume_after_scrub = false;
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

/// Moves to `fraction` of the video or audio. `done`: the seek bar was let go (playback resumes if it
/// was playing before the drag); otherwise it is being dragged and one frame is shown when the
/// decoder is free.
fn seek(fraction: f64, done: bool) {
    let Some(path) = current() else { return };
    let Some(tools) = video::tools() else { return };
    let job = with(|s| {
        let serial = s.serial;
        let m = s.media.as_mut()?;
        m.pos = (fraction.clamp(0.0, 1.0) * m.info.duration).max(0.0);
        if !done && m.playing {
            m.stop.store(true, Ordering::Relaxed);
        }
        let action = plan_seek(&mut m.seek_serial, &mut m.playing, &mut m.resume_after_scrub, &m.scrubbing, done);
        Some((serial, action, m.pos, m.info, m.scrubbing.clone()))
    });
    let Some((serial, action, pos, info, scrubbing)) = job else { return };
    with_ui(|_, p| {
        p.set_playing(false);
        show_time(&p, pos, info.duration);
    });
    let seek_serial = match action {
        SeekAction::Resume => {
            play();
            return;
        }
        SeekAction::Coalesced => return,
        SeekAction::Decode(n) => n,
    };
    let Some(shape) = info.picture else {
        scrubbing.store(false, Ordering::Release);
        return;
    };
    read_on_thread("preview-seek", move || {
        let (size, fps) = frames_of(shape);
        let stop = AtomicBool::new(false);
        let mut frame = None;
        let r = video::Request { start: pos, size, fps, frames: Some(1), paced: false, gate: None };
        let _ = video::stream(tools, &path, r, &stop, |px, _| {
            frame = Some(px);
            false
        });
        scrubbing.store(false, Ordering::Release);
        if let Some(px) = frame {
            deliver(serial, move |p| {
                let fresh = with(|s| s.media.as_ref().is_some_and(|m| m.seek_serial == seek_serial && !m.playing));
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
        assert_eq!(kind_of(Path::new("Song.MP3")), Kind::Audio);
        assert_eq!(kind_of(Path::new("setup.exe")), Kind::Other);
        assert_eq!(kind_of(Path::new("README")), Kind::Other);
        assert_eq!([Kind::Other, Kind::Picture, Kind::Pdf, Kind::Video, Kind::Audio].map(Kind::index), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_slow_slide_show_still_stops_soon() {
        let slides = video::Picture { width: 640, height: 360, fps: 0.1 };
        assert_eq!(frames_of(slides).1, video::MIN_FPS);
        assert_eq!(frames_of(video::Picture { fps: 25.0, ..slides }).1, 25.0);
        assert_eq!(frames_of(video::Picture { fps: 120.0, ..slides }).1, video::MAX_FPS);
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
