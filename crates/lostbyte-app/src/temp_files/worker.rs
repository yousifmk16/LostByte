//! Long operations, each run on its own thread: emptying temporary-file folders, and moving
//! an item to the Recycle Bin (asked for on Analyze). The UI polls `Control` for progress and
//! gets one `Done` at the end.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lostbyte_core::classify;
use lostbyte_core::format;

use crate::recycle_bin::{self, Bin};

/// Places that never go to the bin, warning or not: the bin itself, System Volume Information
/// and the NTFS metadata files at a drive's top (Windows would refuse or break).
fn never_moved(path: &Path) -> bool {
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    comps.iter().any(|c| c == "$recycle.bin" || c == "system volume information")
        || (comps.len() == 1 && comps[0].starts_with('$'))
}

/// Why `path` must not be moved to the bin: a drive root, the bin or the volume's own system
/// files, a path that runs through a symbolic link or junction (it would act on files
/// elsewhere), or part of Windows when the strong warning was not accepted (`windows_ok`).
pub fn trash_refusal(path: &Path, windows_ok: bool) -> Option<String> {
    if !path.is_absolute() || path.parent().is_none() {
        return Some(format!("{} is not a file or folder LostByte moves", path.display()));
    }
    if never_moved(path) {
        return Some(format!("{} is part of the drive's own system files; left alone", path.display()));
    }
    if !windows_ok && classify::path_label_here(path) == classify::Label::Windows {
        return Some(format!("{} is part of Windows; left alone", path.display()));
    }
    let link = path
        .ancestors()
        .skip(1)
        .filter(|a| a.parent().is_some())
        .find(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()));
    link.map(|l| format!("{} is reached through the link {}; left alone", path.display(), l.display()))
}

/// What to do.
#[derive(Debug, Clone)]
pub enum Op {
    /// Move a file or folder to the Recycle Bin. `windows_ok`: the user accepted the strong
    /// warning for an item that is part of Windows.
    Trash {
        path: PathBuf,
        size: u64,
        windows_ok: bool,
    },
    /// Several files or folders picked together (path, size).
    TrashMany {
        items: Vec<(PathBuf, u64)>,
        windows_ok: bool,
    },
    /// Files or folders to delete for good (path, size), logged for History.
    Erase { items: Vec<(PathBuf, u64)>, log: PathBuf },
    /// Compresses files and folders in place with Windows, or takes that back.
    Pack { items: Vec<PathBuf>, undo: bool },
    /// Empties temporary-file folders (deleted for good, logged for History).
    CleanTemp {
        places: Vec<(super::temp::Place, PathBuf)>,
        /// Build folders to delete whole.
        builds: Vec<PathBuf>,
        /// Bytes that may go, for the progress bar.
        size: u64,
        log: PathBuf,
    },
    /// Deletes everything in the Recycle Bin of every drive for good.
    EmptyBin { bin: Bin, log: PathBuf },
}

