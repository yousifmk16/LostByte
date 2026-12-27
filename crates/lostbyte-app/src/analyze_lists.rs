//! The Analyze page's two file lists for multi-selection and the right-click menu: the size
//! tree (keys are node ids; the focused row stays the tree's main selection, which drives the
//! treemap and the action bar) and Biggest files.

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use lostbyte_core::format;
use lostbyte_core::classify::Labels;
use lostbyte_core::tree::{NodeId, Tree};
use slint::{ComponentHandle, Model, VecModel, Weak};

use crate::lists::{self, Extra, FileList, Item};
use crate::selection::Selection;
use crate::temp_files_view::Warning;
use crate::{AppWindow, FileItem, Shared};

pub fn item_of(app: &Shared, id: NodeId) -> Option<Item> {
    let a = app.borrow();
    let tree = a.tree.as_ref()?;
    if id as usize >= tree.len() {
        return None;
    }
    let n = tree.node(id);
    Some(Item { key: u64::from(id), path: tree.path_buf(id), size: n.size, is_dir: n.is_dir })
}

/// `p` as Windows compares paths: letter case and the kind of slash do not matter.
pub fn norm_path(p: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        std::path::PathBuf::from(p.to_string_lossy().replace('/', "\\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        p.to_path_buf()
    }
}

/// `items` without repeats and without what lies in another selected folder.
fn top_items(items: &[Item]) -> Vec<&Item> {
    let norms: Vec<std::path::PathBuf> = items.iter().map(|i| norm_path(&i.path)).collect();
    let dirs: HashSet<&std::path::Path> = items.iter().zip(&norms).filter(|(i, _)| i.is_dir).map(|(_, p)| p.as_path()).collect();
    let mut seen = HashSet::new();
    items
        .iter()
        .zip(&norms)
        .filter(|(_, p)| !p.ancestors().skip(1).any(|a| dirs.contains(a)) && seen.insert(p.as_path()))
        .map(|(i, _)| i)
        .collect()
}

/// Size of a selection, counting what lies in a selected folder once.
pub fn total_size(items: &[Item]) -> u64 {
    top_items(items).iter().map(|i| i.size).sum()
}

pub fn recycle_extra(items: &[Item], root: Option<u64>) -> Vec<Extra> {
    // Neither the whole scan nor a drive in it.
    if items.iter().any(|i| Some(i.key) == root || i.path.parent().is_none()) {
        return Vec::new();
    }
    let size = total_size(items);
    vec![Extra {
        id: "recycle",
        label: if crate::settings::current().confirm_before_delete { "Move to Recycle Bin…".into() } else { "Move to Recycle Bin".into() },
        detail: format!("{} · put back from the bin", format::bytes(size)),
        danger: true,
    }]
}

/// The Analyze lists' own menu lines.
fn analyze_extras(items: &[Item], root: Option<u64>) -> Vec<Extra> {
    let mut out = recycle_extra(items, root);
    if !out.is_empty() {
        out.push(Extra {
            id: "erase",
            label: "Delete permanently…".into(),
            detail: "Not to the bin · cannot be undone".into(),
            danger: true,
        });
    }
    out
}

fn run_analyze_extra(app: &Shared, id: &str, items: &[Item]) {
    match id {
        "recycle" => remove(app, items, false),
        "erase" => remove(app, items, true),
        _ => {}
    }
}

/// Moves `items` (tree nodes) to the Recycle Bin after the usual confirmation, with the Deep
/// scan warning of the most sensitive one.
pub fn recycle(app: &Shared, items: &[Item]) {
    remove(app, items, false);
}

fn remove(app: &Shared, items: &[Item], forever: bool) {
    let (picked, warning) = {
        let a = app.borrow();
        let Some(tree) = a.tree.as_ref() else { return };
        let top = top_items(items);
        let ids: Vec<NodeId> = top.iter().filter_map(|i| NodeId::try_from(i.key).ok()).filter(|&id| id != tree.root()).collect();
        let warning = strongest_warning(tree, &a.labels, &ids);
        let picked: Vec<_> = ids
            .iter()
            .map(|&id| {
                let n = tree.node(id);
                (tree.path_buf(id), n.size, n.modified, n.is_dir)
            })
            .collect();
        (picked, warning)
    };
    ask(picked, warning, forever);
}

fn strongest_warning(tree: &Tree, labels: &Labels, ids: &[NodeId]) -> Option<Warning> {
    let warnings: Vec<_> = ids.iter().filter_map(|&id| crate::deep_scan::warning(tree, labels, id)).collect();
    warnings.iter().find(|w| w.danger).or(warnings.first()).cloned()
}

/// Asks to move files of another page (Shrink, the preview) to the Recycle Bin. Those that are
/// gone already leave the lists.
pub fn recycle_files(paths: &[PathBuf]) {
    remove_files(paths, false);
}

/// Like [`recycle_files`], but for good.
pub fn erase_files(paths: &[PathBuf]) {
    remove_files(paths, true);
}

fn remove_files(paths: &[PathBuf], forever: bool) {
    let mut picked = Vec::new();
    let mut unread = Vec::new();
    let mut problem = String::new();
    for p in paths {
        match std::fs::metadata(p).and_then(|m| Ok((m.modified()?, m))) {
            Ok((modified, m)) => {
                let modified = modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
                picked.push((p.clone(), m.len(), modified, m.is_dir()));
            }
            Err(e) => {
                let name = p.file_name().unwrap_or(p.as_os_str()).to_string_lossy();
                problem = if e.kind() == std::io::ErrorKind::NotFound { format!("{name} is no longer there.") } else { format!("Could not read {name}: {e}") };
                unread.push(p.clone());
            }
        }
    }
    if !unread.is_empty() {
        // Later: the list that asks is still in use here.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            crate::shrink_view::on_deleted(&unread, Some(&problem));
            crate::preview::on_deleted(&unread, Some(&problem));
            crate::after_delete::changed(unread);
        });
    }
    let mut warning = None;
    crate::after_delete::with(|_, app| {
        let a = app.borrow();
        if let Some(tree) = &a.tree {
            warning = strongest_warning(tree, &a.labels, &lostbyte_core::deleted::locate(tree, paths));
        }
    });
    ask(picked, warning, forever);
}

