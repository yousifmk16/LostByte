//! Scanners. [`scan`] picks the fastest one that works for a path:
//! the MFT reader for the root of an NTFS drive when elevated, the folder walk otherwise.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, Instant};

use crate::cache::VolumeCache;
use crate::tree::Tree;

pub mod changes;
#[cfg(windows)]
pub mod journal;
pub mod live;
pub mod mft;
pub mod ntfs;
pub mod records;
pub mod relist;
#[cfg(windows)]
pub mod usn;
pub mod walk;

/// Which scanner produced a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Read the NTFS master file table directly (needs admin).
    Mft,
    /// Listed folders one by one.
    Walk,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Mft => "fast scan (MFT)",
            Method::Walk => "folder walk",
        }
    }
}

/// Shared counters a UI can poll while a scan runs on another thread.
#[derive(Debug, Default)]
pub struct Progress {
    /// Files and folders found so far.
    pub found: AtomicU64,
    /// Set by the UI to ask the scan to stop early. The MFT scanner checks it between chunks,
    /// the folder walk before each folder; both then return an error.
    pub cancel: AtomicBool,
    /// What a folder walk found so far.
    pub live: live::Live,
}

#[derive(Debug)]
pub struct ScanResult {
    pub tree: Tree,
    pub method: Method,
    /// Folders or entries that could not be read (access denied and similar).
    pub skipped: u64,
}

#[derive(Debug)]
pub struct Timed {
    pub result: ScanResult,
    pub elapsed: Duration,
    /// Why the fast scan was not used, if it was tried and failed.
    pub fast_scan_note: Option<String>,
}

#[derive(Debug)]
pub enum ScanError {
    Io(String, std::io::Error),
    NotADirectory(String),
    Mft(String),
    /// Stopped through [`Progress::cancel`].
    Cancelled,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScanError::Io(p, e) => write!(f, "{p}: {e}"),
            ScanError::NotADirectory(p) => write!(f, "{p} is not a folder"),
            ScanError::Mft(e) => write!(f, "MFT scan failed: {e}"),
            ScanError::Cancelled => write!(f, "scan cancelled"),
        }
    }
}

impl std::error::Error for ScanError {}

/// Scans `path` with the best available method and times it.
pub fn scan(path: &Path, progress: &Progress) -> Result<Timed, ScanError> {
    let _running = RunningGuard::new();
    let start = Instant::now();
    #[allow(unused_mut)]
    let mut fast_scan_note = None;

    #[cfg(windows)]
    if let Some(letter) = mft::drive_root_letter(path) {
        if crate::elevation::is_elevated() {
            match mft::scan(letter, progress) {
                Ok(result) => return Ok(Timed { result, elapsed: start.elapsed(), fast_scan_note }),
                // A cancelled scan stops here instead of starting the slow walk.
                Err(e) if progress.cancel.load(std::sync::atomic::Ordering::Relaxed) => return Err(e),
                Err(e) => fast_scan_note = Some(e.to_string()),
            }
        } else {
            fast_scan_note = Some("not running as administrator".into());
        }
    }

    let result = walk::scan(path, progress)?;
    Ok(Timed { result, elapsed: start.elapsed(), fast_scan_note })
}

/// Where a [`scan_with_cache`] result came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A full scan (MFT or folder walk).
    FullScan,
    /// The cached scan, brought up to date from the USN change journal.
    Journal(changes::ApplyStats),
}

/// The result of [`scan_with_cache`].
#[derive(Debug)]
pub struct CachedScan {
    pub timed: Timed,
    pub source: Source,
    /// Why the journal was not used, or why the cache could not be read or saved.
    pub cache_note: Option<String>,
}