impl Op {
    /// Strip label, e.g. "CLEANING".
    pub fn label(&self) -> &'static str {
        match self {
            Op::Trash { .. } | Op::TrashMany { .. } => "RECYCLING",
            Op::Erase { .. } => "DELETING",
            Op::Pack { undo: false, .. } => "COMPRESSING",
            Op::Pack { undo: true, .. } => "UNCOMPRESSING",
            Op::CleanTemp { .. } => "CLEANING",
            Op::EmptyBin { .. } => "EMPTYING",
        }
    }

    /// The item shown in the strip.
    pub fn item(&self) -> String {
        let name = |p: &Path| {
            p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            )
        };
        match self {
            Op::Trash { path, .. } => name(path),
            Op::Erase { items, .. } if items.len() == 1 => name(&items[0].0),
            Op::Pack { items, .. } if items.len() == 1 => name(&items[0]),
            Op::TrashMany { items, .. } | Op::Erase { items, .. } => format!("{} items", items.len()),
            Op::Pack { items, .. } => format!("{} items", items.len()),
            Op::EmptyBin { .. } => "Recycle Bin".into(),
            Op::CleanTemp { places, builds, .. } => match (places.as_slice(), builds.as_slice()) {
                ([(p, _)], []) => p.label().to_string(),
                ([], [b]) => b.display().to_string(),
                (_, []) => format!("{} temporary-file folders", places.len()),
                _ => format!("{} locations", places.len() + builds.len()),
            },
        }
    }

    /// Where it deletes: the items, or the folders it empties.
    pub fn paths(&self) -> Vec<PathBuf> {
        match self {
            Op::Trash { path, .. } => vec![path.clone()],
            Op::TrashMany { items, .. } | Op::Erase { items, .. } => items.iter().map(|(p, _)| p.clone()).collect(),
            Op::Pack { .. } => Vec::new(),
            Op::EmptyBin { .. } => recycle_bin::folders(),
            Op::CleanTemp { places, builds, .. } => places.iter().map(|(_, p)| p).chain(builds).cloned().collect(),
        }
    }

    /// Whether the run can be stopped part way, and what the button says.
    pub fn cancel_text(&self) -> Option<&'static str> {
        match self {
            Op::Trash { .. } | Op::TrashMany { .. } | Op::EmptyBin { .. } => None,
            Op::Erase { .. } | Op::Pack { .. } | Op::CleanTemp { .. } => Some("Stop"),
        }
    }
}

/// Shared between the worker and the UI.
#[derive(Debug, Default)]
pub struct Control {
    pub cancel: Arc<AtomicBool>,
    pub done: Arc<AtomicU64>,
    pub total: AtomicU64,
}

/// How the run ended, and what changed on disk.
#[derive(Debug, Clone, Default)]
pub struct Done {
    pub ok: bool,
    /// One sentence for the strip and the notice.
    pub message: String,
    /// Items moved to the Recycle Bin and build folders deleted.
    pub gone: Vec<PathBuf>,
}

/// Runs `op` on a new thread; `finish` gets the result on that thread.
pub fn start(op: Op, control: Arc<Control>, finish: impl FnOnce(Done) + Send + 'static) {
    std::thread::Builder::new()
        .name("temp-files-op".into())
        .spawn(move || {
            let paths = op.paths();
            let done = run(op, &control);
            // Saved scans still list what is gone now.
            if !paths.is_empty() {
                let _ = lostbyte_core::deleted::note(&lostbyte_core::cache::default_dir(), &paths, lostbyte_core::cache::now());
            }
            finish(done);
        })
        .expect("spawn temporary files thread");
}

fn run(op: Op, c: &Control) -> Done {
    match op {
        Op::Trash { path, size, windows_ok } => trash(&path, size, windows_ok, c),
        Op::TrashMany { items, windows_ok } => trash_many(&items, windows_ok, c),
        Op::Erase { items, log } => erase(items, &log, c),
        Op::Pack { items, undo } => pack(&items, undo, c),
        Op::CleanTemp { places, builds, size, log } => clean_temp(&places, &builds, size, &log, c),
        Op::EmptyBin { bin, log } => empty_bin(bin, &log, c),
    }
}

fn empty_bin(asked: Bin, log: &Path, c: &Control) -> Done {
    // What was in it a moment ago, which can be more than when the question opened.
    let before = recycle_bin::measure().unwrap_or(asked);
    c.total.store(before.bytes.max(1), Ordering::Relaxed);
    let (left, problem) = match recycle_bin::empty() {
        Ok(left) => (left, None),
        Err(e) => (recycle_bin::measure().unwrap_or(before), Some(e)),
    };
    let entry = super::temp::LogEntry {
        time: lostbyte_core::cache::now().max(0) as u64,
        place: super::temp::BIN.into(),
        path: "All drives".into(),
        freed: before.bytes.saturating_sub(left.bytes),
        deleted: before.items.saturating_sub(left.items),
        skipped: left.items,
    };
    let mut message = if entry.deleted == 0 && left.items == 0 {
        "The Recycle Bin was empty already.".to_string()
    } else if left.items == 0 {
        format!("Emptied the Recycle Bin. Freed {}.", format::bytes(entry.freed))
    } else {
        format!("Freed {} from the Recycle Bin. {} could not be deleted.", format::bytes(entry.freed), format::count(left.items))
    };
    let mut problems: Vec<String> = problem.map(|e| format!("Windows says: {e}")).into_iter().collect();
    if entry.deleted > 0
        && let Err(e) = super::temp::append_log(log, &entry)
    {
        problems.push(format!("History not updated: {e}"));
    }
    add_problems(&mut message, &problems);
    Done { ok: problems.is_empty() && left.items == 0, message, ..Done::default() }
}

