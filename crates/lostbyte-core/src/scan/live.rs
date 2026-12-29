//! What a running folder walk has found so far, for a map that builds itself.
//!
//! Only the folders of the first [`DEPTH`] levels, the large files, and the folders around those
//! are kept by name. Everything else is added up in the nearest of these folders, so that the
//! walk is not held up.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::classify::Needed;
use crate::classify::needed::Reach;
use crate::tree::{NO_PARENT, NodeId, RawEntry, Tree};

/// Deeper folders are only kept by name when they hold a large file.
const DEPTH: u32 = 6;
/// A file gets its own block from this share of everything on.
const FILE_SHARE: u64 = 3000;
/// The same when nobody knows how much there will be.
const FILE_SIZE: u64 = 64 << 20;

/// Starts the name of what stands for all the small files of a folder. The most common ending
/// follows, so that it gets their color.
pub const REST: char = '\u{1}';

/// A folder of the walk, and the size of what is in it without a name.
#[derive(Debug)]
pub struct Spot {
    /// Its place in [`Found::entries`], once it is kept by name.
    entry: OnceLock<NodeId>,
    name: Box<str>,
    around: Option<Arc<Spot>>,
    depth: u32,
    /// Windows marks it hidden or needs it, or a folder around it, and such things are not shown.
    unseen: bool,
    /// How far the rules for what Windows needs reach here.
    reach: Reach,
    rest: AtomicU64,
    /// The largest file in `rest`, and its ending.
    top: AtomicU64,
    ending: Mutex<Box<str>>,
}

#[derive(Debug, Default)]
struct Found {
    /// The scanned places have no parent.
    entries: Vec<RawEntry>,
    spots: Vec<Arc<Spot>>,
}

#[derive(Debug, Default)]
pub struct Live {
    /// Set by whoever wants to look at it; without that nothing is kept.
    pub wanted: bool,
    /// Leave out what Windows marks hidden and what it needs to run. It still counts as read.
    pub skip_hidden: bool,
    /// Bytes there will be in the end as far as anybody knows, 0 for unknown.
    pub expected: AtomicU64,
    read: AtomicU64,
    walks: AtomicBool,
    found: Mutex<Found>,
}

/// What was found up to a moment.
pub struct Moment {
    pub tree: Tree,
    pub read: u64,
    /// See [`Live::expected`].
    pub expected: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a walk tells about an item.
#[derive(Clone, Copy)]
pub(super) struct Seen<'a> {
    pub name: &'a str,
    pub size: u64,
    pub is_dir: bool,
    pub hidden: bool,
}

fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool) -> RawEntry {
    RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified: 0 }
}

impl Live {
    pub fn new(expected: u64, skip_hidden: bool) -> Live {
        Live { wanted: true, skip_hidden, expected: AtomicU64::new(expected), ..Live::default() }
    }

