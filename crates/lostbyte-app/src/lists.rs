//! Multi-selection and the right-click menu for every file list. Each list (Analyze tree,
//! Biggest files, Shrink files, History) registers a [`FileList`]; this module keeps its
//! [`Selection`], turns `ListSel` clicks, drags and keys into selection changes, and runs the
//! menu's actions on the whole selection: Preview, Open, Open in Explorer, Copy path,
//! Encode / Compress / Encode + compress (through the shrink queue), and the list's own.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lostbyte_core::format;
use slint::{ComponentHandle, ModelRc, VecModel, Weak};

use crate::selection::Selection;
use crate::shrink_view::modes::{self, Mode};
use crate::{AppWindow, ListSel, MenuEntry, RowSpan};

pub const TREE: i32 = 0;
pub const BIGGEST: i32 = 1;
pub const SHRINK: i32 = 2;
pub const HISTORY: i32 = 3;
const LISTS: usize = 4;

/// Files opened at once by Open and Open in Explorer.
const OPEN_AT_MOST: usize = 8;
/// Files whose size estimate is worked out for the menu; the rest are counted alike.
const ESTIMATE_AT_MOST: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub key: u64,
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
}

/// One menu line a list adds of its own.
pub struct Extra {
    pub id: &'static str,
    pub label: String,
    pub detail: String,
    pub danger: bool,
}

pub trait FileList {
    /// Keys of the rows, top to bottom.
    fn keys(&self) -> Vec<u64>;
    fn item(&self, row: usize) -> Option<Item>;
    /// Batch lookup for many rows at once (lists with derived row sets override to avoid O(N^2)).
    fn items(&self, rows: &[usize]) -> Vec<Item> {
        rows.iter().filter_map(|&r| self.item(r)).collect()
    }
    /// Shows `sel` on the rows (their `selected` flags, the focused row).
    fn show(&self, sel: &Selection<u64>);
    /// A plain click (no Ctrl or Shift) or Enter on a row: the list's own action.
    fn clicked(&self, _row: usize) {}
    /// ← or → on a row, in a list with folders: opens or closes it, and tells which row to go to.
    fn sideways(&self, _row: usize, _right: bool) -> Option<usize> {
        None
    }
    /// Top and height of a row in the list, where a plain row is `h` tall.
    fn row_span(&self, row: usize, h: f32) -> (f32, f32) {
        (row as f32 * h, h)
    }
    /// The row at `y` from the top of the first one; before and past the list it may name a
    /// row that is not there.
    fn row_at(&self, y: f32, h: f32) -> i64 {
        (y / h.max(1.0)).floor() as i64
    }
    /// The rows ← and → in the preview go through when only `row` is selected.
    fn browse(&self, _row: usize) -> Vec<usize> {
        (0..self.keys().len()).collect()
    }
    fn can_shrink(&self) -> bool {
        false
    }
    /// Shrinkable files covered by `items` (lists with folders can expand folders into their files).
    fn shrink_files(&self, items: &[Item]) -> Vec<(PathBuf, u64)> {
        items.iter().filter(|i| !i.is_dir).map(|i| (i.path.clone(), i.size)).collect()
    }
    fn extras(&self, _items: &[Item]) -> Vec<Extra> {
        Vec::new()
    }
    fn run_extra(&self, _id: &str, _items: &[Item]) {}
    /// Shows files of the scan (the Analyze page): a plain click on a file opens the menu, and
    /// the menu has more to offer.
    fn is_scan(&self) -> bool {
        false
    }
    /// Delete key: the list's Recycle Bin entry, if it has one.
    fn delete_id(&self) -> Option<&'static str> {
        None
    }
}

#[derive(Default)]
struct Lists {
    ui: Option<Weak<AppWindow>>,
    lists: Vec<Option<Rc<dyn FileList>>>,
    sel: Vec<Selection<u64>>,
    /// The open menu: its list, the items it acts on, and a number that tells its late
    /// estimates from a newer menu's.
    menu: Option<(i32, Vec<Item>)>,
    menu_serial: u64,
    menu_cancel: Option<Arc<AtomicBool>>,
    /// Opens the menu a moment after a click, unless a second click makes it a double-click.
    click_menu: Option<slint::Timer>,
    last_click: Option<(i32, u64, std::time::Instant)>,
    /// The file whose menu the mouse button now down closed: its click does not open it again.
    menu_shut: Option<(i32, u64)>,
}

/// Least distance of the menu to the edges of the window, as in app.slint.
const MENU_EDGE: f32 = 8.0;