fn ask(picked: Vec<(PathBuf, u64, i64, bool)>, warning: Option<Warning>, forever: bool) {
    if forever {
        if warning.as_ref().is_some_and(|w| w.danger) {
            crate::preview::note("Parts of Windows cannot be deleted permanently here.");
        } else {
            crate::temp_files_view::request_erase(picked, warning);
        }
        return;
    }
    match picked.len() {
        0 => {}
        1 => {
            let (path, size, modified, is_dir) = picked.into_iter().next().unwrap_or_default();
            crate::temp_files_view::request_trash(path, size, modified, is_dir, warning);
        }
        _ => crate::temp_files_view::request_trash_many(picked, warning),
    }
}

pub struct TreeList {
    pub app: Shared,
    pub ui: Weak<AppWindow>,
}

impl FileList for TreeList {
    fn keys(&self) -> Vec<u64> {
        let model = self.app.borrow().model.clone();
        model.ids().into_iter().map(u64::from).collect()
    }

    fn item(&self, row: usize) -> Option<Item> {
        let id = self.app.borrow().model.entry(row)?.id;
        item_of(&self.app, id)
    }

    fn show(&self, sel: &Selection<u64>) {
        let model = self.app.borrow().model.clone();
        let marked: HashSet<NodeId> = sel.keys().filter_map(|&k| NodeId::try_from(k).ok()).collect();
        let focus = sel.focus().filter(|&k| sel.contains(k)).and_then(|&k| NodeId::try_from(k).ok());
        // Ctrl+click took the focused row out: the one that is left is what the buttons act on.
        let focus = focus.or_else(|| if marked.len() == 1 { marked.iter().next().copied() } else { None });
        model.set_marked(marked);
        if focus.is_some() || sel.is_empty() {
            model.select(focus);
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_tree_multi(sel.len() > 1);
            crate::analyze_actions::show_selection(&ui, &self.app);
        }
    }

