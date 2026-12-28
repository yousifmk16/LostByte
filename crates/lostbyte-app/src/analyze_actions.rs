//! Analyze page extras: the scan picker (All drives, drives, saved folders, Choose a folder…) and the actions on the selected tree row (open in
//! Explorer, copy path, move to the Recycle Bin).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lostbyte_core::format;
use lostbyte_core::space::{Volume, list_volumes};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::places;
use crate::settings::{self, Settings};
use crate::settings::view::View;
use crate::{AppWindow, PlaceItem, Shared};

/// One line per selected item for the action bar, e.g. "Videos · 12.3 GB".
pub fn selection_text(name: &str, size: u64, is_dir: bool, files: u64) -> String {
    if is_dir {
        format!("{name} · {} · {} files", format::bytes(size), format::count(files))
    } else {
        format!("{name} · {}", format::bytes(size))
    }
}

struct Picker {
    entries: Vec<places::Entry>,
    vols: Vec<Volume>,
    mask: u32,
    watch: Timer,
    view: Option<Rc<View>>,
}

thread_local! {
    static PICKER: RefCell<Picker> = RefCell::new(Picker { entries: Vec::new(), vols: Vec::new(), mask: 0, watch: Timer::default(), view: None });
}

fn show_places(ui: &AppWindow) {
    let saved = settings::current().saved_folders;
    let items: Vec<PlaceItem> = PICKER.with(|p| {
        let mut p = p.borrow_mut();
        p.entries = places::entries(&p.vols, &saved);
        p.entries
            .iter()
            .map(|e| PlaceItem {
                title: e.title.clone().into(),
                detail: e.detail.clone().into(),
                value: e.value().into(),
                kind: match e.pick {
                    places::Pick::AllDrives => 0,
                    places::Pick::Drive(_) => 1,
                    places::Pick::Folder(_) => 2,
                    places::Pick::Choose => 3,
                },
            })
            .collect()
    });
    ui.set_places(ModelRc::new(VecModel::from(items)));
}

/// Reads the drives (label, size) on a thread, then rebuilds the picker's list.
pub fn refresh_drives(ui: &AppWindow) {
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new()
        .name("drive-list".into())
        .spawn(move || {
            let vols = list_volumes().unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                PICKER.with(|p| p.borrow_mut().vols = vols);
                show_places(&ui);
            });
        });
}

fn save_folders(ui: &AppWindow, folders: Vec<String>) {
    if let Some(view) = PICKER.with(|p| p.borrow().view.clone()) {
        view.apply(ui, Settings { saved_folders: folders, ..settings::current() });
    }
    show_places(ui);
}

