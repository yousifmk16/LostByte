//! The size tree flattened into visible rows, and the Slint model that shows them.
//!
//! [`FlatRows`] is plain data: which nodes are visible, at what depth, and which are open.
//! Expanding or collapsing changes one contiguous run of rows, so [`TreeModel`] can tell
//! the `ListView` "rows N..N+k were added/removed" instead of rebuilding everything.
//! Row text is only formatted when the `ListView` asks for a visible row.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lostbyte_core::classify::{Label, Labels, OwnerKind};
use lostbyte_core::format;
use lostbyte_core::tree::{NO_PARENT, NodeId, Tree};
use slint::{Model, ModelNotify, ModelTracker};

use crate::TreeRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowEntry {
    pub id: NodeId,
    pub depth: u16,
    pub expanded: bool,
}

/// What a change did to the row list, for model notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    Inserted { at: usize, count: usize },
    Removed { at: usize, count: usize },
}

#[derive(Debug, Default)]
pub struct FlatRows {
    rows: Vec<RowEntry>,
    /// Lists what Windows marks hidden too.
    show_hidden: bool,
}

impl FlatRows {
    /// The root row, opened, followed by its children.
    pub fn new(tree: &Tree, show_hidden: bool) -> FlatRows {
        let mut f = FlatRows { rows: Vec::new(), show_hidden };
        if tree.is_empty() {
            return f;
        }
        f.rows.push(RowEntry {
            id: tree.root(),
            depth: 0,
            expanded: false,
        });
        f.toggle(tree, 0);
        f
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn get(&self, index: usize) -> Option<RowEntry> {
        self.rows.get(index).copied()
    }

    pub fn index_of(&self, id: NodeId) -> Option<usize> {
        self.rows.iter().position(|r| r.id == id)
    }

    pub fn ids(&self) -> Vec<NodeId> {
        self.rows.iter().map(|r| r.id).collect()
    }

    /// Opens or closes the folder at `index`. Files do nothing.
    /// Closing forgets which folders below were open.
    pub fn toggle(&mut self, tree: &Tree, index: usize) -> Change {
        let Some(row) = self.rows.get(index).copied() else {
            return Change::None;
        };
        if row.expanded {
            let end = self.rows[index + 1..]
                .iter()
                .position(|r| r.depth <= row.depth)
                .map_or(self.rows.len(), |p| index + 1 + p);
            self.rows.drain(index + 1..end);
            self.rows[index].expanded = false;
            Change::Removed {
                at: index + 1,
                count: end - index - 1,
            }
        } else {
            let depth = row.depth + 1;
            let new: Vec<RowEntry> = tree
                .shown_children(row.id, self.show_hidden)
                .map(|id| RowEntry {
                    id,
                    depth,
                    expanded: false,
                })
                .collect();
            if !tree.node(row.id).is_dir || new.is_empty() {
                return Change::None;
            }
            let count = new.len();
            self.rows.splice(index + 1..index + 1, new);
            self.rows[index].expanded = true;
            Change::Inserted {
                at: index + 1,
                count,
            }
        }
    }

    /// What ← (or → with `right`) does on row `index`: whether the row opens or closes, and the
    /// row to go to. As in Explorer, ← closes an open folder and otherwise goes to the folder
    /// the row is in; → opens a closed folder and otherwise goes to its first row.
    pub fn sideways(&self, tree: &Tree, index: usize, right: bool) -> Option<(bool, usize)> {
        let row = self.rows.get(index)?;
        Some(match (right, row.expanded) {
            (false, true) => (true, index),
            (false, false) => (false, self.rows[..index].iter().rposition(|r| r.depth < row.depth).unwrap_or(index)),
            (true, true) => (false, index + 1),
            (true, false) => (tree.shown_children(row.id, self.show_hidden).next().is_some(), index),
        })
    }

    /// The rows of `tree` with the folders in `open` open.
    fn with_open(tree: &Tree, show_hidden: bool, open: &HashSet<NodeId>) -> FlatRows {
        let mut f = FlatRows { rows: Vec::new(), show_hidden };
        if tree.is_empty() {
            return f;
        }
        // Rows still to list, the next one last.
        let mut todo = vec![(tree.root(), 0)];
        while let Some((id, depth)) = todo.pop() {
            let at = todo.len();
            if open.contains(&id) {
                todo.extend(tree.shown_children(id, show_hidden).map(|c| (c, depth + 1)));
                todo[at..].reverse();
            }
            f.rows.push(RowEntry { id, depth, expanded: todo.len() > at });
        }
        f
    }

    /// The row to go to when what is not `alive` leaves: `id` itself if it stays, else the next
    /// one in the same folder, the one before, or the folder.
    fn neighbour(&self, id: NodeId, alive: &dyn Fn(NodeId) -> bool) -> Option<NodeId> {
        let mut at = self.index_of(id)?;
        loop {
            let row = self.rows[at];
            if alive(row.id) {
                return Some(row.id);
            }
            let same = |r: &&RowEntry| r.depth == row.depth && alive(r.id);
            let (before, after) = (&self.rows[..at], &self.rows[at + 1..]);
            let next = after.iter().take_while(|r| r.depth >= row.depth).find(same);
            if let Some(r) = next.or_else(|| before.iter().rev().take_while(|r| r.depth >= row.depth).find(same)) {
                return Some(r.id);
            }
            at = before.iter().rposition(|r| r.depth < row.depth)?;
        }
    }

    /// Opens every folder on the way to `id` so it becomes visible.
    /// Returns the changes made (in order) and the row index of `id`.
    pub fn reveal(&mut self, tree: &Tree, id: NodeId) -> (Vec<Change>, Option<usize>) {
        let mut chain: Vec<NodeId> = tree.ancestors(id).collect();
        chain.reverse(); // root first
        let mut changes = Vec::new();
        let mut from = 0;
        for anc in chain {
            let Some(pos) = self.rows[from..]
                .iter()
                .position(|r| r.id == anc)
                .map(|p| p + from)
            else {
                return (changes, None);
            };
            if !self.rows[pos].expanded {
                changes.push(self.toggle(tree, pos));
            }
            from = pos;
        }
        let found = self.rows[from..]
            .iter()
            .position(|r| r.id == id)
            .map(|p| p + from);
        (changes, found)
    }
}

/// Told the selected row (-1 for none) whenever it changes.
type SelectionListener = Box<dyn Fn(i32)>;

/// Slint model over [`FlatRows`]. Lives on the UI thread.
#[derive(Default)]
pub struct TreeModel {
    tree: RefCell<Option<Arc<Tree>>>,
    /// Main kind per folder (`filetype::folder_kinds`), for the folder dots.
    kinds: RefCell<Rc<Vec<u8>>>,
    labels: RefCell<Arc<Labels>>,
    flat: RefCell<FlatRows>,
    selected: Cell<Option<NodeId>>,
    /// The other rows of a multi-selection (Ctrl+click, Shift+click...).
    marked: RefCell<HashSet<NodeId>>,
    show_hidden: Cell<bool>,
    notify: ModelNotify,
    /// Rows just shown by opening a folder (first row, count): they slide in, `stagger`
    /// steps apart. `fresh_on` holds them hidden until [`TreeModel::settle`].
    fresh: Cell<Option<(usize, usize)>>,
    fresh_on: Cell<bool>,
    /// Told the selected row's index (-1 = none) after every change.
    on_selection: RefCell<Option<SelectionListener>>,
    /// Cached unix timestamp (refreshed every 30s) so scrolling avoids per-row syscalls.
    cached_now: Cell<Option<(Instant, i64)>>,
}

/// At most this many rows of an opened folder slide in; the rest just appear.
const FRESH_ROWS: usize = 24;

impl TreeModel {
    pub fn set_tree(&self, tree: Option<Arc<Tree>>, kinds: Rc<Vec<u8>>, labels: Arc<Labels>) {
        *self.labels.borrow_mut() = labels;
        let show = self.show_hidden.get();
        let flat = tree.as_deref().map(|t| FlatRows::new(t, show)).unwrap_or_default();
        *self.flat.borrow_mut() = flat;
        *self.tree.borrow_mut() = tree;
        *self.kinds.borrow_mut() = kinds;
        self.selected.set(None);
        self.marked.borrow_mut().clear();
        self.fresh.set(None);
        self.fresh_on.set(false);
        self.notify.reset();
        self.report();
    }

