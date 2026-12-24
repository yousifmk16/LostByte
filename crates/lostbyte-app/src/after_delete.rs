//! Keeps the scan on show in step with the disk after LostByte deleted something: the items
//! leave the Analyze lists, the treemap and every total without a new scan, with the open
//! folders, the scroll position and what else was selected left as they were.
//!
//! The work off the UI thread: ask the disk what is gone, build the tree without it, and work
//! out the totals again. What was deleted while a scan was running waits for its result.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lostbyte_core::deleted;
use lostbyte_core::tree::{NO_PARENT, NodeId, Tree};
use slint::{ComponentHandle, Weak};

use crate::scan_task::{Derived, derive};
use crate::shrink_view::modes::kind_of;
use crate::{AppWindow, Shared, ShrinkState, Zoom, lists};

thread_local! {
    static HOOK: RefCell<Option<(Weak<AppWindow>, Shared)>> = const { RefCell::new(None) };
}

/// A tree without the deleted items, ready to take the place of `base`.
pub struct Update {
    base: Arc<Tree>,
    tree: Tree,
    /// New id of every node of `base`, `NO_PARENT` for what is gone.
    map: Vec<NodeId>,
    derived: Derived,
    /// The Shrink page may list something that is gone.
    shrinkable: bool,
}

pub fn connect(ui: &AppWindow, app: &Shared) {
    HOOK.with(|h| *h.borrow_mut() = Some((ui.as_weak(), app.clone())));
}

fn with(f: impl FnOnce(&AppWindow, &Shared)) {
    let hook = HOOK.with(|h| h.borrow().clone());
    if let Some((weak, app)) = hook
        && let Some(ui) = weak.upgrade()
    {
        f(&ui, &app);
    }
}

/// Something was deleted, or was tried to be, at `paths` or inside them.
pub fn changed(paths: Vec<PathBuf>) {
    with(|ui, app| {
        app.borrow_mut().deleted.extend(paths);
        catch_up(ui, app);
    });
}

/// Brings the scan on show up to date with what was deleted, if there is a scan and anything
/// waits. One run at a time.
pub fn catch_up(ui: &AppWindow, app: &Shared) {
    let (tree, paths) = {
        let mut a = app.borrow_mut();
        let Some(tree) = a.tree.clone() else { return };
        if a.catching_up || a.deleted.is_empty() {
            return;
        }
        a.catching_up = true;
        (tree, std::mem::take(&mut a.deleted))
    };
    let spawned = std::thread::Builder::new().name("after-delete".into()).spawn(move || {
        let update = look(&tree, &paths, &lostbyte_core::cache::default_dir());
        let _ = slint::invoke_from_event_loop(move || with(|ui, app| finish(ui, app, &tree, paths, update)));
    });
    if spawned.is_err() {
        app.borrow_mut().catching_up = false;
        ui.set_status("Could not update the lists after deleting. Press Rescan to update them.".into());
    }
}

fn finish(ui: &AppWindow, app: &Shared, base: &Arc<Tree>, paths: Vec<PathBuf>, update: Option<Update>) {
    let current = {
        let mut a = app.borrow_mut();
        a.catching_up = false;
        let current = a.tree.as_ref().is_some_and(|t| Arc::ptr_eq(t, base));
        if !current {
            // A new scan took over; it may have read these before they were deleted.
            a.deleted.extend(paths);
        }
        current
    };
    if current {
        match update {
            Some(u) => show(ui, app, u),
            // Nothing of this scan is gone, but the drive may have more room.
            None => crate::show_volume(ui, app),
        }
    }
    catch_up(ui, app);
}

/// What `tree` looks like without what is gone at `paths`; `None` when nothing is. Reads the
/// disk; `cache_dir` keeps the labels for the next start.
pub fn look(tree: &Arc<Tree>, paths: &[PathBuf], cache_dir: &Path) -> Option<Update> {
    let gone = deleted::missing(tree, paths);
    if gone.is_empty() {
        return None;
    }
    let (new, map) = tree.without(&gone);
    let shrinkable = (0..tree.len() as NodeId)
        .any(|id| map[id as usize] == NO_PARENT && !tree.node(id).is_dir && tree.with_name(id, |n| kind_of(Path::new(n)).is_some()));
    let derived = derive(&new, &tree.path_buf(tree.root()), cache_dir);
    Some(Update { base: tree.clone(), tree: new, map, derived, shrinkable })
}

/// Puts the update on show.
pub fn show(ui: &AppWindow, app: &Shared, u: Update) {
    let Update { base, tree, map, derived, shrinkable } = u;
    lists::close_scan_menu(ui);
    let tree = Arc::new(tree);
    let to = |id: NodeId| map.get(id as usize).copied().filter(|&n| n != NO_PARENT);
    let key = |k: u64| NodeId::try_from(k).ok().and_then(to).map(u64::from);

    let (model, next_row, next_biggest, found) = {
        let mut a = app.borrow_mut();
        let model = a.model.clone();
        let next_row = model.neighbour(&|id| to(id).is_some()).and_then(to);
        let next_biggest = lists::focused(lists::BIGGEST).and_then(|k| {
            let at = a.biggest.iter().position(|&id| u64::from(id) == k)?;
            let (before, after) = a.biggest.split_at(at);
            after.iter().chain(before.iter().rev()).find_map(|&id| to(id))
        });
        // The treemap leaves a folder that is gone for the one it was in.
        a.focus = std::iter::once(a.focus).chain(base.ancestors(a.focus)).find_map(to).unwrap_or(tree.root());
        a.found = a.found.iter().filter_map(|&id| to(id)).collect();
        a.hold(tree.clone(), derived);
        model.replace_tree(tree.clone(), a.kinds.clone(), a.labels.clone(), &to);
        (model, next_row, next_biggest, a.found.clone())
    };
    crate::show_volume(ui, app);
    crate::show_kinds(ui, app);
    crate::fill_biggest(app, &tree, model.shows_hidden());
    lists::rekey(lists::TREE, key, next_row.map(u64::from));
    lists::rekey(lists::BIGGEST, key, next_biggest.map(u64::from));
    crate::show_found(ui, app, &tree, &found);
    ui.set_search_current(0);
    crate::analyze_actions::show_selection(ui, app);
    crate::render_treemap(ui, app, Zoom::None);
    crate::temp_files_view::tree_changed(ui, tree);
    if shrinkable {
        app.borrow_mut().shrink_stale = true;
        refresh_shrink(ui, app);
    }
    crate::trim_memory();
}

/// Plans the Shrink page again without the deleted files: when the page is open or is opened,
/// and not over files that are being shrunk or that were dropped on it.
pub fn refresh_shrink(ui: &AppWindow, app: &Shared) {
    if ui.get_page() != 1 || crate::shrink_view::is_running() || ui.global::<ShrinkState>().get_has_dropped() {
        return;
    }
    let (tree, labels) = {
        let mut a = app.borrow_mut();
        if !std::mem::take(&mut a.shrink_stale) {
            return;
        }
        (a.tree.clone(), a.labels.clone())
    };
    crate::shrink_view::on_tree(ui, tree, Some(labels));
}