/// Deletes each item for good; one that is refused or fails does not stop the rest.
fn erase(items: Vec<(PathBuf, u64)>, log: &Path, c: &Control) -> Done {
    use super::{builds, temp};
    let items = prune_nested(items);
    c.total.store(items.iter().map(|i| i.1).sum::<u64>().max(1), Ordering::Relaxed);
    let freed = lostbyte_core::safe_dir::Freed::new(&c.done);
    let (mut gone, mut problems, mut bytes) = (Vec::new(), Vec::new(), 0);
    for (path, _) in &items {
        if c.cancel.load(Ordering::Relaxed) {
            break;
        }
        // Parts of Windows are never deleted for good.
        if let Some(why) = trash_refusal(path, false) {
            problems.push(why);
            continue;
        }
        match builds::erase(path, &c.cancel, &freed) {
            Ok(r) => {
                bytes += r.freed;
                let entry = temp::LogEntry {
                    time: lostbyte_core::cache::now().max(0) as u64,
                    place: temp::ERASED.into(),
                    path: path.display().to_string(),
                    freed: r.freed,
                    deleted: r.deleted,
                    skipped: r.in_use,
                };
                if r.deleted > 0
                    && let Err(e) = temp::append_log(log, &entry)
                {
                    problems.push(format!("History not updated: {e}"));
                }
                if lostbyte_core::deleted::is_gone(path) {
                    gone.push(path.clone());
                } else if !c.cancel.load(Ordering::Relaxed) {
                    problems.push(format!("{} is in use, locked or partly unreadable.", path.display()));
                }
            }
            Err(e) => problems.push(format!("Could not delete {}: {e}", path.display())),
        }
    }
    let mut message = match (items.as_slice(), gone.as_slice()) {
        ([_], [one]) => format!("Deleted {} permanently. Freed {}.", one.display(), format::bytes(bytes)),
        _ => format!("Deleted {} of {} items permanently. Freed {}.", gone.len(), items.len(), format::bytes(bytes)),
    };
    if c.cancel.load(Ordering::Relaxed) {
        message.push_str(" Stopped before the end.");
    }
    add_problems(&mut message, &problems);
    Done { ok: problems.is_empty(), message, gone }
}

fn add_problems(message: &mut String, problems: &[String]) {
    if let Some(first) = problems.first() {
        message.push_str(&format!(" {first}"));
        if problems.len() > 1 {
            message.push_str(&format!(" (and {} more)", problems.len() - 1));
        }
    }
}

