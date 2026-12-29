//! What LostByte could free, as one set of numbers that both modes show: shrinking, build
//! folders, temporary files and the Recycle Bin. Nothing counts twice: a video inside a build
//! folder is part of the folder.
//!
//! The total holds everything LostByte suggests, ticked or not. What it does not suggest
//! (Recent items, Prefetch, a game's own videos) counts from the moment it is ticked.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lostbyte_core::format;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel, Weak};

use crate::analyze_lists::norm_path;
use crate::{AppWindow, GainPart, GainShown, GainState, Theme};

/// Something that can go or shrink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub path: PathBuf,
    /// What it gives back.
    pub bytes: u64,
    pub ticked: bool,
    /// LostByte suggests it, so it counts without a tick.
    pub suggested: bool,
}

/// One of the four parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Part {
    /// Its share of the total.
    pub bytes: u64,
    /// What its button frees now, and from how many things.
    pub ticked: u64,
    pub ticked_count: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gains {
    pub shrink: Part,
    pub builds: Part,
    pub temp: Part,
    pub bin: Part,
}

impl Gains {
    pub fn total(&self) -> u64 {
        [self.shrink, self.builds, self.temp, self.bin].iter().fold(0, |sum, p| sum.saturating_add(p.bytes))
    }
}

/// Adds the parts up. The first part that has a folder keeps it: temporary files, then build
/// folders, then shrinking.
#[cfg(test)]
pub fn add_up(shrink: &[Piece], builds: &[Piece], temp: &[Piece], bin: u64) -> Gains {
    add_up_into(shrink, builds, temp, bin, &mut Counted::default())
}

/// The pieces that make up each part of the total, without repeats: what the map lights up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counted {
    pub shrink: Vec<(PathBuf, u64)>,
    pub builds: Vec<(PathBuf, u64)>,
    pub temp: Vec<(PathBuf, u64)>,
    /// Files in `temp` that stay, because they changed recently.
    pub kept: Vec<Arc<Vec<(PathBuf, u64)>>>,
}

fn add_up_into(shrink: &[Piece], builds: &[Piece], temp: &[Piece], bin: u64, all: &mut Counted) -> Gains {
    let mut counted: HashSet<PathBuf> = HashSet::new();
    let temp = folders(temp, &mut counted, &[], &mut all.temp);
    let builds = folders(builds, &mut counted, &all.temp, &mut all.builds);
    let shrink = files(shrink, &counted, &mut all.shrink);
    Gains { shrink, builds, temp, bin: Part { bytes: bin, ticked: bin, ticked_count: usize::from(bin > 0) } }
}

impl Part {
    /// `new`: how much of it is not in the total yet.
    fn add(&mut self, x: &Piece, new: u64) {
        if x.ticked {
            self.ticked = self.ticked.saturating_add(x.bytes);
            self.ticked_count += 1;
        }
        self.bytes = self.bytes.saturating_add(new);
    }
}

fn counts(x: &&Piece) -> bool {
    x.ticked || x.suggested
}

fn inside(path: &Path, counted: &HashSet<PathBuf>) -> bool {
    path.ancestors().any(|a| counted.contains(a))
}

/// Folders that go with all their files, which must not count again after them. `before` has what
/// an earlier part keeps: a folder around it gives only the rest.
fn folders(pieces: &[Piece], counted: &mut HashSet<PathBuf>, before: &[(PathBuf, u64)], all: &mut Vec<(PathBuf, u64)>) -> Part {
    let mut p = Part::default();
    let before: Vec<(PathBuf, u64)> = before.iter().map(|(path, bytes)| (norm_path(path), *bytes)).collect();
    let mut order: Vec<&Piece> = pieces.iter().filter(counts).collect();
    // Outer folders first, so that an inner one finds them.
    order.sort_by_key(|x| x.path.components().count());
    for x in order {
        let path = norm_path(&x.path);
        let new = !inside(&path, counted);
        let inner = before.iter().filter(|(b, _)| b.starts_with(&path)).fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
        let rest = x.bytes.saturating_sub(inner);
        p.add(x, if new { rest } else { 0 });
        if new {
            counted.insert(path);
            all.push((x.path.clone(), rest));
        }
    }
    p
}

