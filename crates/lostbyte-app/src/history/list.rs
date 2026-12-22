//! The change list as a [`FileList`]: selection, Space preview of the shrunk file, and Undo
//! for every selected change at once from the right-click menu.

use std::path::PathBuf;

use lostbyte_shrink::journal::SwapId;
use slint::{ComponentHandle, Model};

use super::model::{self, Row};
use super::{undo_many, with_ctl, with_ui};
use crate::HistoryState;
use crate::lists::{self, Extra, FileList, Item};
use crate::selection::Selection;

pub struct HistoryList;

/// The file a row is about; a temporary-files row names a folder.
pub fn path_of(r: &Row) -> (PathBuf, bool) {
    if r.id == 0 {
        (PathBuf::from(&r.folder), true)
    } else {
        (PathBuf::from(&r.folder).join(&r.name), false)
    }
}

pub fn key_of(r: &Row) -> u64 {
    let (p, _) = path_of(r);
    lists::path_key(&p) ^ r.id.rotate_left(32)
}

fn shown() -> Vec<Row> {
    with_ctl(|c| model::filtered(&c.rows, c.filter, &c.query))
}

fn item_of(r: &Row) -> Item {
    let (path, is_dir) = path_of(r);
    Item { key: key_of(r), path, size: r.size_after, is_dir }
}

impl FileList for HistoryList {
    fn keys(&self) -> Vec<u64> {
        shown().iter().map(key_of).collect()
    }

    fn item(&self, row: usize) -> Option<Item> {
        let r = shown().into_iter().nth(row)?;
        Some(item_of(&r))
    }

    fn items(&self, rows: &[usize]) -> Vec<Item> {
        let all = shown();
        rows.iter().filter_map(|&i| all.get(i).map(item_of)).collect()
    }

    fn show(&self, sel: &Selection<u64>) {
        let keys = self.keys();
        with_ui(|ui| {
            let model = ui.global::<HistoryState>().get_rows();
            for (i, k) in keys.iter().enumerate() {
                if let Some(mut row) = model.row_data(i) {
                    let on = sel.contains(k);
                    if row.selected != on {
                        row.selected = on;
                        model.set_row_data(i, row);
                    }
                }
            }
        });
    }

    fn extras(&self, items: &[Item]) -> Vec<Extra> {
        let ids = undoable(items);
        if ids.is_empty() || with_ctl(|c| c.busy) {
            return Vec::new();
        }
        let n = ids.len();
        vec![Extra {
            id: "undo",
            label: if n == 1 { "Undo".into() } else { format!("Undo {n} changes") },
            detail: "Put the originals back".into(),
            danger: false,
        }]
    }

    fn run_extra(&self, id: &str, items: &[Item]) {
        if id == "undo" {
            undo_many(undoable(items));
        }
    }
}

/// Swap ids of the selected rows that can still be undone.
fn undoable(items: &[Item]) -> Vec<SwapId> {
    let keys: std::collections::HashSet<u64> = items.iter().map(|i| i.key).collect();
    shown()
        .iter()
        .filter(|r| r.can_undo && keys.contains(&key_of(r)))
        .map(|r| r.id)
        .collect()
}

pub fn register() {
    lists::register(lists::HISTORY, std::rc::Rc::new(HistoryList));
}