/// Scans `path` using the cache in the default folder ([`crate::cache::default_dir`]):
/// for the root of an NTFS drive, the cached scan is updated from the USN journal when it can be
/// (a second or less); otherwise a full [`scan`] runs. The result is saved for next time.
///
/// To show the last result right away at startup, call [`crate::cache::load_result`] first.
pub fn scan_with_cache(path: &Path, progress: &Progress) -> Result<CachedScan, ScanError> {
    scan_with_cache_in(path, progress, &crate::cache::default_dir())
}

/// Splits a place list typed as `C:\; D:\; \\server\share` into its paths.
pub fn split_places(text: &str) -> Vec<PathBuf> {
    place_texts(text).into_iter().map(|p| PathBuf::from(&*whole_drive(p))).collect()
}

/// The places in `text`, as they are written there. Folders can have a `;` in their names, so it
/// only separates when what follows starts a new place: `C:\Photos; 2024` is one folder.
pub fn place_texts(text: &str) -> Vec<&str> {
    let begins = |rest: &str| {
        let rest = rest.trim_start();
        let place = rest.split(';').next().unwrap_or_default().trim_end();
        let b = place.as_bytes();
        place.is_empty()
            || place.eq_ignore_ascii_case("all drives")
            || b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':'
            || place.starts_with("\\\\")
            || place.starts_with('/')
    };
    let mut out = Vec::new();
    let mut from = 0;
    for (at, _) in text.match_indices(';').filter(|&(at, _)| begins(&text[at + 1..])).chain([(text.len(), "")]) {
        out.push(text[from..at].trim());
        from = at + 1;
    }
    out.retain(|p| !p.is_empty());
    out
}

/// `D:` as `D:\`. To Windows the first is the folder last used on that drive.
pub fn whole_drive(place: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) && place.ends_with(':') && mft::drive_root_letter(Path::new(place)).is_some() {
        format!("{place}\\").into()
    } else {
        place.into()
    }
}

/// Scans every path in `paths` (each with [`scan_with_cache`]) and shows them as one tree
/// under a root labelled with the list. Places that fail are left out and named in the note;
/// it fails only when none could be scanned.
pub fn scan_many_with_cache(paths: &[PathBuf], progress: &Progress) -> Result<CachedScan, ScanError> {
    scan_many_with_cache_in(paths, progress, &crate::cache::default_dir())
}

pub fn scan_many_with_cache_in(paths: &[PathBuf], progress: &Progress, cache_dir: &Path) -> Result<CachedScan, ScanError> {
    let start = Instant::now();
    if paths.len() <= 1 {
        let Some(p) = paths.first() else {
            return Err(ScanError::Cancelled);
        };
        let c = scan_with_cache_in(p, progress, cache_dir)?;
        let tree = crate::tree::Tree::combine(&p.display().to_string(), vec![c.timed.result.tree]);
        let timed = Timed {
            result: ScanResult { tree, method: c.timed.result.method, skipped: c.timed.result.skipped },
            elapsed: start.elapsed(),
            fast_scan_note: c.timed.fast_scan_note,
        };
        return Ok(CachedScan { timed, source: c.source, cache_note: c.cache_note });
    }

    let results: Vec<Result<CachedScan, ScanError>> = std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .iter()
            .map(|p| s.spawn(move || scan_with_cache_in(p, progress, cache_dir)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(ScanError::Mft("scan thread panicked".into()))))
            .collect()
    });

    if progress.cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }

    let mut trees = Vec::new();
    let mut notes = Vec::new();
    let mut skipped = 0;
    let mut method = Method::Walk;
    let mut last_err = None;
    for (p, res) in paths.iter().zip(results) {
        match res {
            Ok(c) => {
                if c.timed.result.method == Method::Mft {
                    method = Method::Mft;
                } else if trees.is_empty() {
                    method = c.timed.result.method;
                }
                skipped += c.timed.result.skipped;
                trees.push(c.timed.result.tree);
            }
            Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
            Err(e) => {
                notes.push(format!("{}: {e}", p.display()));
                last_err = Some(e);
            }
        }
    }
    if trees.is_empty() {
        return Err(last_err.unwrap_or(ScanError::Cancelled));
    }
    let label = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("; ");
    let tree = crate::tree::Tree::combine(&label, trees);
    let timed = Timed { result: ScanResult { tree, method, skipped }, elapsed: start.elapsed(), fast_scan_note: None };
    Ok(CachedScan { timed, source: Source::FullScan, cache_note: (!notes.is_empty()).then(|| format!("not scanned: {}", notes.join("; "))) })
}