/// Files, of which a plan can hold a hundred thousand: each folder is looked up once.
fn files(pieces: &[Piece], counted: &HashSet<PathBuf>, all: &mut Vec<(PathBuf, u64)>) -> Part {
    let mut p = Part::default();
    let mut known: HashMap<&Path, bool> = HashMap::new();
    for x in pieces.iter().filter(counts) {
        let folder = x.path.parent().unwrap_or(&x.path);
        let gone = *known.entry(folder).or_insert_with(|| inside(&norm_path(folder), counted));
        p.add(x, if gone { 0 } else { x.bytes });
        if !gone {
            all.push((x.path.clone(), x.bytes));
        }
    }
    p
}

thread_local! {
    static UI: RefCell<Option<Weak<AppWindow>>> = const { RefCell::new(None) };
    static WAITING: Cell<bool> = const { Cell::new(false) };
    static COUNTED: RefCell<Counted> = RefCell::default();
}

/// How long the numbers count to new ones.
const COUNT_MS: f32 = 420.0;

/// What is on show: bytes and share of the four parts, and the total.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Shown {
    parts: [(f64, f32); 4],
    total: f64,
}

impl Shown {
    /// `t`: 0 is `self`, 1 is `to`.
    fn towards(&self, to: &Shown, t: f32) -> Shown {
        let bytes = |a: f64, b: f64| a + (b - a) * f64::from(t);
        let part = |i: usize| (bytes(self.parts[i].0, to.parts[i].0), self.parts[i].1 + (to.parts[i].1 - self.parts[i].1) * t);
        Shown { parts: std::array::from_fn(part), total: bytes(self.total, to.total) }
    }
}

#[derive(Default)]
struct Counting {
    from: Shown,
    now: Shown,
    to: Shown,
    began: Option<Instant>,
    timer: Timer,
}

thread_local! {
    static COUNTING: RefCell<Counting> = RefCell::default();
}

/// Lets the numbers go to `to`, from where they are.
fn count_to(ui: &AppWindow, to: Shown) {
    let same = COUNTING.with_borrow(|c| c.to == to && c.began.is_some());
    if !same {
        COUNTING.with_borrow_mut(|c| c.to = to);
        start_counting(ui);
    }
}

/// Counts part `i` up from nothing, for a tile that was just pressed.
pub fn count_again(ui: &AppWindow, i: usize) {
    COUNTING.with_borrow_mut(|c| c.now.parts[i] = (0.0, 0.0));
    start_counting(ui);
}

fn start_counting(ui: &AppWindow) {
    let time = COUNT_MS * ui.global::<Theme>().get_motion();
    let weak = ui.as_weak();
    let step = move || {
        let Some(ui) = weak.upgrade() else { return };
        let now = COUNTING.with_borrow_mut(|c| {
            let t = c.began.map_or(1.0, |b| b.elapsed().as_secs_f32() * 1000.0 / time.max(0.01)).min(1.0);
            if t >= 1.0 {
                c.timer.stop();
            }
            c.now = if t >= 1.0 { c.to } else { c.from.towards(&c.to, 1.0 - (1.0 - t).powi(4)) };
            c.now
        });
        put(&ui, &now);
    };
    COUNTING.with_borrow_mut(|c| {
        c.from = c.now;
        c.began = Some(Instant::now());
    });
    if time > 0.0 {
        let every = Duration::from_millis(8);
        COUNTING.with_borrow(|c| c.timer.start(TimerMode::Repeated, every, step.clone()));
    }
    step();
}

fn put(ui: &AppWindow, now: &Shown) {
    let s = ui.global::<GainState>();
    let total = format::bytes(now.total.round() as u64);
    let (number, unit) = total.split_once(' ').unwrap_or((&total, ""));
    s.set_shown_number(number.into());
    s.set_shown_unit(unit.into());
    s.set_shown_total(total.as_str().into());
    let parts = now.parts.map(|(bytes, share)| GainShown { size: format::bytes(bytes.round() as u64).into(), share });
    s.set_shown(ModelRc::new(VecModel::from(parts.to_vec())));
}

/// Starts keeping the numbers. Without this call nothing is measured or shown.
pub fn connect(ui: &AppWindow) {
    UI.with(|u| *u.borrow_mut() = Some(ui.as_weak()));
    crate::temp_files_view::measure_for_total();
    changed();
}

/// What makes up the total now.
pub fn counted<R>(f: impl FnOnce(&Counted) -> R) -> R {
    COUNTED.with(|c| f(&c.borrow()))
}