    /// Shows `tree` in place of the one it was made from: the same folders stay open. `to`
    /// tells the new id of a node, `None` when it is gone.
    pub fn replace_tree(&self, tree: Arc<Tree>, kinds: Rc<Vec<u8>>, labels: Arc<Labels>, to: &dyn Fn(NodeId) -> Option<NodeId>) {
        let open: HashSet<NodeId> = self.flat.borrow().rows.iter().filter(|r| r.expanded).filter_map(|r| to(r.id)).collect();
        *self.flat.borrow_mut() = FlatRows::with_open(&tree, self.show_hidden.get(), &open);
        *self.tree.borrow_mut() = Some(tree);
        *self.kinds.borrow_mut() = kinds;
        *self.labels.borrow_mut() = labels;
        self.selected.set(self.selected.get().and_then(to));
        let marked = self.marked.borrow().iter().filter_map(|&id| to(id)).collect();
        *self.marked.borrow_mut() = marked;
        self.fresh.set(None);
        self.fresh_on.set(false);
        self.notify.reset();
        self.report();
    }

    /// The row to select when what is not `alive` leaves the tree.
    pub fn neighbour(&self, alive: &dyn Fn(NodeId) -> bool) -> Option<NodeId> {
        self.flat.borrow().neighbour(self.selected.get()?, alive)
    }