    fn clicked(&self, row: usize) {
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_row_clicked(row as i32);
        }
    }

    fn sideways(&self, row: usize, right: bool) -> Option<usize> {
        let model = self.app.borrow().model.clone();
        let to = model.sideways(row, right)?;
        crate::settle_rows(&self.app);
        Some(to)
    }

    /// The files of the same folder, in the order they are listed.
    fn browse(&self, row: usize) -> Vec<usize> {
        let a = self.app.borrow();
        let (Some(tree), ids) = (a.tree.as_ref(), a.model.ids()) else { return vec![row] };
        let node = |id: NodeId| ((id as usize) < tree.len()).then(|| tree.node(id));
        let Some(folder) = ids.get(row).and_then(|&id| node(id)).map(|n| n.parent) else { return vec![row] };
        (0..ids.len()).filter(|&r| node(ids[r]).is_some_and(|n| !n.is_dir && n.parent == folder)).collect()
    }

    fn can_shrink(&self) -> bool {
        true
    }

    fn shrink_files(&self, items: &[Item]) -> Vec<(std::path::PathBuf, u64)> {
        let a = self.app.borrow();
        let Some(tree) = a.tree.as_ref() else { return Vec::new() };
        let labelled = a.labels.fits(tree);
        let top = top_items(items);
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = top.iter().filter_map(|i| NodeId::try_from(i.key).ok()).collect();
        while let Some(id) = stack.pop() {
            if id as usize >= tree.len() {
                continue;
            }
            let n = tree.node(id);
            if n.is_dir {
                let lbl = if labelled { a.labels.label(tree, id) } else { lostbyte_core::classify::Label::Unknown };
                if tree.with_name(id, crate::shrink_view::plan::skip_dir_anywhere)
                    || lbl == lostbyte_core::classify::Label::Windows
                    || lostbyte_core::classify::is_kept(lbl)
                {
                    continue;
                }
                stack.extend(tree.children(id));
            } else {
                let name = tree.name(id);
                let lower = name.to_ascii_lowercase();
                if lower.contains(".lostbyte-orig-") || lower.ends_with(".lostbyte-tmp") {
                    continue;
                }
                if crate::shrink_view::modes::kind_of(std::path::Path::new(name.as_ref())).is_some() {
                    out.push((tree.path_buf(id), n.size));
                }
            }
        }
        out
    }

    fn extras(&self, items: &[Item]) -> Vec<Extra> {
        let root = self.app.borrow().tree.as_ref().map(|t| u64::from(t.root()));
        analyze_extras(items, root)
    }

    fn run_extra(&self, id: &str, items: &[Item]) {
        run_analyze_extra(&self.app, id, items);
    }

    fn delete_id(&self) -> Option<&'static str> {
        Some("recycle")
    }

    fn is_scan(&self) -> bool {
        true
    }
}

pub struct BiggestList {
    pub app: Shared,
    pub ui: Weak<AppWindow>,
    pub model: Rc<VecModel<FileItem>>,
}

impl FileList for BiggestList {
    fn keys(&self) -> Vec<u64> {
        self.app.borrow().biggest.iter().map(|&id| u64::from(id)).collect()
    }

    fn item(&self, row: usize) -> Option<Item> {
        let id = *self.app.borrow().biggest.get(row)?;
        item_of(&self.app, id)
    }

    fn show(&self, sel: &Selection<u64>) {
        let keys = self.keys();
        for (i, k) in keys.iter().enumerate() {
            if let Some(mut row) = self.model.row_data(i) {
                let on = sel.contains(k);
                if row.selected != on {
                    row.selected = on;
                    self.model.set_row_data(i, row);
                }
            }
        }
    }

    fn clicked(&self, row: usize) {
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_biggest_clicked(row as i32);
        }
    }

    fn can_shrink(&self) -> bool {
        true
    }

    fn extras(&self, items: &[Item]) -> Vec<Extra> {
        analyze_extras(items, None)
    }

    fn run_extra(&self, id: &str, items: &[Item]) {
        run_analyze_extra(&self.app, id, items);
    }

    fn delete_id(&self) -> Option<&'static str> {
        Some("recycle")
    }

    fn is_scan(&self) -> bool {
        true
    }
}

pub fn register(ui: &AppWindow, app: &Shared, biggest: Rc<VecModel<FileItem>>) {
    lists::register(lists::TREE, Rc::new(TreeList { app: app.clone(), ui: ui.as_weak() }));
    lists::register(lists::BIGGEST, Rc::new(BiggestList { app: app.clone(), ui: ui.as_weak(), model: biggest }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_drive_of_an_all_drives_scan_is_never_offered_for_deleting() {
        let item = |path: &str| Item { key: 7, path: PathBuf::from(path), size: 500, is_dir: true };
        assert!(analyze_extras(&[item(r"C:\")], Some(0)).is_empty());
        assert!(analyze_extras(&[item(r"C:\Photos"), item(r"D:\")], Some(0)).is_empty());
        assert_eq!(analyze_extras(&[item(r"C:\Photos")], Some(0)).len(), 2);
    }

    #[test]
    fn top_items_dedups_and_prunes_nested_case_insensitively() {
        let items = vec![
            Item { key: 1, path: PathBuf::from(r"C:\Photos"), size: 500, is_dir: true },
            Item { key: 2, path: PathBuf::from(r"c:\photos\a.jpg"), size: 100, is_dir: false },
            Item { key: 3, path: PathBuf::from(r"C:\PHOTOS"), size: 500, is_dir: true },
            Item { key: 4, path: PathBuf::from(r"C:\Photos2\b.jpg"), size: 50, is_dir: false },
        ];
        let top = top_items(&items);
        let keys: Vec<u64> = top.iter().map(|i| i.key).collect();
        assert_eq!(keys, [1, 4]);
        assert_eq!(total_size(&items), 550, "a file in a selected folder is not counted again");
    }
}