#[cfg(test)]
pub fn set_counted(all: Counted) {
    COUNTED.with(|c| *c.borrow_mut() = all);
}

pub fn wanted() -> bool {
    UI.with(|u| u.borrow().is_some())
}

/// A part has changed. Many changes in a row are added up once.
pub fn changed() {
    if !wanted() || WAITING.replace(true) {
        return;
    }
    Timer::single_shot(Duration::from_millis(60), || {
        WAITING.set(false);
        if let Some(ui) = UI.with(|u| u.borrow().as_ref().and_then(Weak::upgrade)) {
            show(&ui);
        }
    });
}

fn show(ui: &AppWindow) {
    let (temp, builds, bin, measuring) = crate::temp_files_view::pieces();
    let shrink = crate::shrink_view::pieces();
    let mut all = Counted { kept: crate::temp_files_view::kept(), ..Counted::default() };
    let g = add_up_into(&shrink, &builds, &temp, bin, &mut all);
    if COUNTED.with(|c| *c.borrow() != all) {
        COUNTED.with(|c| *c.borrow_mut() = all);
        crate::map::view::lights_changed(ui);
    }
    let total = g.total();
    let row = |p: Part| GainPart {
        size: format::bytes(p.bytes).into(),
        share: if total == 0 { 0.0 } else { (p.bytes as f64 / total as f64) as f32 },
        any: p.bytes > 0,
        ticked: format::bytes(p.ticked).into(),
        ticked_count: i32::try_from(p.ticked_count).unwrap_or(i32::MAX),
    };
    let s = ui.global::<GainState>();
    let text = format::bytes(total);
    let (number, unit) = text.split_once(' ').unwrap_or((&text, ""));
    s.set_number(number.into());
    s.set_unit(unit.into());
    s.set_total(text.as_str().into());
    s.set_any(total > 0);
    s.set_measuring(measuring);
    s.set_shrink(row(g.shrink));
    s.set_builds(row(g.builds));
    s.set_temp(row(g.temp));
    s.set_bin(row(g.bin));
    let part = |p: Part| (p.bytes as f64, if total == 0 { 0.0 } else { (p.bytes as f64 / total as f64) as f32 });
    count_to(ui, Shown { parts: [part(g.shrink), part(g.builds), part(g.temp), part(g.bin)], total: total as f64 });
    crate::cleanup::refresh(ui);
}

