//! The Free up page: what can be freed as a stack of four parts, and beside it the things in
//! the chosen part, with ticks and one button. The numbers come from [`crate::gain`]; the
//! ticks, the questions and the work belong to [`crate::shrink_view`] and [`crate::temp_files_view`].

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf, Prefix};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use lostbyte_core::classify::Labels;
use lostbyte_core::format;
use lostbyte_core::tree::{NodeId, Tree};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{AppWindow, CleanDrive, CleanRow, CleanState, CleanTile, GainState, TempFilesState};
use crate::{choices, shrink_view, temp_files_view};

pub const SHRINK: i32 = 0;
pub const BUILDS: i32 = 1;
pub const TEMP: i32 = 2;
pub const BIN: i32 = 3;
/// Not counted in the total: only the person can decide.
pub const GAMES: i32 = 4;
pub const OLD: i32 = 5;

/// Files listed for shrinking, largest saving first. "Choose files" in the shrink pop-up has the rest.
const LISTED: usize = 500;

/// Something in the chosen part.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    pub path: PathBuf,
    /// Number of the location, for temporary files.
    pub index: usize,
    pub name: String,
    pub size: u64,
    /// Size after shrinking.
    pub after: u64,
    pub files: u64,
    pub ticked: bool,
    pub available: bool,
    pub note: String,
    pub warn: bool,
    pub needs_admin: bool,
    pub measuring: bool,
    pub swatch: Option<slint::Color>,
    /// Its node in the scan, for games and old files.
    pub id: NodeId,
    pub uninstall: Option<String>,
}

impl Row {
    fn gives(&self) -> u64 {
        self.size.saturating_sub(self.after)
    }
}

/// The chosen part: its things and what its button would do.
#[derive(Debug, Clone, Default)]
pub struct Sheet {
    pub rows: Vec<Row>,
    /// Things that are not listed, and what they give back.
    pub more: (usize, u64),
    /// What the button acts on.
    pub ticked: usize,
    pub gives: u64,
    pub drives: BTreeMap<PathBuf, u64>,
    /// 0 nothing ticked, 1 some, 2 all that LostByte suggests.
    pub all: i32,
    pub can_act: bool,
    /// Why something is missing or does not work.
    pub note: String,
    pub looking: bool,
}

/// Adds `bytes` to the drive that holds `path`. A network folder has no drive letter to show.
pub fn add_to_drive(drives: &mut BTreeMap<PathBuf, u64>, path: &Path, bytes: u64) {
    if let Some(Component::Prefix(p)) = path.components().next()
        && let Prefix::Disk(d) | Prefix::VerbatimDisk(d) = p.kind()
    {
        *drives.entry(PathBuf::from(format!("{}:\\", char::from(d.to_ascii_uppercase())))).or_default() += bytes;
    }
}

/// 0, 1 or 2 for the box above the ticks; each item is `(ticked, suggested)`.
pub fn all_of(items: impl Iterator<Item = (bool, bool)>) -> i32 {
    let (mut any, mut left, mut n) = (false, false, 0);
    for (ticked, suggested) in items {
        n += 1;
        any |= ticked;
        left |= suggested && !ticked;
    }
    if n == 0 || !any { 0 } else if left { 1 } else { 2 }
}

struct State {
    rows: Vec<Row>,
    model: Rc<VecModel<CleanRow>>,
    /// The scan and the names that what follows was made from.
    scan: (Weak<Tree>, Weak<Labels>),
    /// Whether they were looked for with hidden files on.
    with_hidden: bool,
    /// Last changes, looked up in the scan.
    times: HashMap<PathBuf, i64>,
    games: Vec<NodeId>,
    old: Vec<NodeId>,
    largest: Vec<NodeId>,
    /// Old files the person ticked; nothing is ticked for them.
    kept: HashSet<PathBuf>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        rows: Vec::new(),
        model: Rc::new(VecModel::default()),
        scan: (Weak::new(), Weak::new()),
        with_hidden: false,
        times: HashMap::new(),
        games: Vec::new(),
        old: Vec::new(),
        largest: Vec::new(),
        kept: HashSet::new(),
    });
    /// The person chose a part or ticked something: it stays open, whatever grows larger.
    static CHOSEN: Cell<bool> = const { Cell::new(false) };
}