/// Windows' usual time between the two clicks of a double-click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(500);
/// How long a click waits for a second one before its menu opens.
const MENU_AFTER: std::time::Duration = std::time::Duration::from_millis(260);

thread_local! {
    static LISTS_STATE: RefCell<Lists> = RefCell::new(Lists {
        lists: (0..LISTS).map(|_| None).collect(),
        sel: (0..LISTS).map(|_| Selection::default()).collect(),
        ..Lists::default()
    });
}

fn with<R>(f: impl FnOnce(&mut Lists) -> R) -> R {
    LISTS_STATE.with(|l| f(&mut l.borrow_mut()))
}

fn list(id: i32) -> Option<Rc<dyn FileList>> {
    with(|l| l.lists.get(id as usize).cloned().flatten())
}

fn ui() -> Option<AppWindow> {
    with(|l| l.ui.clone()).and_then(|w| w.upgrade())
}

/// A key for a path: the same path gives the same key across refreshes.
pub fn path_key(p: &Path) -> u64 {
    let mut h = DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

pub fn register(id: i32, l: Rc<dyn FileList>) {
    with(|s| {
        if let Some(slot) = s.lists.get_mut(id as usize) {
            *slot = Some(l);
        }
    });
}

fn sel_of(id: i32) -> Selection<u64> {
    with(|l| l.sel.get(id as usize).cloned().unwrap_or_default())
}

fn set_sel(id: i32, s: Selection<u64>) {
    with(|l| {
        if let Some(slot) = l.sel.get_mut(id as usize) {
            *slot = s;
        }
    });
}

/// Changes list `id`'s selection with `f(selection, keys)` and shows the result.
fn change<R>(id: i32, f: impl FnOnce(&mut Selection<u64>, &[u64]) -> R) -> Option<R> {
    let l = list(id)?;
    let keys = l.keys();
    let mut s = sel_of(id);
    let r = f(&mut s, &keys);
    set_sel(id, s.clone());
    l.show(&s);
    Some(r)
}

pub fn is_selected(id: i32, key: u64) -> bool {
    with(|l| l.sel.get(id as usize).is_some_and(|s| s.contains(&key)))
}

pub fn selected_count(id: i32) -> usize {
    with(|l| l.sel.get(id as usize).map_or(0, Selection::len))
}

/// After the rows changed: forgets keys that are gone, without redrawing (for lists that
/// read [`is_selected`] while they build their rows).
pub fn retain(id: i32, keys: &[u64]) {
    with(|l| {
        if let Some(s) = l.sel.get_mut(id as usize) {
            s.retain(keys);
        }
    });
}

/// After the rows changed: forgets keys that are gone and shows the rest.
pub fn refreshed(id: i32) {
    change(id, |s, keys| s.retain(keys));
}

/// After the items got new keys (`to`: the new key of one that is still there). When nothing
/// that was selected is left, `next` is selected instead.
pub fn rekey(id: i32, to: impl Fn(u64) -> Option<u64>, next: Option<u64>) {
    change(id, |s, keys| {
        let had = !s.is_empty();
        s.rekey(keys, |&k| to(k));
        if had
            && s.is_empty()
            && let Some(row) = next.and_then(|n| keys.iter().position(|&k| k == n))
        {
            s.click(keys, row);
        }
    });
}

/// Key of the row the keyboard is on.
pub fn focused(id: i32) -> Option<u64> {
    sel_of(id).focus().copied()
}

pub fn clear(id: i32) {
    change(id, |s, _| s.clear());
}

/// Selects only `key` (another part of the page picked an item, like the treemap).
pub fn select_only(id: i32, key: u64) {
    change(id, |s, keys| {
        if let Some(i) = keys.iter().position(|&k| k == key) {
            s.click(keys, i);
        } else {
            s.clear();
        }
    });
}

/// Puts `key` into the selection, or takes it out.
pub fn toggle(id: i32, key: u64) {
    change(id, |s, keys| {
        if let Some(i) = keys.iter().position(|&k| k == key) {
            s.toggle(keys, i);
        }
    });
}

/// Selects exactly `wanted`, as far as the list has them.
pub fn select_keys(id: i32, wanted: &[u64]) {
    change(id, |s, keys| {
        s.clear();
        let wanted: std::collections::HashSet<u64> = wanted.iter().copied().collect();
        for (i, k) in keys.iter().enumerate() {
            if wanted.contains(k) {
                s.toggle(keys, i);
            }
        }
    });
}

/// Keys of the selected rows that are in the list, top to bottom.
pub fn selected_keys(id: i32) -> Vec<u64> {
    let Some(l) = list(id) else { return Vec::new() };
    let keys = l.keys();
    sel_of(id).indices(&keys).into_iter().map(|i| keys[i]).collect()
}

/// The selected items, top to bottom.
pub fn selection(id: i32) -> Vec<Item> {
    let Some(l) = list(id) else { return Vec::new() };
    let keys = l.keys();
    let rows = sel_of(id).indices(&keys);
    l.items(&rows)
}

fn cancel_menu_estimate() {
    with(|l| {
        if let Some(c) = l.menu_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    });
}

/// Before the scan on show is replaced: closes a menu opened on its lists. The items it acts on
/// are known by their place in that scan, which is another file's place in the next one.
pub fn close_scan_menu(ui: &AppWindow) {
    if with(|l| l.menu.take_if(|m| matches!(m.0, TREE | BIGGEST))).is_some() {
        cancel_menu_estimate();
        ui.invoke_close_file_menu();
    }
}

#[cfg(test)]
pub fn menu_is_open() -> bool {
    with(|l| l.menu.is_some())
}

pub fn connect(ui: &AppWindow) {
    with(|l| l.ui = Some(ui.as_weak()));
    let s = ui.global::<ListSel>();
    s.on_clicked(|id, row, ctrl, shift| {
        cancel_menu_estimate();
        let row = row.max(0) as usize;
        change(id, |s, keys| match (ctrl, shift) {
            (false, false) => s.click(keys, row),
            (true, false) => s.toggle(keys, row),
            (add, true) => s.range(keys, row, add),
        });
        if !ctrl
            && !shift
            && let Some(l) = list(id)
        {
            l.clicked(row);
            click_menu(id, row, &*l);
        }
        shared(id);
    });
    s.on_dragged(|id, from, y, h| {
        cancel_menu_estimate();
        no_click_menu();
        let Some(to) = list(id).map(|l| l.row_at(y, h)) else { return };
        change(id, |s, keys| s.drag(keys, i64::from(from), to));
        shared(id);
    });
    s.on_row_span(|id, row, h| {
        let (top, height) = list(id).map_or((0.0, 0.0), |l| l.row_span(row.max(0) as usize, h));
        RowSpan { top, height }
    });
    s.on_activated(|id, row| {
        no_click_menu();
        let item = list(id).and_then(|l| l.item(row.max(0) as usize));
        if item.is_some_and(|i| !i.is_dir) {
            preview(id);
        }
    });
    s.on_key(|id, name, ctrl, shift| {
        let done = key(id, name, ctrl, shift);
        shared(id);
        done
    });
    s.on_page(|id, down, shift, view, h| {
        page(id, down, shift, view, h);
        shared(id);
    });
    s.on_menu(|id, row, x, y| {
        open_menu(id, row.max(0) as usize, x, y);
        shared(id);
    });
    s.on_menu_closed(|| {
        cancel_menu_estimate();
        with(|l| l.menu = None);
    });
    s.on_menu_chosen(|what| {
        let Some((id, items)) = with(|l| {
            if let Some(c) = l.menu_cancel.take() {
                c.store(true, Ordering::Relaxed);
            }
            l.menu.take()
        }) else {
            return;
        };
        run(id, what.as_str(), &items);
    });
}

/// With the map, the folder list and the biggest files show one selection. After the person
/// changed it in the biggest files, the folder list, which the map follows, takes it over.
fn shared(id: i32) {
    if id == BIGGEST
        && let Some(ui) = ui().filter(|ui| ui.get_new_ui())
    {
        crate::map::view::biggest_picked(&ui, &selected_keys(BIGGEST));
    }
}

fn no_click_menu() {
    with(|l| l.click_menu = None);
}

/// A plain click on a file of the scan: its menu opens beside the pointer. Folders open or close
/// instead, and a double-click shows the preview.
fn click_menu(id: i32, row: usize, l: &dyn FileList) {
    no_click_menu();
    // With the map, what is selected has its buttons below it.
    if ui().is_some_and(|ui| ui.get_new_ui()) {
        return;
    }
    let Some(item) = l.item(row).filter(|i| l.is_scan() && !i.is_dir) else { return };
    let now = std::time::Instant::now();
    let before = with(|s| s.last_click.replace((id, item.key, now)));
    if before.is_some_and(|(list, key, at)| (list, key) == (id, item.key) && now - at < DOUBLE_CLICK) {
        return;
    }
    if with(|s| s.menu_shut.take()) == Some((id, item.key)) {
        return;
    }
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, MENU_AFTER, move || {
        let Some(ui) = ui() else { return };
        let busy = ui.global::<crate::PreviewState>().get_open() || ui.global::<crate::TempFilesState>().get_confirm_open() || ui.get_page() != 0;
        // The rows may have changed since.
        let same = list(id).and_then(|l| l.item(row)).is_some_and(|i| i.key == item.key && i.path == item.path);
        // So may the selection, with the keyboard.
        if !busy && same && selected_count(id) == 1 && is_selected(id, item.key) {
            let s = ui.global::<ListSel>();
            open_menu(id, row, s.get_click_x() + 10.0, s.get_click_y() + 6.0);
        }
    });
    with(|s| s.click_menu = Some(timer));
}