fn pack(items: &[PathBuf], undo: bool, c: &Control) -> Done {
    use super::pack;
    let mut problems = Vec::new();
    let items = items
        .iter()
        .filter(|p| match trash_refusal(p, false) {
            Some(why) => {
                problems.push(why);
                false
            }
            None => true,
        })
        .map(|p| (p.clone(), ()))
        .collect::<Vec<_>>();
    // A file chosen together with its folder counts once.
    let items: Vec<PathBuf> = prune_nested(items).into_iter().map(|i| i.0).collect();
    let mut unread = Vec::new();
    let files = pack::files(&items, &c.cancel, &mut unread);
    problems.extend(unread.iter().map(|p| format!("Could not read {}.", p.display())));
    let total: u64 = files.iter().map(|f| f.1).sum();
    c.total.store(total.max(1), Ordering::Relaxed);
    let (mut before, mut after) = (0, 0);
    for group in pack::groups(&files) {
        if c.cancel.load(Ordering::Relaxed) {
            break;
        }
        let was = pack::on_disk(group);
        if let Err(e) = pack::run(group.iter().map(|f| f.0.as_path()), undo) {
            problems.push(format!("Windows' compression could not start: {e}"));
            break;
        }
        before += was;
        after += pack::on_disk(group);
        c.done.fetch_add(group.iter().map(|f| f.1).sum(), Ordering::Relaxed);
    }
    let mut message = if files.is_empty() {
        "No file there can be compressed by Windows.".to_string()
    } else if undo && after <= before {
        "Nothing changed: no file there was compressed by Windows, or Windows could not take it back.".to_string()
    } else if undo {
        format!("Took Windows compression back: {} on disk before, {} now.", format::bytes(before), format::bytes(after))
    } else if after < before {
        format!("Compressed with Windows: freed {}. The files open as before.", format::bytes(before - after))
    } else {
        "Windows could not make this any smaller.".to_string()
    };
    if c.cancel.load(Ordering::Relaxed) {
        message.push_str(" Stopped before the end.");
    }
    add_problems(&mut message, &problems);
    Done { ok: problems.is_empty(), message, ..Done::default() }
}

fn clean_temp(places: &[(super::temp::Place, PathBuf)], build_dirs: &[PathBuf], size: u64, log: &Path, c: &Control) -> Done {
    use super::{builds, temp};
    c.total.store(size.max(1), Ordering::Relaxed);
    let now = std::time::SystemTime::now();
    let mut total = temp::Report::default();
    let mut problems = Vec::new();
    // One for the whole run: a file can have one name in each of two folders.
    let freed = lostbyte_core::safe_dir::Freed::new(&c.done);
    for (place, dir) in places {
        if c.cancel.load(Ordering::Relaxed) {
            break;
        }
        match temp::clean(dir, place.keep_newer_than(), now, &c.cancel, &freed) {
            Ok(r) => {
                total.add(&r);
                let entry = temp::LogEntry {
                    time: now.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
                    place: place.label().into(),
                    path: dir.display().to_string(),
                    freed: r.freed,
                    deleted: r.deleted,
                    skipped: r.skipped(),
                };
                if r.deleted > 0
                    && let Err(e) = temp::append_log(log, &entry)
                {
                    problems.push(format!("History not updated: {e}"));
                }
            }
            Err(e) => problems.push(format!("{}: {e}", place.label())),
        }
    }
    let (mut gone, mut kept) = (Vec::new(), 0);
    for dir in build_dirs {
        if c.cancel.load(Ordering::Relaxed) {
            break;
        }
        let refused = trash_refusal(dir, false)
            .or_else(|| builds::in_off_limits(dir).then(|| format!("{} belongs to a program; left alone", dir.display())));
        if let Some(why) = refused {
            problems.push(why);
            continue;
        }
        match builds::remove(dir, &c.cancel, &freed) {
            Ok(r) => {
                total.deleted += r.deleted;
                total.freed += r.freed;
                kept += r.kept;
                problems.extend(partly(dir, &r));
                let entry = temp::LogEntry {
                    time: now.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
                    place: temp::BUILD.into(),
                    path: dir.display().to_string(),
                    freed: r.freed,
                    deleted: r.deleted,
                    skipped: r.in_use + r.kept,
                };
                if r.deleted > 0
                    && let Err(e) = temp::append_log(log, &entry)
                {
                    problems.push(format!("History not updated: {e}"));
                }
                if r.in_use == 0 && !c.cancel.load(Ordering::Relaxed) {
                    gone.push(dir.clone());
                }
            }
            Err(e) => problems.push(e.to_string()),
        }
    }
    let (one, many) = if build_dirs.is_empty() { ("temporary file", "temporary files") } else { ("file", "files") };
    let mut message = format!(
        "Freed {} by deleting {} {}.",
        format::bytes(total.freed),
        format::count(total.deleted),
        if total.deleted == 1 { one } else { many }
    );
    if kept > 0 {
        message.push_str(&format!(" Kept {} that Cargo did not make.", format::count(kept)));
    }
    if total.in_use + total.links > 0 {
        message.push_str(&format!(
            " {} skipped because they are in use or locked.",
            format::count(total.in_use + total.links)
        ));
    }
    if total.recent > 0 {
        message.push_str(&format!(
            " {} changed in the last 24 hours kept.",
            format::count(total.recent)
        ));
    }
    if c.cancel.load(Ordering::Relaxed) {
        message.push_str(" Stopped before the end.");
    }
    if let Some(p) = problems.first() {
        message.push_str(&format!(" {p}"));
    }
    if problems.len() > 1 {
        let more = problems.len() - 1;
        message.push_str(&format!(" {} more {}.", format::count(more as u64), if more == 1 { "problem" } else { "problems" }));
    }
    Done {
        ok: problems.is_empty(),
        message,
        gone,
    }
}