pub fn connect(ui: &AppWindow) {
    let s = ui.global::<CleanState>();
    s.set_rows(STATE.with(|s| ModelRc::from(s.borrow().model.clone())));
    let on = |f: fn(&AppWindow, i32)| {
        let w = ui.as_weak();
        move |i| {
            if let Some(ui) = w.upgrade() {
                f(&ui, i);
            }
        }
    };
    s.on_slab_chosen(on(|ui, i| {
        temp_files_view::dismiss_notice();
        show_part(ui, i);
    }));
    s.on_toggled(on(|ui, i| {
        let Some(row) = STATE.with(|s| s.borrow().rows.get(i as usize).cloned()).filter(|r| r.available) else { return };
        CHOSEN.set(true);
        match ui.global::<CleanState>().get_slab() {
            SHRINK => shrink_view::tick_file(&row.path),
            BUILDS => temp_files_view::tick_build(&row.path),
            TEMP => temp_files_view::tick_place(row.index),
            OLD => STATE.with(|s| {
                let kept = &mut s.borrow_mut().kept;
                if !kept.remove(&row.path) {
                    kept.insert(row.path.clone());
                }
            }),
            GAMES => explore(ui, Some(row.id)),
            _ => {}
        }
        refresh(ui);
    }));
    let all = on(|ui, _| {
        CHOSEN.set(true);
        let s = ui.global::<CleanState>();
        let tick = s.get_all() != 2;
        match s.get_slab() {
            SHRINK => shrink_view::tick_all(tick),
            BUILDS => temp_files_view::tick_all_builds(tick),
            TEMP => temp_files_view::tick_all_places(tick),
            // Never ticks what only the person can decide.
            OLD => STATE.with(|s| s.borrow_mut().kept.clear()),
            _ => {}
        }
        refresh(ui);
    });
    s.on_all_toggled(move || all(0));
    s.on_look(on(|ui, i| {
        let Some(row) = STATE.with(|s| s.borrow().rows.get(i as usize).cloned()) else { return };
        if matches!(ui.global::<CleanState>().get_slab(), SHRINK | OLD) {
            crate::preview::open(STATE.with(|s| s.borrow().rows.iter().map(|r| r.path.clone()).collect()), i as usize);
        } else {
            temp_files_view::open_folder(&row.path);
        }
    }));
    s.on_removed(on(|_, i| {
        let Some(row) = STATE.with(|s| s.borrow().rows.get(i as usize).cloned()) else { return };
        if let Some(command) = row.uninstall {
            temp_files_view::request_uninstall(row.name, command);
        }
    }));
    s.on_explored(on(|ui, i| {
        explore(ui, STATE.with(|s| s.borrow().largest.get(i as usize).copied()));
    }));
    let act = on(|ui, _| act(ui));
    s.on_act(move || act(0));
    refresh(ui);
}

/// Opens a part. It stays open, whatever grows larger.
pub fn show_part(ui: &AppWindow, slab: i32) {
    CHOSEN.set(true);
    ui.global::<CleanState>().set_slab(slab.clamp(SHRINK, OLD));
    refresh(ui);
}

/// Opens Explore, at `id` or at the whole scan.
fn explore(ui: &AppWindow, id: Option<NodeId>) {
    let (Some(app), Some((tree, _))) = (crate::map::view::app(), crate::map::view::scan()) else { return };
    ui.set_explore(true);
    crate::map::view::reveal(ui, &app, id.unwrap_or(tree.root()));
    ui.invoke_keys_to_tree();
}

/// The sheet's button.
fn act(ui: &AppWindow) {
    match ui.global::<CleanState>().get_slab() {
        // Asks how first; its own button starts.
        SHRINK => shrink_view::ask(ui),
        BUILDS => temp_files_view::request_clean(temp_files_view::Scope::Builds),
        TEMP => temp_files_view::request_clean(temp_files_view::Scope::Temp),
        BIN => temp_files_view::request_empty_bin(),
        OLD => {
            let Some(app) = crate::map::view::app() else { return };
            // By path: the numbers in the rows may be from a scan that is no longer on show.
            look_at_scan();
            let (ticked, old) = STATE.with_borrow(|s| {
                (s.rows.iter().filter(|r| r.ticked).map(|r| r.path.clone()).collect::<HashSet<_>>(), s.old.clone())
            });
            let items: Vec<_> =
                old.iter().filter_map(|&id| crate::analyze_lists::item_of(&app, id)).filter(|i| ticked.contains(&i.path)).collect();
            crate::analyze_lists::recycle(&app, &items);
        }
        _ => {}
    }
    refresh(ui);
}