/// The pointer moved to `y` in the window. While rows are being selected by dragging, the list
/// follows it even after the row the drag started on scrolled away.
pub fn pointer_moved(y: f32) {
    let Some(ui) = ui() else { return };
    let s = ui.global::<ListSel>();
    if s.get_drag_list() >= 0 {
        s.set_drag_y(y);
    }
}

/// A mouse button went down at `x`, `y` in the window, before Slint sees it. Slint would use up
/// a click beside the open menu to close it, and every click on a file opens one: it closes here,
/// so that the click still reaches the row under it.
pub fn pointer_pressed(x: f32, y: f32) {
    with(|l| l.menu_shut = None);
    let Some(ui) = ui() else { return };
    let Some((list, only)) = with(|l| l.menu.as_ref().map(|(id, items)| (*id, (items.len() == 1).then(|| items[0].key)))) else { return };
    let s = ui.global::<ListSel>();
    let window = ui.window().size().to_logical(ui.window().scale_factor());
    let (w, h) = (s.get_menu_width(), s.get_menu_height());
    let left = s.get_menu_x().min(window.width - w - MENU_EDGE).max(MENU_EDGE);
    let top = s.get_menu_y().min(window.height - h - MENU_EDGE).max(MENU_EDGE);
    let inside = (left..left + w).contains(&x) && (top..top + h).contains(&y);
    if inside || !matches!(list, TREE | BIGGEST) {
        return;
    }
    close_scan_menu(&ui);
    with(|l| l.menu_shut = only.map(|key| (list, key)));
}