/// What to say about a build folder that is not all gone although it should be.
fn partly(dir: &Path, r: &super::builds::Removed) -> Option<String> {
    (r.in_use > 0).then(|| {
        format!(
            "{} was only partly deleted: {} in use, locked or unreadable.",
            dir.display(),
            if r.in_use == 1 { "1 item in it is".to_string() } else { format!("{} items in it are", format::count(r.in_use)) }
        )
    })
}

fn fail(message: String) -> Done {
    Done {
        ok: false,
        message,
        ..Done::default()
    }
}

fn trash(path: &Path, size: u64, windows_ok: bool, c: &Control) -> Done {
    c.total.store(size.max(1), Ordering::Relaxed);
    if let Some(why) = trash_refusal(path, windows_ok) {
        return fail(why);
    }
    match crate::shrink_view::recycler().recycle(path) {
        Ok(()) => {
            c.done.store(size.max(1), Ordering::Relaxed);
            Done {
                ok: true,
                message: format!(
                    "Moved {} ({}) to the Recycle Bin. The space comes back when the bin is emptied.",
                    path.display(),
                    format::bytes(size)
                ),
                gone: vec![path.to_path_buf()],
            }
        }
        Err(e) => fail(format!(
            "Could not move {} to the Recycle Bin: {e}",
            path.display()
        )),
    }
}