    pub fn shows_hidden(&self) -> bool {
        self.show_hidden.get()
    }

    /// Calls `f` with the selected row's index (-1 when none) after every change.
    pub fn set_selection_listener(&self, f: impl Fn(i32) + 'static) {
        *self.on_selection.borrow_mut() = Some(Box::new(f));
        self.report();
    }

    pub fn selected_index(&self) -> Option<usize> {
        let id = self.selected.get()?;
        self.flat.borrow().index_of(id)
    }

    fn report(&self) {
        let index = self.selected_index().map_or(-1, |i| i as i32);
        if let Some(f) = self.on_selection.borrow().as_ref() {
            f(index);
        }
    }

    /// Lets the rows shown by the last opened folder slide in.
    pub fn settle(&self) {
        if !self.fresh_on.replace(false) {
            return;
        }
        if let Some((at, count)) = self.fresh.get() {
            let len = self.flat.borrow().len();
            for i in at..(at + count).min(len) {
                self.notify.row_changed(i);
            }
        }
    }

    /// Shows or leaves out what Windows marks hidden. The rows start over from the root, with
    /// the selection opened again if it is still shown.
    /// The colors of the kinds changed.
    pub fn recolor(&self) {
        for i in 0..self.row_count() {
            self.notify.row_changed(i);
        }
    }

    pub fn set_show_hidden(&self, show: bool) {
        if self.show_hidden.replace(show) == show {
            return;
        }
        let Some(tree) = self.tree.borrow().clone() else {
            return;
        };
        *self.flat.borrow_mut() = FlatRows::new(&tree, show);
        self.fresh.set(None);
        self.notify.reset();
        if let Some(id) = self.selected.get()
            && self.reveal(id).is_none()
        {
            self.selected.set(None);
        }
        self.report();
    }

    pub fn entry(&self, index: usize) -> Option<RowEntry> {
        self.flat.borrow().get(index)
    }

    /// Ids of the rows, top to bottom.
    pub fn ids(&self) -> Vec<NodeId> {
        self.flat.borrow().ids()
    }

    /// Marks the rows of a multi-selection.
    pub fn set_marked(&self, ids: HashSet<NodeId>) {
        let old = self.marked.replace(ids);
        let now = self.marked.borrow();
        let flat = self.flat.borrow();
        for id in old.symmetric_difference(&now) {
            if let Some(i) = flat.index_of(*id) {
                self.notify.row_changed(i);
            }
        }
    }