/// True while any scan runs in this process, so background work can wait instead of competing for the disk.
pub fn is_running() -> bool {
    RUNNING.load(std::sync::atomic::Ordering::Relaxed) > 0
}

static RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static CACHE_SAVES: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// Runs a cache save off the scan critical path. Call [`flush_cache_saves`] before reading back
/// a cache written moments ago or when exiting the app.
pub(crate) fn spawn_cache_save(job: impl FnOnce() + Send + 'static) {
    *CACHE_SAVES.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    let res = std::thread::Builder::new().name("lostbyte-cache-save".into()).spawn(move || {
        // Also when the save panics: the app waits for it when it closes.
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                cache_save_done();
            }
        }
        let _done = Done;
        job();
    });
    if res.is_err() {
        cache_save_done();
    }
}

fn cache_save_done() {
    let mut count = CACHE_SAVES.0.lock().unwrap_or_else(|e| e.into_inner());
    *count -= 1;
    if *count == 0 {
        CACHE_SAVES.1.notify_all();
    }
}

/// Blocks until every background cache save started by [`scan_with_cache`] has finished.
pub fn flush_cache_saves() {
    let mut count = CACHE_SAVES.0.lock().unwrap_or_else(|e| e.into_inner());
    while *count > 0 {
        count = CACHE_SAVES.1.wait(count).unwrap_or_else(|e| e.into_inner());
    }
}

pub(crate) struct RunningGuard;

