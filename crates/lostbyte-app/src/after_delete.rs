//! Keeps the scan on show in step with the disk after LostByte deleted something, shrank a file or
//! put one back: what is gone leaves the Analyze lists, the treemap and every total without a new scan, with the open
//! folders, the scroll position and what else was selected left as they were.
//!
//! The work off the UI thread: ask the disk what is gone, build the tree without it, and work
//! out the totals again. What was deleted while a scan was running waits for its result.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lostbyte_core::deleted;
use lostbyte_core::tree::{Changes, NO_PARENT, NodeId, Tree};
use lostbyte_shrink::journal::SwapId;
use lostbyte_shrink::queue::open_journal;
use slint::{ComponentHandle, Weak};

use crate::scan_task::{Derived, derive};
use crate::{AppWindow, Shared, Zoom, lists};

thread_local! {
    static HOOK: RefCell<Option<(Weak<AppWindow>, Shared)>> = const { RefCell::new(None) };
}

/// A tree as the disk is now, ready to take the place of `base`.
pub struct Update {
    base: Arc<Tree>,
    tree: Tree,
    /// New id of every node of `base`, `NO_PARENT` for what is gone.
    map: Vec<NodeId>,
    derived: Derived,
}

pub fn connect(ui: &AppWindow, app: &Shared) {
    HOOK.with(|h| *h.borrow_mut() = Some((ui.as_weak(), app.clone())));
}

pub fn with(f: impl FnOnce(&AppWindow, &Shared)) {
    let hook = HOOK.with(|h| h.borrow().clone());
    if let Some((weak, app)) = hook
        && let Some(ui) = weak.upgrade()
    {
        f(&ui, &app);
    }
}

/// Something was deleted or changed, or was tried to be, at `paths` or inside them.
pub fn changed(paths: Vec<PathBuf>) {
    with(|ui, app| {
        app.borrow_mut().deleted.extend(paths);
        catch_up(ui, app);
    });
}

/// Files were shrunk or put back in these changes. Their paths are in the journal, also the new
/// one where the kind of file changed.
pub fn swapped(ids: Vec<SwapId>) {
    /// Notes of deleted items are kept in the same list, which is not endless.
    const NOTED: usize = 2000;
    if ids.is_empty() {
        return;
    }
    let journal = crate::shrink_view::journal_path();
    // Without a thread the sizes wait for the next scan.
    let _ = std::thread::Builder::new().name("after-shrink".into()).spawn(move || {
        let ids: HashSet<SwapId> = ids.into_iter().collect();
        let entries = open_journal(&journal).and_then(|j| j.entries()).unwrap_or_default();
        let paths: Vec<PathBuf> =
            entries.into_iter().filter(|e| ids.contains(&e.id)).flat_map(|e| std::iter::once(e.original).chain(e.target)).collect();
        let noted = &paths[..paths.len().min(NOTED)];
        let _ = deleted::note(&lostbyte_core::cache::default_dir(), noted, lostbyte_core::cache::now());
        let _ = slint::invoke_from_event_loop(move || changed(paths));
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
        ui.set_status("Could not update the lists. Press Rescan to update them.".into());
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
            // Nothing of this scan changed, but the drive may have more room.
            None => crate::show_volume(ui, app),
        }
    }
    catch_up(ui, app);
}

/// What `tree` looks like with what changed at `paths`; `None` when nothing did. Reads the
/// disk; `cache_dir` keeps the labels for the next start.
pub fn look(tree: &Arc<Tree>, paths: &[PathBuf], cache_dir: &Path) -> Option<Update> {
    let changes = deleted::changes(tree, paths);
    (!changes.is_empty()).then(|| follow(tree, &changes, cache_dir))
}

pub fn follow(tree: &Arc<Tree>, changes: &Changes, cache_dir: &Path) -> Update {
    let (mut new, map) = tree.with(changes);
    let derived = derive(&mut new, &tree.path_buf(tree.root()), cache_dir);
    Update { base: tree.clone(), tree: new, map, derived }
}

/// Puts the update on show.
pub fn show(ui: &AppWindow, app: &Shared, u: Update) {
    let Update { base, tree, map, derived } = u;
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
        // What a typed command found is out of date, and so is the line that says what Enter does.
        if a.command.take().is_some() {
            a.found.clear();
            ui.set_search_note("The files changed. Type the command again.".into());
        }
        a.found = a.found.iter().filter_map(|&id| to(id)).collect();
        a.hold(tree.clone(), derived);
        model.replace_tree(tree.clone(), a.kinds.clone(), a.labels.clone(), &to);
        (model, next_row, next_biggest, a.found.clone())
    };
    crate::show_volume(ui, app);
    crate::show_kinds(ui, app);
    crate::fill_biggest(app, &tree, model.shows_hidden());
    // The next row of the list on show is selected, there and on the map. On the map alone
    // nothing is: a neighbour there can be anything.
    let next = match (ui.get_list_open(), ui.get_list_tab()) {
        (false, _) => None,
        (true, 0) => next_row,
        (true, _) => next_biggest,
    };
    if let Some(id) = next {
        model.reveal(id);
    }
    lists::rekey(lists::TREE, key, next.map(u64::from));
    lists::rekey(lists::BIGGEST, key, next.map(u64::from));
    crate::show_found(ui, app, &tree, &found);
    ui.set_search_current(0);
    crate::analyze_actions::show_selection(ui, app);
    crate::render_treemap(ui, app, Zoom::None);
    crate::map::view::show_place(ui, app);
    crate::temp_files_view::tree_changed(ui, tree.clone());
    crate::shrink_view::on_tree_changed(tree, app.borrow().labels.clone());
    // Its rows know files by their number in the scan.
    crate::cleanup::refresh(ui);
    crate::trim_memory();
}