    /// Opens or closes the row at `index`.
    pub fn toggle(&self, index: usize) {
        let Some(tree) = self.tree.borrow().clone() else {
            return;
        };
        let change = self.flat.borrow_mut().toggle(&tree, index);
        match change {
            Change::Inserted { at, count } => {
                self.fresh.set(Some((at, count.min(FRESH_ROWS))));
                self.fresh_on.set(true);
            }
            _ => {
                self.fresh.set(None);
                self.fresh_on.set(false);
            }
        }
        self.notify.row_changed(index);
        self.apply(change);
        self.report();
    }

    /// ← or → on the row at `index`: opens or closes it when that is what the key does, and
    /// returns the row to go to.
    pub fn sideways(&self, index: usize, right: bool) -> Option<usize> {
        let tree = self.tree.borrow().clone()?;
        let (toggles, to) = self.flat.borrow().sideways(&tree, index, right)?;
        if toggles {
            self.toggle(index);
        }
        Some(to)
    }

    /// Opens the folders down to `id` and returns its row.
    pub fn reveal(&self, id: NodeId) -> Option<usize> {
        let tree = self.tree.borrow().clone()?;
        let (changes, index) = self.flat.borrow_mut().reveal(&tree, id);
        for c in changes {
            // The folder that opened, above its rows, shows an open arrow now.
            let folder = match c {
                Change::Inserted { at, .. } => at.checked_sub(1),
                _ => None,
            };
            self.apply(c);
            if let Some(row) = folder {
                self.notify.row_changed(row);
            }
        }
        self.report();
        index
    }

    pub fn selected(&self) -> Option<NodeId> {
        self.selected.get()
    }

    /// Marks `id` as the selected row (and unmarks the previous one).
    pub fn select(&self, id: Option<NodeId>) {
        if id.is_none_or(|i| !self.marked.borrow().contains(&i)) && !self.marked.borrow().is_empty() {
            self.set_marked(HashSet::new());
        }
        let old = self.selected.replace(id);
        if old == id {
            return;
        }
        let flat = self.flat.borrow();
        for changed in [old, id].into_iter().flatten() {
            if let Some(i) = flat.index_of(changed) {
                self.notify.row_changed(i);
            }
        }
        drop(flat);
        self.report();
    }

    fn apply(&self, change: Change) {
        match change {
            Change::None => {}
            Change::Inserted { at, count } => self.notify.row_added(at, count),
            Change::Removed { at, count } => self.notify.row_removed(at, count),
        }
    }
}

impl Model for TreeModel {
    type Data = TreeRow;

    fn row_count(&self) -> usize {
        self.flat.borrow().len()
    }