/// The left button came up, or the window lost the pointer: ends a drag.
pub fn pointer_released() {
    if let Some(ui) = ui() {
        ui.global::<ListSel>().set_drag_list(-1);
    }
}

/// Scrolls list `id` until `row` shows.
fn reveal(id: i32, row: usize) {
    let Some(ui) = ui() else { return };
    let s = ui.global::<ListSel>();
    s.set_reveal_list(id);
    s.set_reveal_row(row as i32);
    s.set_reveal_count(s.get_reveal_count().wrapping_add(1));
}

/// For screenshots: `LOSTBYTE_DEMO_SELECT=1:0,2,3@640,420` selects rows 0, 2 and 3 of list 1
/// once it has rows, then opens the menu at (640, 420) when a position is given.
pub fn demo_from_env() {
    let Some(spec) = std::env::var("LOSTBYTE_DEMO_SELECT").ok().filter(|v| !v.is_empty()) else { return };
    let (head, at) = spec.split_once('@').map_or((spec.as_str(), None), |(h, a)| (h, Some(a.to_string())));
    let Some((id, rows)) = head.split_once(':') else { return };
    let Ok(id) = id.trim().parse::<i32>() else { return };
    let rows: Vec<usize> = rows.split(',').filter_map(|r| r.trim().parse().ok()).collect();
    let at: Option<(f32, f32)> = at.and_then(|a| {
        let (x, y) = a.split_once(',')?;
        Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
    });
    let timer = Rc::new(slint::Timer::default());
    let t = timer.clone();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(500), move || {
        let ready = list(id).is_some_and(|l| rows.iter().all(|&r| r < l.keys().len()));
        if !ready {
            return;
        }
        t.stop();
        change(id, |s, keys| {
            s.clear();
            for &r in &rows {
                s.toggle(keys, r);
            }
        });
        if let (Some((x, y)), Some(&r)) = (at, rows.first()) {
            open_menu(id, r, x, y);
        }
    });
    std::mem::forget(timer);
}