fn sheet(slab: i32) -> Sheet {
    match slab {
        SHRINK => shrink_view::sheet(LISTED),
        BUILDS => temp_files_view::builds_sheet(),
        TEMP => temp_files_view::temp_sheet(),
        GAMES => games_sheet(),
        OLD => old_sheet(),
        _ => Sheet::default(),
    }
}

#[cfg(test)]
thread_local!(static NOW: Cell<i64> = const { Cell::new(0) });

#[cfg(test)]
pub fn set_now(now: i64) {
    NOW.set(now);
}

fn today() -> i64 {
    #[cfg(test)]
    if NOW.get() != 0 {
        return NOW.get();
    }
    crate::now_secs()
}

/// Works out again what depends on the scan, when another one is on show.
fn look_at_scan() {
    let Some((tree, labels)) = crate::map::view::scan() else {
        return STATE.with(|s| {
            let mut s = s.borrow_mut();
            (s.games, s.old, s.largest) = Default::default();
            s.scan = (Weak::new(), Weak::new());
            s.times.clear();
        });
    };
    let of = (Arc::downgrade(&tree), Arc::downgrade(&labels));
    let hidden = crate::settings::current().show_hidden;
    if STATE.with_borrow(|s| s.scan.0.ptr_eq(&of.0) && s.scan.1.ptr_eq(&of.1) && s.with_hidden == hidden) {
        return;
    }
    let now = today();
    let (games, old) = (choices::games(&tree, &labels, now), choices::old_files(&tree, &labels, now, hidden));
    let largest = choices::largest(&tree, &labels, hidden);
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        (s.scan, s.games, s.old, s.largest) = (of, games, old, largest);
        s.with_hidden = hidden;
        s.times.clear();
    });
}

/// Games nothing changed in for months. They are uninstalled, not deleted.
fn games_sheet() -> Sheet {
    let Some((tree, labels)) = crate::map::view::scan() else { return Sheet::default() };
    let row = |&id: &NodeId| {
        let owner = labels.anchors().get(&id).map(|&o| &labels.owners[o as usize]);
        let uninstall = owner.and_then(|o| o.uninstall.clone());
        let n = tree.node(id);
        Row {
            path: tree.path_buf(id),
            id,
            name: choices::name(&tree, &labels, id),
            size: n.size,
            files: u64::from(n.files),
            available: true,
            note: if uninstall.is_none() { "No uninstaller found".into() } else { String::new() },
            uninstall,
            ..Default::default()
        }
    };
    Sheet { rows: STATE.with(|s| s.borrow().games.iter().map(row).collect()), ..Default::default() }
}

/// Big files that did not change for a year and are not counted in the total already.
fn old_ids(tree: &Tree) -> Vec<NodeId> {
    let ids = STATE.with(|s| s.borrow().old.clone());
    let freed = crate::map::view::freed_in(tree, &ids);
    ids.into_iter().zip(freed).filter(|(_, freed)| *freed == 0).map(|(id, _)| id).collect()
}

fn old_sheet() -> Sheet {
    let Some((tree, _)) = crate::map::view::scan() else { return Sheet::default() };
    let ids = old_ids(&tree);
    let mut sheet = Sheet::default();
    STATE.with(|s| {
        for id in ids {
            let path = tree.path_buf(id);
            let size = tree.node(id).size;
            let ticked = s.borrow().kept.contains(&path);
            if ticked {
                sheet.ticked += 1;
                sheet.gives += size;
                add_to_drive(&mut sheet.drives, &path, size);
            }
            sheet.rows.push(Row { name: tree.name(id).to_string(), path, id, size, files: 1, ticked, available: true, ..Default::default() });
        }
    });
    sheet.all = i32::from(sheet.ticked > 0);
    sheet.can_act = sheet.ticked > 0;
    sheet
}