impl RunningGuard {
    pub(crate) fn new() -> Self {
        RUNNING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        RunningGuard
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// [`scan_with_cache`] with an explicit cache folder.
pub fn scan_with_cache_in(path: &Path, progress: &Progress, cache_dir: &Path) -> Result<CachedScan, ScanError> {
    let _running = RunningGuard::new();
    match walk::scan_pool() {
        Some(pool) => pool.install(|| scan_with_cache_here(path, progress, cache_dir)),
        None => scan_with_cache_here(path, progress, cache_dir),
    }
}

fn scan_with_cache_here(path: &Path, progress: &Progress, cache_dir: &Path) -> Result<CachedScan, ScanError> {
    use std::sync::atomic::Ordering;
    let start = Instant::now();
    let mut notes: Vec<String> = Vec::new();

    let cached = match VolumeCache::load(cache_dir, path) {
        Ok(c) => c,
        Err(e) => {
            notes.push(e.to_string());
            None
        }
    };

    // A folder has no used space to ask for: the last scan tells how much to expect.
    if progress.live.wanted && progress.live.expected.load(Ordering::Relaxed) == 0 {
        let last = cached.iter().flat_map(|c| c.table.iter()).fold(0u64, |s, (_, r)| s.saturating_add(r.size));
        progress.live.expected.store(last, Ordering::Relaxed);
    }

    #[cfg(windows)]
    if let (Some(letter), Some(mut cache)) = (mft::drive_root_letter(path), cached) {
        let updated = match cache.header.method {
            Method::Walk if !crate::elevation::is_elevated() => journal::rescan(letter, &mut cache, progress),
            _ => usn::rescan(letter, &mut cache, progress),
        };
        match updated {
            Ok(usn::RescanOutcome::Updated(r)) => {
                progress.found.store(r.result.tree.len() as u64, Ordering::Relaxed);
                progress.live.done(path, r.result.tree.node(r.result.tree.root()).size);
                let dir = cache_dir.to_path_buf();
                spawn_cache_save(move || {
                    let _ = cache.save(&dir);
                });
                let timed = Timed { result: r.result, elapsed: start.elapsed(), fast_scan_note: None };
                return Ok(CachedScan { timed, source: Source::Journal(r.stats), cache_note: join(notes) });
            }
            Ok(usn::RescanOutcome::NeedsFullScan(why)) => notes.push(format!("full scan: {why}")),
            Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
            Err(e) => notes.push(format!("full scan: {e}")),
        }
    }
    #[cfg(not(windows))]
    drop(cached);

    let timed = full_scan(path, progress, cache_dir, &mut notes)?;
    let timed = Timed { elapsed: start.elapsed(), ..timed };
    Ok(CachedScan { timed, source: Source::FullScan, cache_note: join(notes) })
}

/// Like [`scan`], saving the cache to `cache_dir` in the background: for a whole NTFS drive with
/// the record numbers and the journal position taken before the scan started.
fn full_scan(path: &Path, progress: &Progress, cache_dir: &Path, notes: &mut Vec<String>) -> Result<Timed, ScanError> {
    use std::sync::atomic::Ordering;
    let start = Instant::now();
    #[allow(unused_mut)]
    let mut fast_scan_note = None;

    #[cfg(windows)]
    if let Some(letter) = mft::drive_root_letter(path) {
        if crate::elevation::is_elevated() {
            let journal = usn::current_position(letter).map_err(|e| notes.push(format!("no journal: {e}"))).ok();
            match mft::scan_records(letter, progress) {
                Ok(table) => {
                    let root_rec = table.root();
                    let skipped = table
                        .iter()
                        .filter(|&(n, r)| n != root_rec && (r.parent == n || table.get(r.parent).is_none()))
                        .count() as u64;
                    let cache = VolumeCache {
                        header: crate::cache::CacheHeader {
                            path: crate::cache::cache_key(path),
                            volume_serial: usn::volume_serial(letter).unwrap_or(0),
                            method: Method::Mft,
                            saved_at: crate::cache::now(),
                            journal,
                            skipped,
                        },
                        table,
                        links: Vec::new(),
                    };
                    let built = cache.table.build();
                    let result = ScanResult { tree: built.tree, method: Method::Mft, skipped: built.skipped };
                    progress.live.done(path, result.tree.node(result.tree.root()).size);
                    if !progress.cancel.load(Ordering::Relaxed) {
                        let dir = cache_dir.to_path_buf();
                        spawn_cache_save(move || {
                            let _ = cache.save(&dir);
                        });
                    }
                    return Ok(Timed { result, elapsed: start.elapsed(), fast_scan_note });
                }
                Err(e) if progress.cancel.load(Ordering::Relaxed) => return Err(e),
                Err(e) => fast_scan_note = Some(e.to_string()),
            }
        } else {
            fast_scan_note = Some("not running as administrator".into());
        }
    }
    let _ = &notes;

    // The journal can only bring the scan of a whole NTFS drive up to date.
    #[cfg(windows)]
    let volume = mft::drive_root_letter(path)
        .filter(|_| walk::is_ntfs(path))
        .and_then(|letter| Some((usn::volume_serial(letter)?, journal::current_position(letter).ok()?)));
    #[cfg(not(windows))]
    let volume = None;
    let (result, walked) = walk::scan_records(path, progress)?;
    if !progress.cancel.load(Ordering::Relaxed) {
        let (path, dir) = (path.to_path_buf(), cache_dir.to_path_buf());
        spawn_cache_save(move || {
            let _ = VolumeCache::save_walk(&dir, &path, walked, volume);
        });
    }
    Ok(Timed { result, elapsed: start.elapsed(), fast_scan_note })
}

fn join(notes: Vec<String>) -> Option<String> {
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn scan_with_cache_saves_and_rescans() {
        let dir = std::env::temp_dir().join(format!("lostbyte-swc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scanned = dir.join("data");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(scanned.join("a")).unwrap();
        std::fs::write(scanned.join("a/one.bin"), [0u8; 300]).unwrap();

        let first = scan_with_cache_in(&scanned, &Progress::default(), &cache_dir).unwrap();
        assert_eq!(first.source, Source::FullScan);
        assert_eq!(first.cache_note, None);
        flush_cache_saves();
        let (cached, header) = crate::cache::load_result_in(&cache_dir, &scanned).unwrap().unwrap();
        assert_eq!(header.method, Method::Walk);
        assert_eq!(cached.tree.node(cached.tree.root()).size, 300);

        // The walk of a folder has no journal: the next call scans again and sees the change.
        std::fs::write(scanned.join("two.bin"), [0u8; 50]).unwrap();
        let second = scan_with_cache_in(&scanned, &Progress::default(), &cache_dir).unwrap();
        let t = &second.timed.result.tree;
        assert_eq!(t.node(t.root()).size, 350);
        flush_cache_saves();
        let (cached, _) = crate::cache::load_result_in(&cache_dir, &scanned).unwrap().unwrap();
        assert_eq!(cached.tree.node(cached.tree.root()).size, 350);

        // An unreadable cache is reported and replaced.
        let file = VolumeCache::path_in(&cache_dir, &scanned);
        std::fs::write(&file, b"garbage").unwrap();
        let third = scan_with_cache_in(&scanned, &Progress::default(), &cache_dir).unwrap();
        assert!(third.cache_note.unwrap().contains("unreadable"));
        flush_cache_saves();
        assert!(crate::cache::load_result_in(&cache_dir, &scanned).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod many_tests {
    use super::*;

    #[test]
    fn a_semicolon_in_a_name_does_not_make_two_places() {
        for one in [r"C:\Photos; 2024", r"C:\a;b", r"\\nas\share\x; y; z", r"D:\;x", "C:\\1;2:3"] {
            assert_eq!(place_texts(one), [one]);
        }
        assert_eq!(place_texts(r"C:\a;b ; d:; \\nas\s;1;All Drives;"), [r"C:\a;b", "d:", r"\\nas\s;1", "All Drives"]);
        assert_eq!(place_texts(" ; ;"), [""; 0]);
        // Scanned as one, beside folders with the names of its halves.
        let tmp = tempfile::tempdir().unwrap();
        let (whole, half) = (tmp.path().join("Photos; 2024"), tmp.path().join("Photos"));
        for (dir, size) in [(&whole, 100), (&half, 7)] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("x.bin"), vec![0u8; size]).unwrap();
        }
        let places = split_places(&whole.to_string_lossy());
        assert_eq!(places, [whole]);
        let tree = scan(&places[0], &Progress::default()).unwrap().result.tree;
        assert_eq!((tree.node(tree.root()).size, tree.virtual_root), (100, false));
    }

    #[test]
    fn several_places_in_one_tree() {
        let base = std::env::temp_dir().join(format!("lostbyte-many-{}", std::process::id()));
        let (a, b, cache) = (base.join("a"), base.join("b"), base.join("cache"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.bin"), [0u8; 100]).unwrap();
        std::fs::write(b.join("y.bin"), [0u8; 50]).unwrap();
        let text = format!("{}; {} ;{}", a.display(), b.display(), base.join("missing").display());
        let places = split_places(&text);
        assert_eq!(places.len(), 3);
        let r = scan_many_with_cache_in(&places, &Progress::default(), &cache).unwrap();
        let t = &r.timed.result.tree;
        assert!(t.virtual_root);
        assert_eq!(t.node(t.root()).size, 150);
        assert!(r.cache_note.unwrap().contains("missing"));
        let first = t.children(t.root()).start;
        assert_eq!(t.path_buf(t.children(first).start), a.join("x.bin"));
        assert!(scan_many_with_cache_in(&[base.join("missing")], &Progress::default(), &cache).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