/// How many rows from row `from` on, not counting it, fit in `view`: at least one.
fn rows_in_view(l: &dyn FileList, from: usize, last: usize, down: bool, view: f32, h: f32) -> i64 {
    let (mut at, mut used, mut rows) = (from, 0.0, 0);
    while if down { at < last } else { at > 0 } {
        at = if down { at + 1 } else { at - 1 };
        used += l.row_span(at, h).1.max(1.0);
        // Half a pixel off for rounding.
        if used > view + 0.5 {
            break;
        }
        rows += 1;
    }
    rows.max(1)
}

/// Page Up and Page Down: as many rows as the list shows at once.
fn page(id: i32, down: bool, shift: bool, view: f32, h: f32) {
    cancel_menu_estimate();
    no_click_menu();
    let Some(l) = list(id) else { return };
    let at = change(id, |s, keys| {
        let rows = s.focus_index(keys).map_or(1, |from| rows_in_view(&*l, from, keys.len() - 1, down, view, h));
        s.step(keys, if down { rows } else { -rows }, shift)
    });
    if let Some(row) = at.flatten() {
        reveal(id, row);
    }
}

fn key(id: i32, name: slint::SharedString, ctrl: bool, shift: bool) -> bool {
    cancel_menu_estimate();
    no_click_menu();
    let Some(l) = list(id) else { return false };
    let step = |delta: i64| {
        let at = change(id, |s, keys| s.step(keys, delta, shift)).flatten();
        if let Some(row) = at {
            reveal(id, row);
        }
        true
    };
    match name.as_str() {
        "up" => step(-1),
        "down" => step(1),
        "left" | "right" if !ctrl && !shift => {
            let Some(row) = sel_of(id).focus_index(&l.keys()) else { return false };
            let Some(to) = l.sideways(row, name == "right") else { return false };
            change(id, |s, keys| s.click(keys, to));
            reveal(id, to);
            true
        }
        "home" => step(i64::MIN / 2),
        "end" => step(i64::MAX / 2),
        "a" if ctrl => {
            change(id, |s, keys| s.select_all(keys));
            true
        }
        "esc" => {
            let had = selected_count(id) > 0;
            clear(id);
            had
        }
        "space" => {
            preview(id);
            true
        }
        "enter" => {
            let keys = l.keys();
            match sel_of(id).focus_index(&keys) {
                Some(row) => {
                    l.clicked(row);
                    true
                }
                None => false,
            }
        }
        "delete" => match l.delete_id() {
            Some(what) => {
                let what = if shift && l.is_scan() { "erase" } else { what };
                let items = selection(id);
                if !items.is_empty() {
                    run(id, what, &items);
                }
                true
            }
            None => false,
        },
        _ => false,
    }
}

/// Opens the preview on the focused row; ← → go through the selection, or through the rows the
/// list gives when only one is selected.
pub fn preview(id: i32) {
    let Some(l) = list(id) else { return };
    let keys = l.keys();
    let s = sel_of(id);
    let focus = s.focus_index(&keys);
    let picked = s.indices(&keys);
    let rows: Vec<usize> = match picked.as_slice() {
        [one] => l.browse(*one),
        _ => picked,
    };
    // With a folder alone selected, the files listed next to it are not what was asked for.
    if !l.items(&s.indices(&keys)).iter().any(|i| !i.is_dir) {
        return;
    }
    let items: Vec<Item> = l.items(&rows).into_iter().filter(|i| !i.is_dir).collect();
    let at_path = focus.and_then(|r| l.item(r)).map(|i| i.path);
    let at = at_path.and_then(|p| items.iter().position(|i| i.path == p)).unwrap_or(0);
    crate::preview::open(items.into_iter().map(|i| i.path).collect(), at);
}