/// A folder or file that counts in the total.
pub fn piece(path: &Path, bytes: u64, ticked: bool, suggested: bool) -> Piece {
    Piece { path: path.to_path_buf(), bytes, ticked, suggested }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(path: &str, bytes: u64, ticked: bool, suggested: bool) -> Piece {
        piece(Path::new(path), bytes, ticked, suggested)
    }

    #[test]
    fn numbers_count_from_where_they_are() {
        let a = Shown { parts: [(0.0, 0.0), (10.0, 0.5), (0.0, 0.0), (10.0, 0.5)], total: 20.0 };
        let b = Shown { parts: [(100.0, 1.0), (0.0, 0.0), (0.0, 0.0), (0.0, 0.0)], total: 100.0 };
        assert_eq!((a.towards(&b, 0.0), a.towards(&b, 1.0)), (a, b));
        let half = a.towards(&b, 0.5);
        assert_eq!((half.parts[0], half.parts[1], half.total), ((50.0, 0.5), (5.0, 0.25), 60.0));
    }

    #[test]
    fn nothing_counts_twice() {
        let shrink = [
            p("/home/a.mp4", 100, true, true),
            p("/code/app/target/clip.mp4", 40, true, true),
            p("/tmp/x/old.mp4", 30, true, true),
            // Only the start of its name is the same as the folder's.
            p("/code/app/target2/clip.mp4", 7, true, true),
        ];
        let builds = [p("/code/app/target", 500, false, true), p("/tmp/x/node_modules", 60, false, true)];
        let temp = [p("/tmp/x", 90, true, true), p("/tmp", 200, true, true)];
        let g = add_up(&shrink, &builds, &temp, 1000);
        assert_eq!(g.temp.bytes, 200, "a folder inside another one, whatever their order");
        assert_eq!(g.builds.bytes, 500);
        assert_eq!(g.shrink.bytes, 107);
        assert_eq!(g.total(), 107 + 500 + 200 + 1000);
        // The buttons still say what each of them does.
        assert_eq!((g.shrink.ticked, g.shrink.ticked_count), (177, 4));
        assert_eq!((g.builds.ticked, g.builds.ticked_count), (0, 0));
    }

    /// A proof by trying everything: five folders, some inside others, each a temporary folder, a
    /// build folder, both or neither, with any of their files to shrink. The total is always what
    /// the files in them are together, each once.
    #[test]
    fn every_mix_counts_each_file_once() {
        const FOLDERS: [&str; 5] = ["/a", "/a/b", "/a/b/c", "/a/d", "/e"];
        // One file in each folder. The sizes add up to a different number for every choice.
        let size = |i: usize| 1u64 << i;
        let holds = |folder: usize, file: usize| Path::new(FOLDERS[file]).starts_with(FOLDERS[folder]);
        let mut mixes = 0;
        for temp_mask in 0..1usize << 5 {
            for build_mask in 0..1usize << 5 {
                for shrink_mask in 0..1usize << 5 {
                    let has = |mask: usize, i: usize| mask >> i & 1 == 1;
                    let list = |mask: usize| -> Vec<Piece> {
                        let whole = |f: usize| (0..5).filter(|&i| holds(f, i)).map(size).sum();
                        // The inner ones first, and what does not count is listed too.
                        (0..5).rev().map(|f| p(FOLDERS[f], whole(f), false, has(mask, f))).collect()
                    };
                    let shrink: Vec<Piece> =
                        (0..5).map(|i| p(&format!("{}/x.mp4", FOLDERS[i]), size(i), has(shrink_mask, i), false)).collect();
                    let goes = |i: usize| has(shrink_mask, i) || (0..5).any(|f| has(temp_mask | build_mask, f) && holds(f, i));
                    let expected: u64 = (0..5).filter(|&i| goes(i)).map(size).sum();
                    let mut all = Counted::default();
                    let g = add_up_into(&shrink, &list(build_mask), &list(temp_mask), 0, &mut all);
                    assert_eq!(g.total(), expected, "temp {temp_mask:05b} builds {build_mask:05b} shrink {shrink_mask:05b}");
                    let lit: u64 = [&all.shrink, &all.builds, &all.temp].into_iter().flatten().map(|x| x.1).sum();
                    assert_eq!(lit, expected, "the map says the same");
                    mixes += 1;
                }
            }
        }
        assert_eq!(mixes, 32_768);
    }

    #[test]
    fn ticking_more_makes_the_number_grow_and_never_smaller() {
        let shrink = |game| [p("/a.mp4", 10, true, true), p("/game/intro.mp4", 5, game, false)];
        let builds = |on| [p("/code/target", 100, on, true)];
        let temp = |recent| [p("/recent", 1, recent, false)];
        let total = |a, b, c| add_up(&shrink(a), &builds(b), &temp(c), 0).total();
        assert_eq!(total(false, false, false), 110, "build folders count before they are ticked");
        assert_eq!(total(false, true, false), 110);
        assert_eq!(total(true, false, false), 115);
        assert_eq!(total(true, true, true), 116);
    }

    #[test]
    fn empty_and_huge_numbers() {
        assert_eq!(add_up(&[], &[], &[], 0), Gains::default());
        let g = add_up(&[p("/a", u64::MAX, true, true)], &[], &[], u64::MAX);
        assert_eq!(g.total(), u64::MAX);
    }

    #[test]
    #[cfg(windows)]
    fn letter_case_and_slashes_do_not_matter() {
        let g = add_up(&[p(r"c:\CODE\App\Target\a.mp4", 5, true, true)], &[p("C:/code/app/target", 9, true, true)], &[], 0);
        assert_eq!(g.total(), 9);
    }

    #[test]
    fn a_very_long_plan_is_added_up_quickly() {
        let shrink: Vec<Piece> = (0..100_000).map(|i| p(&format!("/users/me/pictures/{}/IMG_{i}.jpg", i / 500), 10, true, true)).collect();
        let builds: Vec<Piece> = (0..100).map(|i| p(&format!("/code/{i}/target"), 10, false, true)).collect();
        let t = std::time::Instant::now();
        assert_eq!(add_up(&shrink, &builds, &[], 0).total(), 1_001_000);
        assert!(t.elapsed() < Duration::from_millis(1500), "{:?}", t.elapsed());
        eprintln!("100,000 files: {:?}", t.elapsed());
    }
}
