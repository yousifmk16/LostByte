//! Runs a scan on a background thread and hands the result back to the UI thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use lostbyte_core::cache;
use lostbyte_core::classify::Labels;
use lostbyte_core::classify::store;
use lostbyte_core::deleted;
use lostbyte_core::scan::live::Live;
use lostbyte_core::scan::{self, Progress, ScanError, Source, Timed};
use lostbyte_core::tree::{NodeId, Tree};
use rayon::prelude::*;

use crate::map::view::LiveMap;

/// Everything the UI needs from one finished scan.
pub struct Outcome {
    pub result: Result<Timed, ScanError>,
    /// What the pages show about its tree (computed off the UI thread).
    pub derived: Derived,
    /// Where the result came from, for the status bar: "updated from the change journal ...",
    /// "last scan from ...", or why the cache was not used.
    pub note: Option<String>,
    /// Set when this is the saved result of an earlier scan shown at startup.
    pub cached_at: Option<i64>,
}

/// Totals, colors, labels and lists worked out from a tree.
#[derive(Default)]
pub struct Derived {
    /// Bytes and file count per extension, largest first.
    pub breakdown: Vec<(String, u64, u64)>,
    /// Main kind of every folder, by node id, for treemap colors (see `filetype::folder_kinds`).
    pub kinds: Vec<u8>,
    /// Deep scan labels of the tree (made before the tree is shown, so no delete is ever
    /// offered without them).
    pub labels: Labels,
    /// Total hidden bytes.
    pub hidden_bytes: u64,
    /// Visible sizes per node when the tree contains hidden items.
    pub visible_sizes: Option<Vec<u64>>,
    /// Biggest files for hidden off / hidden on.
    pub biggest_visible: Vec<NodeId>,
    pub biggest_all: Vec<NodeId>,
    /// Their rows.
    pub biggest_items: [Vec<crate::FileItem>; 2],
}

/// Works out what the pages show about `tree`, a scan of `path`. What Windows needs to run is
/// hidden in it from here on. The labels are kept in `cache_dir` for the next time.
pub fn derive(tree: &mut Tree, path: &std::path::Path, cache_dir: &std::path::Path) -> Derived {
    let needed = lostbyte_core::classify::Needed::here().in_tree(tree);
    tree.hide(&needed);
    let tree = &*tree;
    let ((breakdown, kinds), ((labels, _), (hidden_bytes, visible_sizes, biggest_visible, biggest_all))) =
        rayon::join(
            || rayon::join(|| tree.extension_breakdown(), || crate::filetype::folder_kinds(tree)),
            || {
                rayon::join(
                    || store::label_with_cache(tree, path, cache_dir),
                    || {
                        let (hidden_files, hidden_bytes) = tree.hidden_total();
                        let (visible_sizes, (biggest_visible, biggest_all)) = rayon::join(
                            || (hidden_files > 0).then(|| lostbyte_core::treemap::visible_sizes(tree, tree.root())),
                            || {
                                rayon::join(
                                    || crate::finder::biggest_files(tree, crate::finder::BIGGEST, false),
                                    || crate::finder::biggest_files(tree, crate::finder::BIGGEST, true),
                                )
                            },
                        );
                        (hidden_bytes, visible_sizes, biggest_visible, biggest_all)
                    },
                )
            },
        );
    let items = |ids: &[NodeId]| ids.par_iter().map(|&id| crate::finder::item(tree, &kinds, id)).collect();
    let biggest_items = [items(&biggest_visible), items(&biggest_all)];
    Derived {
        breakdown,
        biggest_items,
        kinds,
        labels,
        hidden_bytes,
        visible_sizes,
        biggest_visible,
        biggest_all,
    }
}

/// The text typed in the scan picker with "All drives" swapped for the drive roots
/// (read here, on the scan's own thread, so the UI never waits for a slow drive).
fn expand(path: &std::path::Path) -> PathBuf {
    let text = path.to_string_lossy();
    PathBuf::from(crate::places::expand(&text, || {
        crate::places::all_drive_roots(&lostbyte_core::space::list_volumes().unwrap_or_default())
    }))
}