pub fn connect(ui: &AppWindow, app: &Shared, view: &Rc<View>) {
    show_places(ui);
    refresh_drives(ui);
    // A USB drive plugged in or removed changes the drive letters; the check costs no disk access.
    let w = ui.as_weak();
    PICKER.with(|p| {
        let mut p = p.borrow_mut();
        p.view = Some(view.clone());
        p.mask = places::drive_mask();
        p.watch.start(TimerMode::Repeated, Duration::from_millis(1500), move || {
            let now = places::drive_mask();
            let changed = PICKER.with(|p| std::mem::replace(&mut p.borrow_mut().mask, now) != now);
            if changed && let Some(ui) = w.upgrade() {
                refresh_drives(&ui);
            }
        });
    });

    let w = ui.as_weak();
    ui.on_place_chosen(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let Some(entry) = PICKER.with(|p| p.borrow().entries.get(i.max(0) as usize).cloned()) else { return };
        if entry.pick != places::Pick::Choose {
            let value = entry.value();
            ui.set_path(value.clone().into());
            ui.invoke_scan(value.into());
            return;
        }
        let start = ui.get_path().to_string();
        crate::folder_picker::pick(&ui, &start, move |ui, chosen| {
            let Some(folder) = chosen else { return };
            save_folders(ui, places::remember(&settings::current().saved_folders, &folder));
            ui.set_path(folder.clone().into());
            ui.invoke_scan(folder.into());
        });
    });
    let w = ui.as_weak();
    ui.on_place_forget(move |i| {
        let Some(ui) = w.upgrade() else { return };
        if let Some(places::Pick::Folder(f)) = PICKER.with(|p| p.borrow().entries.get(i.max(0) as usize).map(|e| e.pick.clone())) {
            save_folders(&ui, places::forget(&settings::current().saved_folders, &f));
        }
    });
    let w = ui.as_weak();
    ui.on_places_opened(move || {
        if let Some(ui) = w.upgrade() {
            refresh_drives(&ui);
        }
    });
    let hook = std::env::var("LOSTBYTE_OPEN_PICKER").unwrap_or_default();
    if hook == "1" || hook == "choose" {
        let w = ui.as_weak();
        Timer::single_shot(Duration::from_millis(1200), move || {
            let Some(ui) = w.upgrade() else { return };
            if hook == "choose" {
                let last = PICKER.with(|p| p.borrow().entries.len()) as i32 - 1;
                ui.invoke_place_chosen(last);
            } else {
                ui.invoke_open_places();
            }
        });
    }

    let a = app.clone();
    ui.on_selection_open(move || {
        if crate::lists::selected_count(crate::lists::TREE) > 1 {
            return crate::lists::act(crate::lists::TREE, "explorer");
        }
        if let Some((path, ..)) = selected(&a) {
            crate::temp_files_view::open_folder(&path);
        }
    });
    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_selection_copy(move || {
        if crate::lists::selected_count(crate::lists::TREE) > 1 {
            return crate::lists::act(crate::lists::TREE, "copy");
        }
        let (Some(ui), Some((path, ..))) = (w.upgrade(), selected(&a)) else { return };
        let msg = match copy_text(&path.display().to_string()) {
            Ok(()) => format!("Copied {}", path.display()),
            Err(e) => format!("Could not copy the path: {e}"),
        };
        ui.set_status(msg.into());
    });
    let a = app.clone();
    ui.on_selection_recycle(move || {
        if crate::lists::selected_count(crate::lists::TREE) > 1 {
            return crate::analyze_lists::recycle(&a, &crate::lists::selection(crate::lists::TREE));
        }
        let is_root = a.borrow().tree.as_ref().zip(a.borrow().model.selected()).is_some_and(|(t, id)| id == t.root());
        if is_root {
            return;
        }
        let warning = {
            let b = a.borrow();
            b.tree.as_ref().zip(b.model.selected()).and_then(|(t, id)| crate::deep_scan::warning(t, &b.labels, id))
        };
        if let Some((path, size, modified, is_dir)) = selected(&a) {
            crate::temp_files_view::request_trash(path, size, modified, is_dir, warning);
        }
    });
    ui.on_selection_uninstall(|| {
        if let Some((name, cmd)) = SELECTION.with(|s| s.borrow().uninstall.clone()) {
            crate::temp_files_view::request_uninstall(name, cmd);
        }
    });
    let w = ui.as_weak();
    ui.on_selection_fix(move || {
        let Some(fix) = SELECTION.with(|s| s.borrow().fix) else { return };
        if let (Err(e), Some(ui)) = (crate::deep_scan::open_fix(fix), w.upgrade()) {
            ui.set_status(format!("Could not open the Windows setting: {e}").into());
        }
    });
}