/// The two lines under the stack and the row of the largest things.
fn show_around(ui: &AppWindow) {
    let s = ui.global::<CleanState>();
    let Some((tree, labels)) = crate::map::view::scan() else {
        s.set_games(Default::default());
        s.set_old(Default::default());
        s.set_largest(ModelRc::default());
        return;
    };
    let sum = |ids: &[NodeId]| ids.iter().map(|&id| tree.node(id).size).fold(0, u64::saturating_add);
    let text = |ids: &[NodeId]| if ids.is_empty() { Default::default() } else { format::bytes(sum(ids)).into() };
    let (games, largest) = STATE.with(|s| (s.borrow().games.clone(), s.borrow().largest.clone()));
    s.set_games(text(&games));
    s.set_old(text(&old_ids(&tree)));
    let whole = tree.node(tree.root()).size.max(1);
    let share = |bytes: u64, of: u64| (bytes as f64 / of.max(1) as f64) as f32;
    let mut tiles: Vec<CleanTile> = largest
        .iter()
        .zip(crate::map::view::freed_in(&tree, &largest))
        .map(|(&id, freed)| CleanTile {
            name: choices::name(&tree, &labels, id).into(),
            path: tree.path(id).into(),
            size: format::bytes(tree.node(id).size).into(),
            share: share(tree.node(id).size, whole),
            freed: share(freed, tree.node(id).size),
            rest: false,
        })
        .collect();
    let rest = whole.saturating_sub(sum(&largest));
    if !tiles.is_empty() && rest > 0 {
        tiles.push(CleanTile { name: "Other".into(), size: format::bytes(rest).into(), share: share(rest, whole), rest: true, ..Default::default() });
    }
    let old: Vec<CleanTile> = s.get_largest().iter().collect();
    if old != tiles {
        s.set_largest(ModelRc::new(VecModel::from(tiles)));
    }
}

fn things(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", format::count(n as u64), if n == 1 { one } else { many })
}

/// The button's text for `n` ticked things that give `gives`.
fn button(slab: i32, n: usize, gives: u64) -> String {
    let size = format::bytes(gives);
    match slab {
        BIN => "Empty Recycle Bin…".into(),
        GAMES => String::new(),
        _ if n == 0 => "Nothing ticked".into(),
        TEMP | BUILDS if gives == 0 => "Nothing to clean".into(),
        SHRINK => format!("Shrink {}, get {size}…", things(n, "item", "items")),
        BUILDS => format!("Delete {}, get {size}…", things(n, "build folder", "build folders")),
        OLD => format!("Move {} to the Recycle Bin…", things(n, "file", "files")),
        _ => format!("Clean {}, get {size}…", things(n, "place", "places")),
    }
}

/// Shows the stack and the chosen part anew. Cheap enough to call after every tick.
pub fn refresh(ui: &AppWindow) {
    look_at_scan();
    show_around(ui);
    let s = ui.global::<CleanState>();
    let gain = ui.global::<GainState>();
    if !CHOSEN.get() {
        let parts = [gain.get_shrink(), gain.get_builds(), gain.get_temp(), gain.get_bin()];
        let largest = (0..parts.len()).rev().max_by(|&a, &b| parts[a].share.total_cmp(&parts[b].share)).unwrap_or(0);
        s.set_slab(largest as i32);
    }
    let slab = s.get_slab();
    let sheet = sheet(slab);
    let bin = ui.global::<TempFilesState>();
    let (text, can) = if slab == BIN {
        (button(BIN, 1, 0), bin.get_bin_any() && !bin.get_busy())
    } else {
        (button(slab, sheet.ticked, sheet.gives), sheet.can_act)
    };
    s.set_act_text(text.into());
    s.set_can_act(can);
    s.set_all(sheet.all);
    s.set_note(sheet.note.as_str().into());
    s.set_looking(sheet.looking || (slab == SHRINK && shrink_view::looking()));
    s.set_more(
        if sheet.more.0 == 0 {
            String::new()
        } else {
            format!("{} with less to give, {} in all, are under Choose files after you press Shrink.", things(sheet.more.0, "more file", "more files"), format::bytes(sheet.more.1))
        }
        .into(),
    );
    let drives: Vec<CleanDrive> = sheet
        .drives
        .iter()
        .filter(|(_, bytes)| **bytes > 0)
        .filter_map(|(drive, &bytes)| {
            let free = lostbyte_core::space::volume_space(drive).ok()?.available_to_user;
            let (now, after) = (format::bytes(free), format::bytes(free.saturating_add(bytes)));
            let drive = drive.display().to_string();
            let when = if matches!(slab, SHRINK | OLD) { ", bin emptied" } else { "" };
            // Too little to see: the button says how much it is.
            (now != after).then(|| CleanDrive {
                name: format!("Free on {}{when}", drive.trim_end_matches('\\')).into(),
                now: now.into(),
                after: after.into(),
            })
        })
        .collect();
    s.set_drives(ModelRc::new(VecModel::from(drives)));
    let times = changed_times(&sheet.rows);
    let now = today();
    let rows: Vec<CleanRow> = sheet.rows.iter().zip(times).map(|(r, t)| show(slab, r, t, now)).collect();
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.rows = sheet.rows;
        put(&state.model, rows);
    });
}