    /// Bytes read so far.
    pub fn read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }

    /// A walk of `root` begins.
    pub fn begin(&self, root: &Path) -> Option<Arc<Spot>> {
        if !self.wanted {
            return None;
        }
        self.walks.store(true, Ordering::Relaxed);
        Some(self.root(root))
    }

    /// `root` is known already, without a walk.
    pub fn done(&self, root: &Path, size: u64) {
        if self.wanted {
            self.root(root).rest.store(size, Ordering::Relaxed);
            self.read.fetch_add(size, Ordering::Relaxed);
        }
    }

    fn root(&self, root: &Path) -> Arc<Spot> {
        let reach = if self.skip_hidden { Needed::here().start(root) } else { Vec::new() };
        let spot = Arc::new(Spot::new(root.display().to_string().into(), None, 0, Some(reach)));
        lock(&self.found).keep(&spot);
        spot
    }

    /// Takes in what one folder holds. Returns the place of each folder in it, in order.
    pub(super) fn folder<'a>(&self, at: &Arc<Spot>, entries: impl Iterator<Item = Seen<'a>> + Clone) -> Vec<Arc<Spot>> {
        let large = match self.expected.load(Ordering::Relaxed) {
            0 => FILE_SIZE,
            all => (all / FILE_SHARE).max(1),
        };
        let step = |e: &Seen| if at.unseen || self.skip_hidden && e.hidden { None } else { Needed::here().step(&at.reach, e.name) };
        let unseen = |e: &Seen| step(e).is_none();
        let (mut rest, mut all, mut top, mut any) = (0u64, 0u64, (0u64, ""), false);
        for e in entries.clone().filter(|e| !e.is_dir) {
            all = all.saturating_add(e.size);
            if unseen(&e) {
                continue;
            }
            if e.size >= large {
                any = true;
                continue;
            }
            rest = rest.saturating_add(e.size);
            if e.size > top.0 {
                top = (e.size, e.name);
            }
        }
        self.read.fetch_add(all, Ordering::Relaxed);
        let deeper = |e: Seen| Arc::new(Spot::new(e.name.into(), Some(at.clone()), at.depth + 1, step(&e)));
        let folders: Vec<_> = entries.clone().filter(|e| e.is_dir).map(deeper).collect();
        let near = at.depth < DEPTH && folders.iter().any(|s| !s.unseen);
        if any || near {
            let mut found = lock(&self.found);
            if any {
                let parent = found.keep(at);
                let files = entries.filter(|e| !e.is_dir && e.size >= large && !unseen(e));
                found.entries.extend(files.map(|e| entry(e.name, parent, e.size, false)));
            }
            if near {
                folders.iter().filter(|s| !s.unseen).for_each(|s| _ = found.keep(s));
            }
        }
        let mut to = at;
        while let (None, Some(around)) = (to.entry.get(), &to.around) {
            to = around;
        }
        to.rest.fetch_add(rest, Ordering::Relaxed);
        if top.0 > to.top.load(Ordering::Relaxed) {
            to.top.store(top.0, Ordering::Relaxed);
            *lock(&to.ending) = top.1.rsplit_once('.').map_or("", |(_, e)| e).into();
        }
        folders
    }

    /// What was found up to now, `None` before a walk began. The top is called `label` when
    /// there are several places.
    pub fn now(&self, label: &str) -> Option<Moment> {
        if !self.walks.load(Ordering::Relaxed) {
            return None;
        }
        let (mut entries, spots) = {
            let f = lock(&self.found);
            (f.entries.clone(), f.spots.clone())
        };
        for s in &spots {
            let rest = s.rest.load(Ordering::Relaxed);
            if rest > 0 {
                let Some(&at) = s.entry.get() else { continue };
                entries.push(entry(&format!("{REST}.{}", lock(&s.ending)), at, rest, false));
            }
        }
        let places = entries.iter().filter(|e| e.parent == NO_PARENT).count();
        let several = super::place_texts(label).len() > 1;
        if places > 1 || several {
            let top = entries.len() as NodeId;
            entries.iter_mut().filter(|e| e.parent == NO_PARENT).for_each(|e| e.parent = top);
            entries.push(entry(label, NO_PARENT, 0, true));
        }
        let root = entries.iter().position(|e| e.parent == NO_PARENT)? as NodeId;
        let mut tree = Tree::build(entries, root);
        tree.virtual_root = several;
        let read = self.read.load(Ordering::Relaxed);
        Some(Moment { tree, read, expected: self.expected.load(Ordering::Relaxed) })
    }
}

impl Spot {
    fn new(name: Box<str>, around: Option<Arc<Spot>>, depth: u32, reach: Option<Reach>) -> Spot {
        let zero = || AtomicU64::new(0);
        let unseen = reach.is_none();
        let reach = reach.unwrap_or_default();
        Spot { entry: OnceLock::new(), name, around, depth, unseen, reach, rest: zero(), top: zero(), ending: Mutex::default() }
    }
}