thread_local! {
    static SELECTION: std::cell::RefCell<crate::deep_scan::Selection> = std::cell::RefCell::default();
    static BREAKS_SERIAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn show_deep_scan(ui: &AppWindow, app: &Shared) {
    let serial = BREAKS_SERIAL.with(|s| {
        let next = s.get().wrapping_add(1);
        s.set(next);
        next
    });
    let (mut sel, async_job) = {
        let a = app.borrow();
        match (a.tree.as_ref(), a.model.selected()) {
            (Some(t), Some(id)) => {
                let (sel, needs_breaks) = crate::deep_scan::selection_fast(t, &a.labels, id);
                let job = needs_breaks.then(|| (std::sync::Arc::clone(t), std::sync::Arc::clone(&a.labels), id));
                (sel, job)
            }
            _ => (Default::default(), None),
        }
    };
    if let Some((tree, labels, id)) = async_job {
        sel.breaks = "Checking what uses it…".into();
        let weak = ui.as_weak();
        let _ = std::thread::Builder::new().name("deep-scan-breaks".into()).spawn(move || {
            let text = crate::deep_scan::breaks_for(&tree, &labels, id);
            let _ = slint::invoke_from_event_loop(move || {
                if BREAKS_SERIAL.with(|s| s.get()) != serial {
                    return;
                }
                SELECTION.with(|s| s.borrow_mut().breaks = text.clone());
                if let Some(ui) = weak.upgrade() {
                    ui.set_selection_breaks(text.into());
                }
            });
        });
    }
    show_deep_scan_for(ui, sel);
}

fn show_deep_scan_for(ui: &AppWindow, sel: crate::deep_scan::Selection) {
    ui.set_selection_tag(sel.tag.clone().into());
    ui.set_selection_tag_kind(sel.tag_kind);
    ui.set_selection_what(sel.what.clone().into());
    ui.set_selection_breaks(sel.breaks.clone().into());
    ui.set_selection_can_uninstall(sel.uninstall.is_some());
    ui.set_selection_fix_text(
        match sel.fix {
            Some(lostbyte_core::classify::Fix::PageFile) => "Page file settings",
            Some(lostbyte_core::classify::Fix::Storage) => "Storage settings",
            None => "",
        }
        .into(),
    );
    SELECTION.with(|s| *s.borrow_mut() = sel);
}

fn selected(app: &Shared) -> Option<(PathBuf, u64, i64, bool)> {
    let a = app.borrow();
    let tree = a.tree.as_ref()?;
    let id = a.model.selected()?;
    let n = tree.node(id);
    Some((tree.path_buf(id), n.size, n.modified, n.is_dir))
}

pub fn show_selection(ui: &AppWindow, app: &Shared) {
    if ui.get_new_ui() {
        crate::map::view::show_picks(ui, app);
    }
    if crate::lists::selected_count(crate::lists::TREE) > 1 {
        let items = crate::lists::selection(crate::lists::TREE);
        let size = crate::analyze_lists::total_size(&items);
        let root = app.borrow().tree.as_ref().map(|t| u64::from(t.root()));
        ui.set_selection_text(format!("{} items selected · {}", format::count(items.len() as u64), format::bytes(size)).into());
        ui.set_selection_is_root(items.iter().any(|i| Some(i.key) == root));
        BREAKS_SERIAL.with(|s| s.set(s.get() + 1));
        show_deep_scan_for(ui, Default::default());
        return;
    }
    let (text, is_root) = {
        let a = app.borrow();
        match (a.tree.as_ref(), a.model.selected()) {
            (Some(t), Some(id)) => {
                let n = t.node(id);
                let name = if id == t.root() { t.path(id) } else { t.name(id).as_ref().to_string() };
                (selection_text(&name, n.size, n.is_dir, u64::from(n.files)), id == t.root())
            }
            _ => (String::new(), false),
        }
    };
    ui.set_selection_text(text.clone().into());
    ui.set_selection_is_root(is_root);
    show_deep_scan(ui, app);
    let path = {
        let a = app.borrow();
        match (a.tree.as_ref(), a.model.selected()) {
            (Some(t), Some(id)) if !t.node(id).is_dir => Some(t.path_buf(id)),
            _ => None,
        }
    };
    let Some(path) = path else { return };
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("file-details".into()).spawn(move || {
        let on_disk = lostbyte_core::space::size_on_disk(&path).ok();
        let accessed = std::fs::metadata(&path).and_then(|m| m.accessed()).ok().map(unix_secs);
        let extra = details_text(on_disk, accessed, unix_secs(SystemTime::now()));
        if extra.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_selection_text() == text.as_str() {
                ui.set_selection_text(format!("{text} · {extra}").into());
            }
        });
    });
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn details_text(on_disk: Option<u64>, accessed: Option<u64>, now: u64) -> String {
    let mut parts = Vec::new();
    if let Some(b) = on_disk {
        parts.push(format!("{} on disk", format::bytes(b)));
    }
    if let Some(t) = accessed.filter(|&t| t > 0) {
        parts.push(format!("last opened {}", crate::history_view::when_text(t, now)));
    }
    parts.join(" · ")
}

#[cfg(windows)]
pub fn copy_text(text: &str) -> std::io::Result<()> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = wide.len() * 2;
    // SAFETY: standard clipboard sequence; the buffer is owned by the clipboard once SetClipboardData succeeds.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                GlobalFree(h);
                return Err(std::io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(h);
            if SetClipboardData(CF_UNICODETEXT, h as _).is_null() {
                GlobalFree(h);
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
pub fn copy_text(_text: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("copying is only supported on Windows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_name_disk_size_and_last_open() {
        assert_eq!(details_text(None, None, 100), "");
        assert_eq!(details_text(Some(4096), Some(0), 100), "4.0 KB on disk");
        assert_eq!(details_text(None, Some(100_000 - 7200), 100_000), "last opened 2 h ago");
    }

    #[test]
    fn selection_lines() {
        assert_eq!(selection_text("a.mp4", 2048, false, 1), "a.mp4 · 2.0 KB");
        assert!(selection_text("Videos", 2048, true, 3).ends_with("3 files"));
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "touches the real clipboard"]
    fn copies_to_the_clipboard() {
        copy_text("LostByte clipboard test").unwrap();
    }
}