fn norm_path(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(p.to_string_lossy().replace('/', "\\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        p.to_path_buf()
    }
}

/// Drops any path whose parent folder is also in `items`, so recycling both does not fail on
/// the already-moved child or double-count its size.
pub fn prune_nested<T>(items: Vec<(PathBuf, T)>) -> Vec<(PathBuf, T)> {
    let norms: Vec<PathBuf> = items.iter().map(|(p, _)| norm_path(p)).collect();
    let all: HashSet<&Path> = norms.iter().map(PathBuf::as_path).collect();
    let mut seen = HashSet::new();
    let nested = |p: &Path| p.ancestors().skip(1).any(|a| all.contains(a));
    std::iter::zip(items, &norms).filter(|(_, p)| !nested(p) && seen.insert(p.as_path())).map(|(item, _)| item).collect()
}

/// Moves each item to the Recycle Bin; one that is refused or fails does not stop the rest.
fn trash_many(items: &[(PathBuf, u64)], windows_ok: bool, c: &Control) -> Done {
    let items = prune_nested(items.to_vec());
    let total: u64 = items.iter().map(|i| i.1.max(1)).sum();
    c.total.store(total.max(1), Ordering::Relaxed);
    let mut gone = Vec::new();
    let mut problems = Vec::new();
    let mut moved = 0u64;
    let mut done = 0u64;
    for (path, size) in &items {
        let one = trash(path, *size, windows_ok, &Control::default());
        if one.ok {
            moved += size;
            gone.extend(one.gone);
        } else {
            problems.push(one.message);
        }
        done += (*size).max(1);
        c.done.store(done, Ordering::Relaxed);
    }
    let mut message = format!(
        "Moved {} of {} items ({}) to the Recycle Bin. The space comes back when the bin is emptied.",
        gone.len(),
        items.len(),
        format::bytes(moved)
    );
    if let Some(first) = problems.first() {
        message.push_str(&format!(" Not moved: {first}"));
        if problems.len() > 1 {
            message.push_str(&format!(" (and {} more)", problems.len() - 1));
        }
    }
    Done { ok: problems.is_empty(), message, gone }
}

/// Opens the folder holding `path` in the file manager, selecting the item on Windows.
pub fn open_folder(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("lostbyte-temp-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn emptying_the_bin_says_what_came_back_and_goes_into_history() {
        use crate::recycle_bin::pretend;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        pretend::set(Bin { bytes: 3 << 20, items: 4 });
        // The question was asked when less was in it.
        let done = run(Op::EmptyBin { bin: Bin { bytes: 1, items: 1 }, log: log.clone() }, &Control::default());
        assert!(done.ok);
        assert_eq!(done.message, "Emptied the Recycle Bin. Freed 3.0 MB.");
        assert_eq!(pretend::get(), Some(Bin::default()));
        let logged = super::super::temp::read_log(&log);
        assert_eq!(logged.len(), 1);
        assert_eq!((logged[0].freed, logged[0].deleted), (3 << 20, 4));
        // Empty already: nothing new in History.
        let done = run(Op::EmptyBin { bin: Bin { bytes: 1, items: 1 }, log: log.clone() }, &Control::default());
        assert_eq!(done.message, "The Recycle Bin was empty already.");
        assert_eq!(super::super::temp::read_log(&log).len(), 1);
    }

    /// Stopped halfway, every file is either gone and counted or whole, and History says so.
    #[test]
    fn a_clean_up_stopped_halfway_counts_what_went_and_leaves_the_rest_whole() {
        use super::super::temp::{Place, read_log};
        let tmp = tempfile::tempdir().unwrap();
        let (dir, log) = (tmp.path().join("Temp"), tmp.path().join("log.jsonl"));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9 * 24 * 3600);
        const FILES: usize = 3000;
        for i in 0..FILES {
            let f = dir.join(format!("d{}", i % 30)).join(format!("{i}.tmp"));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, [7u8; 100]).unwrap();
            let times = std::fs::FileTimes::new().set_modified(old).set_accessed(old);
            #[cfg(windows)]
            let times = std::os::windows::fs::FileTimesExt::set_created(times, old);
            std::fs::File::options().write(true).open(&f).unwrap().set_times(times).unwrap();
        }
        std::fs::write(dir.join("new.tmp"), "today").unwrap();
        let op = Op::CleanTemp { places: vec![(Place::UserTemp, dir.clone())], builds: Vec::new(), size: 300_000, log: log.clone() };
        let control = Control::default();
        let done = std::thread::scope(|s| {
            s.spawn(|| {
                while control.done.load(Ordering::Relaxed) == 0 {
                    std::hint::spin_loop();
                }
                control.cancel.store(true, Ordering::Relaxed);
            });
            run(op.clone(), &control)
        });
        assert!(done.ok && done.message.contains("Stopped before the end."), "{}", done.message);
        let left = || {
            let folders = std::fs::read_dir(&dir).unwrap().filter_map(|e| std::fs::read_dir(e.unwrap().path()).ok());
            folders.flatten().map(|f| std::fs::read(f.unwrap().path()).unwrap()).collect::<Vec<_>>()
        };
        let rest = left();
        assert!(!rest.is_empty() && rest.len() < FILES, "{} left", rest.len());
        assert!(rest.iter().all(|f| f == &[7u8; 100]));
        let went = (FILES - rest.len()) as u64;
        let logged = read_log(&log);
        assert_eq!((logged.len(), logged[0].deleted, logged[0].freed), (1, went, went * 100));
        // And once more, to the end.
        assert!(run(op, &Control::default()).ok);
        assert!(left().is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("new.tmp")).unwrap(), "today", "a new file stays");
    }

    #[test]
    fn a_partly_deleted_build_folder_is_a_problem() {
        use crate::temp_files_view::builds::Removed;
        let r = |in_use| partly(Path::new("target"), &Removed { in_use, kept: 3, ..Removed::default() });
        assert_eq!(r(0), None);
        assert_eq!(r(1).unwrap(), "target was only partly deleted: 1 item in it is in use, locked or unreadable.");
        assert!(r(2).unwrap().contains("2 items in it are in use"));
    }

    #[test]
    fn labels_and_cancel_texts() {
        let p = PathBuf::from("x");
        let op = Op::CleanTemp { places: Vec::new(), builds: Vec::new(), size: 1, log: p.clone() };
        assert_eq!(op.label(), "CLEANING");
        assert_eq!(op.cancel_text(), Some("Stop"));
        let op = Op::Trash { path: p.clone(), size: 1, windows_ok: false };
        assert_eq!((op.label(), op.cancel_text()), ("RECYCLING", None));
        let op = Op::TrashMany { items: vec![(p.clone(), 1), (p, 2)], windows_ok: false };
        assert_eq!((op.label(), op.item().as_str(), op.cancel_text()), ("RECYCLING", "2 items", None));
    }

    #[test]
    fn a_build_folder_inside_a_program_is_refused() {
        // The system temp folder is under AppData, where nothing counts as a build folder.
        #[cfg(windows)]
        {
            let d = tmp("build-refused");
            std::fs::create_dir_all(d.join("target").join("debug")).unwrap();
            std::fs::write(d.join("Cargo.toml"), b"x").unwrap();
            std::fs::write(d.join("target").join("CACHEDIR.TAG"), b"x").unwrap();
            let op = Op::CleanTemp { places: Vec::new(), builds: vec![d.join("target")], size: 1, log: d.join("log") };
            let done = run(op, &Control::default());
            assert!(!done.ok && done.gone.is_empty(), "{}", done.message);
            assert!(d.join("target").join("CACHEDIR.TAG").exists());
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn several_items_go_one_by_one_and_each_refusal_is_reported() {
        let c = Control::default();
        let done = run(
            Op::TrashMany { items: vec![(PathBuf::from("relative.txt"), 1), (PathBuf::from("other.txt"), 4)], windows_ok: false },
            &c,
        );
        assert!(!done.ok && done.gone.is_empty(), "{}", done.message);
        assert!(done.message.starts_with("Moved 0 of 2 items"), "{}", done.message);
        assert!(done.message.contains("relative.txt") && done.message.ends_with("(and 1 more)"), "{}", done.message);
        assert_eq!(c.total.load(Ordering::Relaxed), 5);
        assert_eq!(c.done.load(Ordering::Relaxed), 5);
        let pruned = prune_nested(vec![
            (PathBuf::from(r"C:\Dir"), 100u64),
            (PathBuf::from(r"c:\dir\child.txt"), 50),
            (PathBuf::from(r"C:\DIR"), 100),
            (PathBuf::from(r"C:\Dir2\other.txt"), 20),
        ]);
        assert_eq!(pruned.len(), 2);
        assert_eq!(pruned[0].0, PathBuf::from(r"C:\Dir"));
        assert_eq!(pruned[1].0, PathBuf::from(r"C:\Dir2\other.txt"));
    }

    /// Every choice of up to four paths out of a small tree, in every order: what is left covers
    /// everything chosen, nothing twice, and nothing that was not chosen.
    #[test]
    fn pruning_keeps_all_that_was_chosen_and_nothing_else() {
        let paths: Vec<PathBuf> = [r"C:\a", r"C:\a\b", r"C:\a\b\c", r"C:\a\bc", r"C:\ab", r"C:\ab\b", r"D:\a", r"C:\A\B"]
            .iter()
            .map(|p| PathBuf::from(p.replace('\\', std::path::MAIN_SEPARATOR_STR)))
            .collect();
        let n = paths.len();
        for code in 0..(n + 1).pow(4) {
            let picks: Vec<usize> = (0..4).map(|i| code / (n + 1).pow(i) % (n + 1)).filter(|&i| i < n).collect();
            let left = prune_nested(picks.iter().map(|&i| (paths[i].clone(), i)).collect());
            let under = |a: usize, b: usize| norm_path(&paths[a]).starts_with(norm_path(&paths[b]));
            assert!(picks.iter().all(|&p| left.iter().any(|&(_, l)| under(p, l))), "{picks:?} -> {left:?}");
            assert!(left.iter().all(|(path, l)| picks.contains(l) && *path == paths[*l]), "{picks:?} -> {left:?}");
            for (i, a) in left.iter().enumerate() {
                assert!(left.iter().enumerate().all(|(j, b)| i == j || !under(a.1, b.1)), "{picks:?} -> {left:?}");
            }
        }
    }

    #[test]
    fn a_very_long_selection_is_pruned_quickly() {
        let items: Vec<(PathBuf, u64)> = (0..100_000).map(|i| (PathBuf::from(format!(r"C:\d{}\f{i}.tmp", i / 100)), 1)).collect();
        let t = std::time::Instant::now();
        assert_eq!(prune_nested(items).len(), 100_000);
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn trash_refuses_system_folders_roots_and_links() {
        assert!(trash_refusal(Path::new("relative.txt"), true).is_some());
        #[cfg(windows)]
        {
            let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let sys = Path::new(&windir).join("System32").join("x.dll");
            assert!(trash_refusal(&sys, false).is_some(), "part of Windows needs the warning");
            assert!(trash_refusal(&sys, true).is_none(), "allowed once the warning was accepted");
            assert!(trash_refusal(&Path::new(&windir).join("Temp").join("x.log"), false).is_none(), "a cache");
            assert!(trash_refusal(Path::new(r"C:\"), true).is_some());
            assert!(trash_refusal(Path::new(r"D:\$Recycle.Bin\x"), true).is_some());
            assert!(trash_refusal(Path::new(r"D:\System Volume Information"), true).is_some());
            assert!(trash_refusal(Path::new(r"C:\$MFT"), true).is_some());
            let d = tmp("trash-link");
            let real = d.join("real");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(real.join("f.bin"), b"keep").unwrap();
            let link = d.join("link");
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&real)
                .output()
                .is_ok_and(|o| o.status.success());
            if made {
                assert!(trash_refusal(&link.join("f.bin"), true).is_some());
                let done = run(Op::Trash { path: link.join("f.bin"), size: 4, windows_ok: true }, &Control::default());
                assert!(!done.ok && real.join("f.bin").exists(), "{}", done.message);
                assert!(trash_refusal(&real.join("f.bin"), false).is_none());
            }
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn erasing_takes_files_and_folders_but_never_what_a_link_points_to() {
        let d = tmp("erase");
        let keep = d.join("keep");
        std::fs::create_dir_all(d.join("dir").join("deep")).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("mine.txt"), "mine").unwrap();
        std::fs::write(d.join("dir").join("deep").join("a.bin"), vec![1u8; 9000]).unwrap();
        std::fs::write(d.join("one.bin"), vec![1u8; 5000]).unwrap();
        let mut locked = std::fs::metadata(d.join("one.bin")).unwrap().permissions();
        locked.set_readonly(true);
        std::fs::set_permissions(d.join("one.bin"), locked).unwrap();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([d.join("dir").join("link"), keep.clone()])
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(not(windows))]
        let linked = std::os::unix::fs::symlink(&keep, d.join("dir").join("link")).is_ok();
        assert!(linked);
        let log = d.join("log.jsonl");
        let items = vec![(d.join("dir"), 9000), (d.join("dir").join("deep"), 9000), (d.join("one.bin"), 5000), (d.join("gone.bin"), 1)];
        let done = run(Op::Erase { items, log: log.clone() }, &Control::default());
        assert!(!done.ok, "one was not there");
        assert!(done.message.starts_with("Deleted 2 of 3 items permanently."), "{}", done.message);
        assert!(!d.join("dir").exists() && !d.join("one.bin").exists());
        assert_eq!(std::fs::read_to_string(keep.join("mine.txt")).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2, "in History");
        #[cfg(windows)]
        assert!(!run(Op::Erase { items: vec![(PathBuf::from(r"C:\Windows\notepad.exe.lostbyte-none"), 1)], log }, &Control::default()).ok);
        let _ = std::fs::remove_dir_all(&d);
    }
}