impl Found {
    /// Keeps a folder and those around it by name. Returns its place.
    fn keep(&mut self, spot: &Arc<Spot>) -> NodeId {
        if let Some(&at) = spot.entry.get() {
            return at;
        }
        let parent = spot.around.as_ref().map_or(NO_PARENT, |a| self.keep(a));
        let at = self.entries.len() as NodeId;
        self.entries.push(entry(&spot.name, parent, 0, true));
        self.spots.push(Arc::clone(spot));
        *spot.entry.get_or_init(|| at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(t: &Tree) -> Vec<(String, u64)> {
        (0..t.len() as NodeId).map(|i| (t.name(i).to_string(), t.node(i).size)).collect()
    }

    fn folder(live: &Live, at: &Arc<Spot>, entries: &[RawEntry]) -> Vec<Arc<Spot>> {
        live.folder(at, entries.iter().map(|e| Seen { name: &e.name, size: e.size, is_dir: e.is_dir, hidden: e.hidden }))
    }

    #[test]
    fn large_things_are_named_and_the_rest_is_added_up() {
        let live = Live::new(3000 * 100, false);
        assert!(live.now("X:\\").is_none(), "nothing before a walk began");
        let root = live.begin(Path::new("X:\\")).unwrap();
        let in_root = [entry("docs", 0, 0, true), entry("big.iso", 0, 500, false), entry("a.txt", 0, 5, false), entry("b.mp4", 0, 9, false)];
        let spots = folder(&live, &root, &in_root);
        assert_eq!(spots.len(), 1);
        let mut at = Arc::clone(&spots[0]);
        // Deeper than any folder that is kept: all of it counts for the last one.
        for d in 0..10 {
            let next = folder(&live, &at, &[entry(&format!("d{d}"), 0, 0, true), entry("f.bin", 0, 10, false)]);
            at = next.into_iter().next().unwrap_or(at);
        }
        let m = live.now("X:\\").unwrap();
        assert_eq!((m.read, m.tree.node(m.tree.root()).size, m.expected), (614, 614, 300_000));
        let names = names(&m.tree);
        assert!(names.contains(&("big.iso".into(), 500)) && names.contains(&("\u{1}.mp4".into(), 14)));
        assert!(names.contains(&("d4".into(), 50)) && !names.iter().any(|n| n.0 == "d5"));
        assert!(!m.tree.virtual_root);
        // A large file so deep brings the folders around it.
        folder(&live, &at, &[entry("film.mkv", 0, 400, false)]);
        let m = live.now("X:\\").unwrap();
        let film = (0..m.tree.len() as NodeId).find(|&i| m.tree.name(i) == "film.mkv").unwrap();
        assert_eq!(m.tree.path(film), "X:\\docs\\d0\\d1\\d2\\d3\\d4\\d5\\d6\\d7\\d8\\d9\\film.mkv");
        assert_eq!((m.read, m.tree.node(m.tree.root()).size), (1014, 1014));
    }

    #[test]
    fn hidden_things_are_read_but_not_shown() {
        let live = Live::new(100, true);
        let root = live.begin(Path::new("X:\\")).unwrap();
        let hidden = |e: RawEntry| RawEntry { hidden: true, ..e };
        let spots = folder(&live, &root, &[hidden(entry("AppData", 0, 0, true)), entry("a", 0, 10, false), hidden(entry("b", 0, 20, false))]);
        folder(&live, &spots[0], &[entry("inside", 0, 40, false), entry("tiny", 0, 0, false)]);
        let m = live.now("X:\\").unwrap();
        assert_eq!((m.read, m.tree.node(m.tree.root()).size, m.tree.len()), (70, 10, 2));
    }

    #[cfg(windows)]
    #[test]
    fn what_windows_needs_is_not_shown() {
        for (skip, len) in [(true, 2), (false, 3)] {
            let live = Live::new(100, skip);
            let root = live.begin(Path::new("X:\\")).unwrap();
            let spots = folder(&live, &root, &[entry("Windows", 0, 0, true), entry("a", 0, 10, false)]);
            folder(&live, &spots[0], &[entry("Windows", 0, 40, false)]);
            let m = live.now("X:\\").unwrap();
            assert_eq!((m.read, m.tree.node(m.tree.root()).size), (50, if skip { 10 } else { 50 }));
            assert!(m.tree.len() >= len);
        }
    }

    #[test]
    fn several_places_lie_side_by_side() {
        let live = Live::new(0, false);
        live.done(Path::new("C:\\"), 70);
        assert!(live.now("C:\\; D:\\").is_none(), "no walk needed so far");
        let d = live.begin(Path::new("D:\\")).unwrap();
        folder(&live, &d, &[entry("x", 0, 30, false)]);
        let m = live.now("C:\\; D:\\").unwrap();
        assert_eq!((m.read, m.tree.node(m.tree.root()).size), (100, 100));
        assert_eq!(m.tree.name(m.tree.root()).to_string(), "C:\\; D:\\");
        assert_eq!(m.tree.children(m.tree.root()).len(), 2);
        assert!(Live::default().begin(Path::new("D:\\")).is_none(), "nobody looks");
    }

    /// A real walk ends with everything it read in the live picture.
    #[test]
    fn a_walk_fills_it() {
        let dir = std::env::temp_dir().join(format!("lostbyte-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b/c/d/e/f/g/h")).unwrap();
        std::fs::write(dir.join("a/b/c/d/e/f/g/h/deep.bin"), [0u8; 700]).unwrap();
        std::fs::write(dir.join("a/one.bin"), [0u8; 300]).unwrap();
        let progress = crate::scan::Progress { live: Live::new(1000, false), ..Default::default() };
        let scanned = crate::scan::walk::scan(&dir, &progress).unwrap().tree;
        let m = progress.live.now(&dir.display().to_string()).unwrap();
        assert_eq!(m.read, 1000);
        assert_eq!(m.tree.node(m.tree.root()).size, scanned.node(scanned.root()).size);
        assert_eq!(m.tree.path(m.tree.root()), scanned.path(scanned.root()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