/// The saved scan of `path`, its date and, for several places, the ones with no saved scan
/// yet. Several places are shown as one tree (the same tree a scan of them makes), dated by
/// the oldest.
fn load_saved(path: &std::path::Path) -> Option<(lostbyte_core::scan::ScanResult, i64, Vec<PathBuf>)> {
    let places = scan::split_places(&path.to_string_lossy());
    if places.len() <= 1 {
        return cache::load_result(path).ok().flatten().map(|(r, h)| (r, h.saved_at, Vec::new()));
    }
    let loaded: Vec<(PathBuf, Option<(lostbyte_core::scan::ScanResult, cache::CacheHeader)>)> = places
        .into_par_iter()
        .map(|p| {
            let res = cache::load_result(&p).ok().flatten();
            (p, res)
        })
        .collect();
    let (mut saved, mut found, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for (p, res) in loaded {
        match res {
            Some(s) => {
                saved.push(s);
                found.push(p);
            }
            None => missing.push(p),
        }
    }
    if saved.len() == 1 {
        return saved.pop().map(|(r, h)| (r, h.saved_at, missing));
    }
    let first = saved.first()?;
    let (method, saved_at) = (first.0.method, saved.iter().map(|(_, h)| h.saved_at).min()?);
    let skipped = saved.iter().map(|(r, _)| r.skipped).sum();
    let label = found.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("; ");
    let tree = lostbyte_core::tree::Tree::combine(&label, saved.into_iter().map(|(r, _)| r.tree).collect());
    Some((lostbyte_core::scan::ScanResult { tree, method, skipped }, saved_at, missing))
}

/// Brings what LostByte deleted, shrunk or put back since `tree` was saved up to date in it. A scan that ran while
/// something was deleted may still list it, so this looks back an hour before the save.
fn leave_out_deleted(tree: &mut Tree, saved_at: i64, cache_dir: &std::path::Path) {
    let noted = deleted::noted_since(cache_dir, saved_at - 3600);
    let changes = if noted.is_empty() { Default::default() } else { deleted::changes(tree, &noted) };
    if !changes.is_empty() {
        *tree = tree.with(&changes).0;
    }
}

/// A scan that is running.
pub struct Running {
    pub progress: Arc<Progress>,
    pub started: Instant,
}

/// How often a running scan is looked at for the map.
const LOOK: std::time::Duration = std::time::Duration::from_millis(90);

/// Used bytes of the drives `paths`; 0 when one of them is a folder, or does not tell.
fn used(paths: &[PathBuf]) -> u64 {
    let of = |p: &PathBuf| {
        scan::mft::drive_root_letter(p)?;
        crate::shrink_view::space::free_and_total(p).map(|(free, total)| total.saturating_sub(free))
    };
    paths.iter().map(of).sum::<Option<u64>>().unwrap_or(0)
}

/// Hands `live` what `progress` knows, again and again until `done`. `live` tells whether anybody
/// still wants it.
fn watch(progress: &Progress, label: &str, done: &AtomicBool, live: impl Fn(LiveMap) -> bool) {
    let mut last = 0;
    loop {
        std::thread::sleep(LOOK);
        if done.load(Ordering::Relaxed) {
            return;
        }
        let Some(now) = progress.live.now(label).filter(|n| n.read > last) else { continue };
        last = now.read;
        let kinds = crate::filetype::folder_kinds(&now.tree);
        let share = if now.expected > 0 { (now.read as f64 / now.expected as f64) as f32 } else { 1.0 };
        if done.load(Ordering::Relaxed) || !live(LiveMap { tree: now.tree, kinds, share }) {
            return;
        }
    }
}

/// Starts scanning `path`. `live` gets what was found so far, several times a second, without what
/// is hidden for `skip_hidden`. `deliver` runs on the scan thread when done; it must hand the
/// outcome to the UI thread itself (the app uses `slint::invoke_from_event_loop`).
pub fn spawn(
    path: PathBuf,
    skip_hidden: bool,
    live: impl Fn(LiveMap) -> bool + Send + 'static,
    deliver: impl FnOnce(Outcome) + Send + 'static,
) -> std::io::Result<Running> {
    let progress = Arc::new(Progress { live: Live::new(0, skip_hidden), ..Progress::default() });
    let p = progress.clone();
    std::thread::Builder::new()
        .name("lostbyte-scan".into())
        .spawn(move || {
            let began = Instant::now();
            let path = expand(&path);
            let places = scan::split_places(&path.to_string_lossy());
            p.live.expected.store(used(&places), Ordering::Relaxed);
            let done = Arc::new(AtomicBool::new(false));
            let label = places.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("; ");
            let (seen, end) = (p.clone(), done.clone());
            // Without it the map only comes at the end.
            let _ = std::thread::Builder::new().name("lostbyte-live".into()).spawn(move || watch(&seen, &label, &end, live));
            let scanned = if places.len() > 1 {
                scan::scan_many_with_cache(&places, &p)
            } else {
                scan::scan_with_cache(&path, &p)
            };
            done.store(true, Ordering::Relaxed);
            let (mut result, note) = match scanned {
                Ok(c) => {
                    let note = match (&c.source, c.cache_note) {
                        (Source::Journal(st), _) => Some(format!(
                            "updated from the change journal ({} changes)",
                            lostbyte_core::format::count(st.records)
                        )),
                        (Source::FullScan, n) => n,
                    };
                    (Ok(c.timed), note)
                }
                Err(e) => (Err(e), None),
            };
            let derived = match &mut result {
                Ok(timed) => {
                    let derived = derive(&mut timed.result.tree, &path, &cache::default_dir());
                    // The time shown is what a person waited for.
                    timed.elapsed = began.elapsed();
                    derived
                }
                Err(_) => Derived::default(),
            };
            deliver(Outcome {
                result,
                derived,
                note,
                cached_at: None,
            });
        })?;
    Ok(Running {
        progress,
        started: Instant::now(),
    })
}

/// Loads the saved result of the last scan of `path` on a background thread. `deliver` runs only
/// when there is one; a missing or unreadable cache is silently ignored (a rescan replaces it).
pub fn spawn_cached(
    path: PathBuf,
    deliver: impl FnOnce(Outcome) + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("lostbyte-cache".into())
        .spawn(move || {
            let path = expand(&path);
            let Some((mut result, saved_at, missing)) = load_saved(&path) else {
                return;
            };
            leave_out_deleted(&mut result.tree, saved_at, &cache::default_dir());
            let note = (!missing.is_empty()).then(|| {
                let names: Vec<String> = missing.iter().map(|p| p.display().to_string()).collect();
                format!("not in the saved scan yet: {}", names.join(", "))
            });
            let derived = derive(&mut result.tree, &path, &cache::default_dir());
            let result = Ok(Timed {
                result,
                elapsed: std::time::Duration::ZERO,
                fast_scan_note: None,
            });
            deliver(Outcome {
                result,
                derived,
                note,
                cached_at: Some(saved_at),
            });
        })?;
    Ok(())
}

/// Quotes one argument for a Windows command line (CommandLineToArgvW rules), so that
/// a path like `C:\` survives the elevated restart: backslashes before a quote are doubled.
pub fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
                continue;
            }
            _ => {}
        }
        if c != '\\' {
            out.extend(std::iter::repeat_n('\\', backslashes));
            backslashes = 0;
            out.push(c);
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_windows_arg("C:\\"), "\"C:\\\\\"");
        assert_eq!(quote_windows_arg("D:\\My Files"), "\"D:\\My Files\"");
        assert_eq!(quote_windows_arg("a\\\\b"), "\"a\\\\b\"");
        assert_eq!(quote_windows_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
    }

    #[test]
    fn scans_a_temp_folder_in_the_background() {
        let dir = std::env::temp_dir().join(format!("lostbyte-app-scan-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.mp4"), vec![0u8; 4000]).unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), vec![0u8; 100]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        spawn(dir.clone(), false, |_| true, move |o| tx.send(o).unwrap()).unwrap();
        let outcome = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        let timed = outcome.result.unwrap();
        assert_eq!(timed.result.tree.node(timed.result.tree.root()).size, 4100);
        assert_eq!(outcome.derived.breakdown[0].0, "mp4");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_saved_scan_does_not_bring_deleted_items_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cache_dir) = (tmp.path().join("data"), tmp.path().join("cache"));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.bin"), vec![0u8; 400]).unwrap();
        std::fs::write(dir.join("sub").join("b.bin"), vec![0u8; 100]).unwrap();
        scan::scan_with_cache_in(&dir, &Progress::default(), &cache_dir).unwrap();
        scan::flush_cache_saves();
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        let size = |noted: bool| {
            let (mut saved, header) = cache::load_result_in(&cache_dir, &dir).unwrap().unwrap();
            if noted {
                deleted::note(&cache_dir, &[dir.join("sub")], cache::now()).unwrap();
            }
            leave_out_deleted(&mut saved.tree, header.saved_at, &cache_dir);
            saved.tree.node(saved.tree.root()).size
        };
        assert_eq!(size(false), 500, "the saved scan is as old as it was");
        assert_eq!(size(true), 400);
    }
}