fn show(slab: i32, r: &Row, changed: i64, now: i64) -> CleanRow {
    let folder = if matches!(slab, SHRINK | OLD) { r.path.parent().unwrap_or(&r.path) } else { &r.path };
    CleanRow {
        name: r.name.as_str().into(),
        place: folder.display().to_string().into(),
        changed: if changed == 0 { Default::default() } else { crate::rows::modified_text(changed, now).into() },
        now: match slab {
            SHRINK => format::bytes(r.size),
            OLD => String::new(),
            _ if r.measuring => "Measuring…".into(),
            _ if r.available => things(r.files as usize, "file", "files"),
            _ => String::new(),
        }
        .into(),
        after: if slab == SHRINK { format!("~{}", format::bytes(r.after)).into() } else { Default::default() },
        gives: if r.available && !r.measuring || slab == SHRINK { format::bytes(r.gives()).into() } else { Default::default() },
        note: r.note.as_str().into(),
        warn: r.warn,
        ticked: r.ticked,
        available: r.available,
        needs_admin: r.needs_admin,
        has_swatch: r.swatch.is_some(),
        swatch: r.swatch.unwrap_or_default(),
        can_uninstall: r.uninstall.is_some(),
    }
}

/// When each row last changed, from the scan; 0 when it does not say.
fn changed_times(rows: &[Row]) -> Vec<i64> {
    crate::map::view::scan().map(|(tree, _)| {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let missing: Vec<&Path> = rows.iter().map(|r| r.path.as_path()).filter(|p| !state.times.contains_key(*p)).collect();
            for (path, time) in missing.iter().zip(crate::map::light::changed(&tree, &missing)) {
                state.times.insert(path.to_path_buf(), time);
            }
            rows.iter().map(|r| state.times.get(&r.path).copied().unwrap_or(0)).collect()
        })
    })
    .unwrap_or_else(|| vec![0; rows.len()])
}

/// Puts `rows` into the model, touching only what changed: the list keeps its place.
fn put(model: &VecModel<CleanRow>, rows: Vec<CleanRow>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_box_above_the_ticks_follows_what_is_suggested() {
        assert_eq!(all_of([].into_iter()), 0);
        assert_eq!(all_of([(false, true), (false, false)].into_iter()), 0);
        assert_eq!(all_of([(true, true), (false, true)].into_iter()), 1);
        assert_eq!(all_of([(true, true), (false, false)].into_iter()), 2, "what costs something needs no tick");
        assert_eq!(all_of([(false, true), (true, false)].into_iter()), 1);
    }

    #[test]
    fn the_button_says_what_it_does() {
        assert_eq!(button(SHRINK, 1, 2048), "Shrink 1 item, get 2.0 KB…");
        assert_eq!(button(BUILDS, 2, 2048), "Delete 2 build folders, get 2.0 KB…");
        assert_eq!(button(TEMP, 0, 0), "Nothing ticked");
        assert_eq!(button(TEMP, 1, 0), "Nothing to clean");
    }

    #[cfg(windows)]
    #[test]
    fn each_drive_gets_its_own_sum() {
        let mut d = BTreeMap::new();
        for (p, b) in [(r"C:\a", 1), (r"c:\b\c", 2), (r"D:\x", 4), (r"\\server\share\f", 8)] {
            add_to_drive(&mut d, Path::new(p), b);
        }
        assert_eq!(d.into_iter().collect::<Vec<_>>(), [(PathBuf::from("C:\\"), 3), (PathBuf::from("D:\\"), 4)]);
    }
}