    fn row_data(&self, row_index: usize) -> Option<TreeRow> {
        let entry = self.flat.borrow().get(row_index)?;
        let tree = self.tree.borrow();
        let tree = tree.as_ref()?;
        let kinds = self.kinds.borrow();
        let labels = self.labels.borrow();
        let selected = self.selected.get() == Some(entry.id) || self.marked.borrow().contains(&entry.id);
        let now = self.now_secs_cached();
        let mut row = make_row_at(tree, &kinds, entry, selected, self.show_hidden.get(), now);
        let (tag, kind) = row_tag(tree, &labels, entry.id);
        row.tag = tag.into();
        row.tag_kind = kind;
        if let Some((at, count)) = self.fresh.get()
            && (at..at + count).contains(&row_index)
        {
            row.fresh = self.fresh_on.get();
            row.stagger = (row_index - at) as i32;
        }
        Some(row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

impl TreeModel {
    fn now_secs_cached(&self) -> i64 {
        let now = Instant::now();
        if let Some((at, secs)) = self.cached_now.get()
            && now.duration_since(at) < Duration::from_secs(30)
        {
            return secs;
        }
        let secs = now_secs();
        self.cached_now.set(Some((now, secs)));
        secs
    }
}

/// Seconds since the Unix epoch now.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Swatch color, the same as the treemap's: the file's type color, or for a folder the
/// color of what fills it.
fn swatch(tree: &Tree, kinds: &[u8], id: NodeId) -> slint::Color {
    let node = tree.node(id);
    let [r, g, b] = if node.is_dir {
        crate::filetype::folder_rgb(tree, kinds, id)
    } else {
        crate::filetype::file_rgb(tree.name(id).as_ref())
    };
    slint::Color::from_rgb_u8(r, g, b)
}

/// Short "modified" text: "today", "yesterday", "5 days ago", else "Nov 2026". Empty if unknown.
pub fn modified_text(modified: i64, now: i64) -> String {
    modified_text_in(modified, now, crate::clock::zone)
}

fn modified_text_in(modified: i64, now: i64, zone: impl Fn(i64) -> i64 + Copy) -> String {
    if modified <= 0 {
        return String::new();
    }
    match crate::clock::days_ago(modified, now, zone) {
        i64::MIN..=0 => "today".into(),
        1 => "yesterday".into(),
        days @ 2..=6 => format!("{days} days ago"),
        _ => crate::clock::month_text(modified, zone),
    }
}

/// The Deep scan tag of a row and its label number (0 = none). Shown where the label starts
/// (it differs from the parent's, or a named program starts here), not on every row inside.
pub fn row_tag(tree: &Tree, labels: &Labels, id: NodeId) -> (&'static str, i32) {
    if !labels.fits(tree) {
        return ("", 0);
    }
    let label = labels.label(tree, id);
    if label == Label::Unknown {
        return ("", 0);
    }
    let parent = tree.node(id).parent;
    let starts = parent == NO_PARENT || labels.label(tree, parent) != label || labels.anchors().contains_key(&id);
    if !starts {
        return ("", 0);
    }
    let tag = match labels.anchors().get(&id).map(|&o| labels.owners[o as usize].kind) {
        Some(OwnerKind::Game) => "Game",
        _ => label.tag(),
    };
    (tag, label as i32)
}

/// Formats one row for display.
#[cfg(test)]
pub fn make_row(tree: &Tree, kinds: &[u8], entry: RowEntry, selected: bool, show_hidden: bool) -> TreeRow {
    make_row_at(tree, kinds, entry, selected, show_hidden, now_secs())
}

fn make_row_at(tree: &Tree, kinds: &[u8], entry: RowEntry, selected: bool, show_hidden: bool, now: i64) -> TreeRow {
    let node = tree.node(entry.id);
    let parent_size = if node.parent == NO_PARENT {
        node.size
    } else {
        tree.node(node.parent).size
    };
    let percent = if parent_size == 0 {
        0.0
    } else {
        node.size as f64 / parent_size as f64
    } as f32;
    TreeRow {
        depth: entry.depth as i32,
        name: tree.name(entry.id).as_ref().into(),
        size: format::bytes(node.size).into(),
        percent,
        percent_text: format!("{:.1}%", percent * 100.0).into(),
        files: if node.is_dir {
            format::count(u64::from(node.files)).into()
        } else {
            Default::default()
        },
        modified: modified_text(node.modified, now).into(),
        swatch: swatch(tree, kinds, entry.id),
        is_dir: node.is_dir,
        expandable: node.is_dir && tree.shown_children(entry.id, show_hidden).next().is_some(),
        expanded: entry.expanded,
        selected,
        tag: Default::default(),
        tag_kind: 0,
        fresh: false,
        stagger: 0,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn modified_text_is_short() {
        let day = 86_400;
        let now = 1_797_600_000; // 2026-12-18
        assert_eq!(modified_text(0, now), "");
        assert_eq!(modified_text(now - 60, now), "today");
        assert_eq!(modified_text(now - day, now), "yesterday");
        assert_eq!(modified_text(now - 3 * day, now), "3 days ago");
        assert_eq!(modified_text(now - 40 * day, now), "Nov 2026");
        assert_eq!(modified_text(951_782_400, now), "Feb 2000"); // 2000-02-29
    }

    /// Days and months end at midnight where the person is, not in London.
    #[test]
    fn modified_text_goes_by_the_local_day() {
        let three_ahead = |_| 3 * 3600;
        let five_behind = |_| -5 * 3600;
        let one_at_night = 1_797_544_800; // 2026-12-17 22:00 UTC, 01:00 on the 18th three hours ahead
        assert_eq!(modified_text_in(one_at_night - 2 * 3600, one_at_night, three_ahead), "yesterday");
        assert_eq!(modified_text_in(one_at_night - 1800, one_at_night, three_ahead), "today");
        assert_eq!(modified_text_in(one_at_night + 1800, one_at_night + 3 * 3600, three_ahead), "today");
        assert_eq!(modified_text_in(one_at_night, one_at_night + 3 * 3600, five_behind), "today");
        let new_month = 1_793_484_000; // 2026-10-31 22:00 UTC
        assert_eq!(modified_text_in(new_month, one_at_night, three_ahead), "Nov 2026");
        assert_eq!(modified_text_in(new_month, one_at_night, five_behind), "Oct 2026");
    }

    use lostbyte_core::tree::RawEntry;

    /// A file or folder as a scanner reports it, never modified.
    pub(crate) fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool, hidden: bool) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden, modified: 0 }
    }

    /// root(0) { big(2) { b.mp4(4), c.jpg(5), deep(7) { d.txt(8) } }, top.bin(6), small(1) { a.txt(3) } }
    pub(crate) fn sample() -> Tree {
        let e = |name: &str, parent, size, is_dir| entry(name, parent, size, is_dir, false);
        Tree::build(
            vec![
                e("root", NO_PARENT, 0, true),
                e("small", 0, 0, true),
                e("big", 0, 0, true),
                e("a.txt", 1, 10, false),
                e("b.mp4", 2, 500, false),
                e("c.jpg", 2, 100, false),
                e("top.bin", 0, 50, false),
                e("deep", 2, 0, true),
                e("d.txt", 7, 5, false),
            ],
            0,
        )
    }

    fn names(f: &FlatRows, t: &Tree) -> Vec<String> {
        f.rows
            .iter()
            .map(|r| format!("{}{}", " ".repeat(r.depth as usize), t.name(r.id)))
            .collect()
    }

    #[test]
    fn left_and_right_go_in_and_out_of_folders() {
        let t = sample();
        let m = TreeModel::default();
        m.set_tree(Some(Arc::new(t)), Rc::default(), Arc::default());
        let open = |i: usize| m.entry(i).unwrap().expanded;
        // root, big, top.bin, small
        assert_eq!(m.sideways(1, true), Some(1), "opens the folder and stays on it");
        assert!(open(1) && m.row_count() == 7);
        assert_eq!(m.sideways(1, true), Some(2), "on an open folder: its first row");
        assert_eq!(m.sideways(2, true), Some(2), "nothing to open on a file");
        // big, b.mp4, c.jpg, deep
        assert_eq!(m.sideways(4, false), Some(1), "from a closed folder to the one it is in");
        assert!(open(1), "going to a folder leaves it open");
        assert_eq!(m.sideways(1, false), Some(1), "closes the open folder");
        assert!(!open(1) && m.row_count() == 4);
        assert_eq!(m.sideways(1, false), Some(0));
        assert_eq!(m.sideways(0, false), Some(0));
        assert!(m.row_count() == 1, "the top closes too");
        assert_eq!(m.sideways(0, false), Some(0), "nothing above the top");
        assert_eq!(m.sideways(9, false), None);
    }

    #[test]
    fn starts_with_root_open() {
        let t = sample();
        let f = FlatRows::new(&t, true);
        assert_eq!(names(&f, &t), ["root", " big", " top.bin", " small"]);
        assert!(f.get(0).unwrap().expanded);
    }

    #[test]
    fn toggle_inserts_and_removes_runs() {
        let t = sample();
        let mut f = FlatRows::new(&t, true);
        assert_eq!(f.toggle(&t, 1), Change::Inserted { at: 2, count: 3 });
        assert_eq!(
            names(&f, &t),
            [
                "root", " big", "  b.mp4", "  c.jpg", "  deep", " top.bin", " small"
            ]
        );
        assert_eq!(f.toggle(&t, 4), Change::Inserted { at: 5, count: 1 });
        assert_eq!(f.len(), 8);
        // A file does nothing.
        assert_eq!(f.toggle(&t, 2), Change::None);
        // Closing "big" removes its children and grandchildren in one run.
        assert_eq!(f.toggle(&t, 1), Change::Removed { at: 2, count: 4 });
        assert_eq!(names(&f, &t), ["root", " big", " top.bin", " small"]);
        // Closing the root leaves only the root.
        assert_eq!(f.toggle(&t, 0), Change::Removed { at: 1, count: 3 });
        assert_eq!(f.len(), 1);
        assert_eq!(f.toggle(&t, 5), Change::None);
    }

    #[test]
    fn hidden_items_stay_out_until_shown() {
        let e = entry;
        let t = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),
                e("pagefile.sys", 0, 900, false, true),
                e("Users", 0, 0, true, false),
                e("System Volume Information", 0, 0, true, true),
                e("notes.txt", 2, 10, false, false),
                e("restore", 3, 50, false, false),
                e("$Recycle.Bin", 2, 0, true, true),
                e("old.zip", 6, 70, false, false),
            ],
            0,
        );
        let mut f = FlatRows::new(&t, false);
        assert_eq!(names(&f, &t), ["C:\\", " Users"]);
        let users = make_row(&t, &[], f.get(1).unwrap(), false, false);
        assert!(users.expandable);
        f.toggle(&t, 1);
        assert_eq!(names(&f, &t), ["C:\\", " Users", "  notes.txt"]);
        let f = FlatRows::new(&t, true);
        assert_eq!(names(&f, &t), ["C:\\", " pagefile.sys", " Users", " System Volume Information"]);
        assert_eq!(t.node(0).size, 1030);
        assert_eq!(t.hidden_total(), (3, 1020));
    }

    #[test]
    fn reveal_opens_the_path() {
        let t = sample();
        let mut f = FlatRows::new(&t, true);
        let d_txt = (0..t.len() as NodeId).find(|&i| t.name(i) == "d.txt").unwrap();
        let top_bin = (0..t.len() as NodeId).find(|&i| t.name(i) == "top.bin").unwrap();
        let (changes, idx) = f.reveal(&t, d_txt); // d.txt under big/deep
        assert_eq!(changes.len(), 2);
        assert_eq!(idx, Some(5));
        assert_eq!(t.name(f.get(5).unwrap().id), "d.txt");
        // Already visible: no changes.
        let (changes, idx) = f.reveal(&t, top_bin);
        assert!(changes.is_empty());
        assert_eq!(
            t.name(f.get(idx.unwrap()).unwrap().id),
            "top.bin"
        );
    }

    #[test]
    fn folders_opened_on_the_way_are_shown_open() {
        let model = Rc::new(TreeModel::default());
        model.set_tree(Some(Arc::new(sample())), Rc::default(), Arc::default());
        // Only hears of what the model tells the list.
        let open = slint::FilterModel::new(model.clone(), |r: &TreeRow| r.expanded);
        assert_eq!(open.row_count(), 1, "the root");
        model.reveal(8);
        assert_eq!(open.row_count(), 3);
    }

    #[test]
    fn rows_format() {
        let t = sample();
        let f = FlatRows::new(&t, true);
        let r = make_row(&t, &[], f.get(1).unwrap(), true, true);
        assert_eq!(r.name.as_str(), "big");
        assert_eq!(r.depth, 1);
        assert!(r.is_dir && r.expandable && !r.expanded && r.selected);
        assert_eq!(r.files.as_str(), "3");
        assert_eq!(r.percent_text.as_str(), "91.0%"); // 605 of 665
        let root = make_row(&t, &[], f.get(0).unwrap(), false, true);
        assert_eq!(root.percent_text.as_str(), "100.0%");
        let file = make_row(&t, &[], f.get(2).unwrap(), false, true);
        assert_eq!(file.files.as_str(), "");
        assert!(!file.expandable);
    }

    #[test]
    fn model_counts_follow_toggles() {
        let model = TreeModel::default();
        model.set_tree(Some(Arc::new(sample())), Rc::default(), Arc::default());
        assert_eq!(model.row_count(), 4);
        model.toggle(1);
        assert_eq!(model.row_count(), 7);
        assert_eq!(model.reveal(8), Some(5));
        assert_eq!(model.row_count(), 8);
        model.select(Some(8));
        assert!(model.row_data(5).unwrap().selected);
        model.set_tree(None, Rc::default(), Arc::default());
        assert_eq!(model.row_count(), 0);
    }
}
