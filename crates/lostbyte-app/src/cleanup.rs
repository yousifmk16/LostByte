//! The Clean up mode: what can be freed as a stack of four parts, and beside it the things in
//! the chosen part, with ticks and one button. The numbers come from [`crate::gain`]; the
//! ticks, the questions and the work belong to the Shrink and Temporary files pages.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf, Prefix};
use std::rc::Rc;

use lostbyte_core::format;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{AppWindow, CleanDrive, CleanRow, CleanState, GainState, ShrinkState, TempFilesState};
use crate::{shrink_view, temp_files_view};

pub const SHRINK: i32 = 0;
pub const BUILDS: i32 = 1;
pub const TEMP: i32 = 2;
pub const BIN: i32 = 3;

/// Files listed for shrinking, largest saving first. The Shrink page has the rest.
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
    /// A shrink run is on, or a stopped one waits: the button leads to it.
    pub run: bool,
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
    /// Last changes, looked up in the scan with this address and length.
    times: HashMap<PathBuf, i64>,
    times_of: (usize, usize),
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        rows: Vec::new(),
        model: Rc::new(VecModel::default()),
        times: HashMap::new(),
        times_of: (0, 0),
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
        CHOSEN.set(true);
        ui.global::<CleanState>().set_slab(i.clamp(SHRINK, BIN));
        refresh(ui);
    }));
    s.on_toggled(on(|ui, i| {
        let Some(row) = STATE.with(|s| s.borrow().rows.get(i as usize).cloned()).filter(|r| r.available) else { return };
        CHOSEN.set(true);
        match ui.global::<CleanState>().get_slab() {
            SHRINK => shrink_view::tick_file(&row.path),
            BUILDS => temp_files_view::tick_build(&row.path),
            TEMP => temp_files_view::tick_place(row.index),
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
            _ => {}
        }
        refresh(ui);
    });
    s.on_all_toggled(move || all(0));
    s.on_look(on(|ui, i| {
        let Some(row) = STATE.with(|s| s.borrow().rows.get(i as usize).cloned()) else { return };
        if ui.global::<CleanState>().get_slab() == SHRINK {
            crate::preview::open(STATE.with(|s| s.borrow().rows.iter().map(|r| r.path.clone()).collect()), i as usize);
        } else {
            temp_files_view::open_folder(&row.path);
        }
    }));
    let act = on(|ui, _| act(ui));
    s.on_act(move || act(0));
    refresh(ui);
}

/// The sheet's button.
fn act(ui: &AppWindow) {
    match ui.global::<CleanState>().get_slab() {
        SHRINK if sheet(SHRINK).run => ui.set_page(1),
        SHRINK => ui.global::<ShrinkState>().invoke_start(),
        BUILDS => temp_files_view::request_clean(temp_files_view::Scope::Builds),
        TEMP => temp_files_view::request_clean(temp_files_view::Scope::Temp),
        _ => temp_files_view::request_empty_bin(),
    }
    refresh(ui);
}

fn sheet(slab: i32) -> Sheet {
    match slab {
        SHRINK => shrink_view::sheet(LISTED),
        BUILDS => temp_files_view::builds_sheet(),
        TEMP => temp_files_view::temp_sheet(),
        _ => Sheet::default(),
    }
}

fn things(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", format::count(n as u64), if n == 1 { one } else { many })
}

/// The button's text for `n` ticked things that give `gives`.
fn button(slab: i32, n: usize, gives: u64, run: bool) -> String {
    let size = format::bytes(gives);
    match slab {
        SHRINK if run => "Open the shrink run".into(),
        BIN => "Empty Recycle Bin…".into(),
        _ if n == 0 => "Nothing ticked".into(),
        SHRINK => format!("Shrink {}, get {size}", things(n, "item", "items")),
        BUILDS => format!("Delete {}, get {size}…", things(n, "build folder", "build folders")),
        _ => format!("Clean {}, get {size}…", things(n, "place", "places")),
    }
}

/// Shows the stack and the chosen part anew. Cheap enough to call after every tick.
pub fn refresh(ui: &AppWindow) {
    if !ui.get_clean() {
        return;
    }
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
        (button(BIN, 1, 0, false), bin.get_bin_any() && !bin.get_busy())
    } else {
        (button(slab, sheet.ticked, sheet.gives, sheet.run), sheet.can_act)
    };
    s.set_act_text(text.into());
    s.set_can_act(can);
    s.set_all(sheet.all);
    s.set_note(sheet.note.as_str().into());
    let shrink = ui.global::<ShrinkState>();
    s.set_looking(sheet.looking || (slab == SHRINK && matches!(shrink.get_phase(), 1 | 2)));
    s.set_more(
        if sheet.more.0 == 0 {
            String::new()
        } else {
            format!("{} with less to give, {} in all, are on the Shrink page.", things(sheet.more.0, "more file", "more files"), format::bytes(sheet.more.1))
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
            let when = if slab == SHRINK { ", bin emptied" } else { "" };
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
    let now = crate::now_secs();
    let rows: Vec<CleanRow> = sheet.rows.iter().zip(times).map(|(r, t)| show(slab, r, t, now)).collect();
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.rows = sheet.rows;
        put(&state.model, rows);
    });
}

fn show(slab: i32, r: &Row, changed: i64, now: i64) -> CleanRow {
    let folder = if slab == SHRINK { r.path.parent().unwrap_or(&r.path) } else { &r.path };
    CleanRow {
        name: r.name.as_str().into(),
        place: folder.display().to_string().into(),
        changed: if changed == 0 { Default::default() } else { crate::rows::modified_text(changed, now).into() },
        now: match slab {
            SHRINK => format::bytes(r.size),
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
    }
}

/// When each row last changed, from the scan; 0 when it does not say.
fn changed_times(rows: &[Row]) -> Vec<i64> {
    crate::map::view::with_tree(|tree| {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let of = (std::ptr::from_ref(tree) as usize, tree.len());
            if state.times_of != of {
                state.times_of = of;
                state.times.clear();
            }
            let missing: Vec<&Path> = rows.iter().map(|r| r.path.as_path()).filter(|p| !state.times.contains_key(*p)).collect();
            for (path, time) in missing.iter().zip(crate::map::light::changed(tree, &missing)) {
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
        assert_eq!(button(SHRINK, 1, 2048, false), "Shrink 1 item, get 2.0 KB");
        assert_eq!(button(BUILDS, 2, 2048, false), "Delete 2 build folders, get 2.0 KB…");
        assert_eq!(button(TEMP, 0, 0, false), "Nothing ticked");
        assert_eq!(button(SHRINK, 0, 0, true), "Open the shrink run");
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