fn entry(id: &str, label: &str, detail: String, keys: &str, enabled: bool, gap: bool) -> MenuEntry {
    MenuEntry {
        id: id.into(),
        label: label.into(),
        detail: detail.into(),
        keys: keys.into(),
        enabled,
        danger: false,
        gap,
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", format::count(n as u64), if n == 1 { one } else { many })
}

/// What to say after opening `total` items, of which the `failed` ones could not be: nothing when
/// all of them opened.
fn opened_note(total: usize, failed: &[String]) -> Option<String> {
    let opened = total.min(OPEN_AT_MOST) - failed.len();
    let of = plural(total, "item", "items");
    match failed {
        [] if total > OPEN_AT_MOST => Some(format!("Opened the first {OPEN_AT_MOST} of {of}.")),
        [] => None,
        [one] if total == 1 => Some(one.clone()),
        [first, ..] => Some(format!("Opened {opened} of {of}. {first}")),
    }
}

/// Text for a mode's line: how many files it takes and, once known, the saving.
fn mode_detail(mode: Mode, files: usize, saving: Option<u64>) -> String {
    let what = match mode {
        Mode::Encode => "re-encode",
        Mode::Compress => "lossless",
        Mode::Both => "encode + lossless",
    };
    let n = plural(files, "file", "files");
    match saving {
        None => format!("{what} · {n} · estimating…"),
        Some(0) => format!("{what} · {n} · little to gain"),
        Some(b) => format!("{what} · {n} · ~{} saved", format::bytes(b)),
    }
}

fn open_menu(id: i32, row: usize, x: f32, y: f32) {
    let (Some(l), Some(ui)) = (list(id), ui()) else { return };
    let keys = l.keys();
    if keys.get(row).is_some_and(|k| !is_selected(id, *k)) {
        change(id, |s, keys| s.click(keys, row));
    }
    let items = selection(id);
    if items.is_empty() {
        return;
    }
    let files: Vec<&Item> = items.iter().filter(|i| !i.is_dir).collect();
    let mut lines = vec![
        entry("preview", "Preview", String::new(), "Space", !files.is_empty(), false),
        entry("open", "Open", String::new(), "", items.len() <= OPEN_AT_MOST, false),
        entry("explorer", "Open in Explorer", String::new(), "", true, false),
        entry("copy", if items.len() == 1 { "Copy path" } else { "Copy paths" }, String::new(), "", true, false),
    ];
    if l.is_scan() {
        lines.push(entry("name", if items.len() == 1 { "Copy name" } else { "Copy names" }, String::new(), "", true, false));
        if let [one] = items.as_slice() {
            lines.push(entry("properties", "Properties", String::new(), "", true, false));
            if one.is_dir {
                lines.push(entry("scan", "Scan this folder", String::new(), "", true, false));
            }
        }
    }
    let shrinkable: Vec<(PathBuf, u64, crate::shrink_view::Kind)> = if l.can_shrink() {
        l.shrink_files(&items)
            .into_iter()
            .filter_map(|(path, size)| Some((path.clone(), size, modes::kind_of(&path)?)))
            .collect()
    } else {
        Vec::new()
    };
    let kinds: Vec<_> = shrinkable.iter().map(|f| f.2).collect();
    let menu_modes = modes::menu_modes(&kinds);
    for (n, m) in menu_modes.iter().enumerate() {
        let count = kinds.iter().filter(|&&k| m.applies(k)).count();
        lines.push(entry(m.id(), m.label(), mode_detail(*m, count, None), "", true, n == 0));
    }
    if l.is_scan() {
        if !menu_modes.is_empty() {
            let line = entry("shrink-list", "Add to Shrink list", String::new(), "", true, false);
            let at = lines.len() - menu_modes.len();
            lines.insert(at, MenuEntry { gap: true, ..line });
            lines[at + 1].gap = false;
        }
        // Videos, pictures and PDFs are packed already: Windows would gain nothing.
        if items.iter().any(|i| i.is_dir || modes::kind_of(&i.path).is_none()) {
            lines.push(entry("pack", "Compress with Windows", "Stays in place and opens as before".into(), "", true, menu_modes.is_empty()));
        }
        if let [one] = items.as_slice()
            && !one.is_dir
            && lostbyte_core::space::size_on_disk(&one.path).is_ok_and(|b| b > 0 && b + 4096 < one.size)
        {
            lines.push(entry("unpack", "Undo Windows compression", String::new(), "", true, false));
        }
    }
    for (n, e) in l.extras(&items).into_iter().enumerate() {
        let keys = match e.id {
            "erase" => "Shift+Del",
            id if Some(id) == l.delete_id() => "Del",
            _ => "",
        };
        let mut line = entry(e.id, &e.label, e.detail, keys, true, n == 0);
        line.danger = e.danger;
        lines.push(line);
    }
    let size = crate::analyze_lists::total_size(&items);
    let title = if items.len() == 1 {
        items[0].path.file_name().map_or_else(|| items[0].path.display().to_string(), |n| n.to_string_lossy().into_owned())
    } else {
        format!("{} · {}", plural(items.len(), "item", "items"), format::bytes(size))
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let serial = with(|s| {
        if let Some(prev) = s.menu_cancel.replace(Arc::clone(&cancel)) {
            prev.store(true, Ordering::Relaxed);
        }
        s.menu = Some((id, items));
        s.menu_serial += 1;
        s.menu_serial
    });
    let s = ui.global::<ListSel>();
    s.set_menu_title(title.into());
    s.set_menu_items(ModelRc::new(VecModel::from(lines)));
    s.set_menu_list(id);
    s.set_menu_x(x);
    s.set_menu_y(y);
    ui.invoke_show_file_menu();
    if !menu_modes.is_empty() {
        estimate(serial, cancel, shrinkable, menu_modes);
    }
}

/// Works out each mode's saving on a thread and fills it into the open menu.
fn estimate(serial: u64, cancel: Arc<AtomicBool>, files: Vec<(PathBuf, u64, crate::shrink_view::Kind)>, wanted: Vec<Mode>) {
    let preset = crate::shrink_view::video_preset();
    let opts = crate::shrink_view::options::current();
    let probe = crate::preview::video::tools().is_some();
    let _ = std::thread::Builder::new().name("menu-estimate".into()).spawn(move || {
        let sample = &files[..files.len().min(ESTIMATE_AT_MOST)];
        let mut out = Vec::new();
        for m in wanted {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let (mut saved, mut seen, mut all) = (0u64, 0u64, 0u64);
            for (_, size, kind) in &files {
                if m.applies(*kind) {
                    all += size;
                }
            }
            for (path, size, kind) in sample.iter().filter(|f| m.applies(f.2)) {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if std::fs::symlink_metadata(path).is_ok_and(|meta| lostbyte_shrink::is_unsafe_to_read(&meta)) {
                    continue;
                }
                let r = modes::ratio(*kind, m, path, preset, &opts, probe);
                saved += (*size as f64 * (1.0 - r)) as u64;
                seen += size;
            }
            let total = if seen > 0 { (saved as f64 * all as f64 / seen as f64) as u64 } else { 0 };
            let count = files.iter().filter(|f| m.applies(f.2)).count();
            out.push((m, count, total));
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if with(|s| s.menu_serial) != serial {
                return;
            }
            let Some(ui) = ui() else { return };
            let s = ui.global::<ListSel>();
            let model = s.get_menu_items();
            for i in 0..slint::Model::row_count(&model) {
                let Some(mut e) = slint::Model::row_data(&model, i) else { continue };
                if let Some((m, count, total)) = out.iter().find(|(m, ..)| m.id() == e.id.as_str()) {
                    e.detail = mode_detail(*m, *count, Some(*total)).into();
                    slint::Model::set_row_data(&model, i, e);
                }
            }
        });
    });
}

/// Selects only row `row` of list `id` and runs `what` on it (a button on the row).
pub fn act_on(id: i32, row: i32, what: &str) {
    change(id, |s, keys| s.click(keys, row.max(0) as usize));
    act(id, what);
}

/// Runs a menu action on list `id`'s selection (the action bar's buttons with several rows).
pub fn act(id: i32, what: &str) {
    let items = selection(id);
    if !items.is_empty() {
        run(id, what, &items);
    }
}

fn status(text: String) {
    if let Some(ui) = ui() {
        ui.set_status(text.into());
    }
}

/// Runs a typed command's action on files of the scan. Deleting always asks first.
pub fn run_command(what: &str, items: &[Item]) {
    if items.is_empty() {
        return;
    }
    match what {
        "preview" => {
            let files: Vec<PathBuf> = items.iter().filter(|i| !i.is_dir).map(|i| i.path.clone()).collect();
            if files.is_empty() {
                status("Only files have a preview.".into());
            }
            crate::preview::open(files, 0);
        }
        "recycle" => {
            crate::temp_files_view::ask_anyway(true);
            run(TREE, what, items);
            // Nothing was asked when nothing could be deleted.
            crate::temp_files_view::ask_anyway(false);
        }
        // LostByte's own lossless way for the files it knows, Windows' for the rest.
        "compress-any" => {
            let own = items.iter().all(|i| !i.is_dir && modes::kind_of(&i.path).is_some_and(|k| Mode::Compress.applies(k)));
            run(TREE, if own { "compress" } else { "pack" }, items);
        }
        _ => run(TREE, what, items),
    }
}

fn run(id: i32, what: &str, items: &[Item]) {
    match what {
        "name" => {
            let names: Vec<_> = items.iter().map(|i| i.path.file_name().unwrap_or(i.path.as_os_str()).to_string_lossy()).collect();
            status(match crate::analyze_actions::copy_text(&names.join("\r\n")) {
                Ok(()) if items.len() == 1 => format!("Copied {}", names[0]),
                Ok(()) => format!("Copied {} names", format::count(items.len() as u64)),
                Err(e) => format!("Could not copy: {e}"),
            });
        }
        "properties" => {
            if let Err(e) = crate::deep_scan::show_properties(&items[0].path) {
                status(e.to_string());
            }
        }
        "scan" => {
            if let (Some(ui), Some(folder)) = (ui(), items.iter().find(|i| i.is_dir)) {
                let path: slint::SharedString = folder.path.display().to_string().into();
                ui.set_path(path.clone());
                ui.invoke_scan(path);
            } else {
                status("Only a folder can be scanned.".into());
            }
        }
        "shrink-list" => {
            let files = list(id).map(|l| l.shrink_files(items)).unwrap_or_default();
            status(match crate::shrink_view::add_to_list(files.into_iter().map(|f| f.0).collect()) {
                Ok(0) => "Already on the Shrink list.".into(),
                Ok(n) => format!("Added {} to the Shrink list. Start it on the Shrink page.", plural(n, "file", "files")),
                Err(e) => e,
            });
        }
        "pack" | "unpack" => {
            if !crate::temp_files_view::compress_in_place(items.iter().map(|i| i.path.clone()).collect(), what == "unpack") {
                status(crate::temp_files_view::BUSY.into());
            }
        }
        "preview" => preview(id),
        "open" => {
            let failed = items.iter().take(OPEN_AT_MOST).filter_map(|i| {
                crate::deep_scan::shell_open(&i.path.display().to_string(), "").err().map(|e| e.to_string())
            });
            if let Some(note) = opened_note(items.len(), &failed.collect::<Vec<_>>()) {
                status(note);
            }
        }
        "explorer" => {
            let mut folders: Vec<&Path> = Vec::new();
            for i in items {
                let folder = i.path.parent().unwrap_or(&i.path);
                if !folders.contains(&folder) {
                    folders.push(folder);
                    crate::temp_files_view::open_folder(&i.path);
                }
                if folders.len() >= OPEN_AT_MOST {
                    break;
                }
            }
        }
        "copy" => {
            let text = items.iter().map(|i| i.path.display().to_string()).collect::<Vec<_>>().join("\r\n");
            let msg = match crate::analyze_actions::copy_text(&text) {
                Ok(()) if items.len() == 1 => format!("Copied {}", items[0].path.display()),
                Ok(()) => format!("Copied {} paths", format::count(items.len() as u64)),
                Err(e) => format!("Could not copy: {e}"),
            };
            status(msg);
        }
        other => {
            if let Some(mode) = Mode::from_id(other) {
                let files: Vec<(PathBuf, u64)> = list(id)
                    .map(|l| l.shrink_files(items))
                    .unwrap_or_else(|| items.iter().filter(|i| !i.is_dir).map(|i| (i.path.clone(), i.size)).collect());
                let msg = match crate::shrink_view::start_files(files, mode) {
                    Ok(n) => format!(
                        "{}: {} sent to the shrink queue. Follow it on the Shrink tab; History can undo each one.",
                        mode.label(),
                        plural(n, "file", "files")
                    ),
                    Err(e) => e,
                };
                status(msg);
            } else if let Some(l) = list(id) {
                l.run_extra(other, items);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_keys_are_stable() {
        assert_eq!(path_key(Path::new(r"C:\a\b.jpg")), path_key(&PathBuf::from(r"C:\a\b.jpg")));
        assert_ne!(path_key(Path::new("a")), path_key(Path::new("b")));
    }

    #[test]
    fn opening_says_what_did_not_open() {
        let bad = |n: usize| (0..n).map(|i| format!("error {i}")).collect::<Vec<_>>();
        assert_eq!(opened_note(1, &[]), None);
        assert_eq!(opened_note(8, &[]), None);
        assert_eq!(opened_note(9, &[]).unwrap(), "Opened the first 8 of 9 items.");
        assert_eq!(opened_note(1, &bad(1)).unwrap(), "error 0");
        assert_eq!(opened_note(3, &bad(1)).unwrap(), "Opened 2 of 3 items. error 0");
        // The limit does not hide the error.
        assert_eq!(opened_note(9, &bad(2)).unwrap(), "Opened 6 of 9 items. error 0");
        assert_eq!(opened_note(20, &bad(8)).unwrap(), "Opened 0 of 20 items. error 0");
    }

    #[test]
    fn mode_lines_say_what_and_how_much() {
        assert_eq!(mode_detail(Mode::Encode, 3, None), "re-encode · 3 files · estimating…");
        assert_eq!(mode_detail(Mode::Compress, 1, Some(0)), "lossless · 1 file · little to gain");
        assert!(mode_detail(Mode::Both, 2, Some(5 << 20)).ends_with("~5.0 MB saved"));
    }
}
