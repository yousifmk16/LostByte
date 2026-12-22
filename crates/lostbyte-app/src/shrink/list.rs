//! The opened group's file list as a [`FileList`]: Explorer-style selection, Space preview and
//! the right-click menu. The tick boxes stay what the plan runs; the menu ticks or unticks the
//! selected files in one go.

use std::path::PathBuf;

use slint::{ComponentHandle, Model};

use super::{FEW_FILES, MAX_FILES, update, with_ctl, with_ui};
use crate::ShrinkState;
use crate::lists::{self, Extra, FileList, Item};
use crate::selection::Selection;

pub struct ShrinkList;

/// Paths and sizes of the rows the opened group shows, top to bottom.
fn rows() -> Vec<(PathBuf, u64)> {
    with_ctl(|c| {
        let limit = if c.show_all { MAX_FILES } else { FEW_FILES };
        c.expanded
            .and_then(|g| c.groups.get(g))
            .map(|g| g.items.iter().take(limit).map(|i| (i.path.clone(), i.size)).collect())
            .unwrap_or_default()
    })
}

/// Ticks (`on`) or unticks the selected files of the opened group.
fn tick(items: &[Item], on: bool) {
    let keys: std::collections::HashSet<u64> = items.iter().map(|i| i.key).collect();
    update(|c| {
        c.start_error.clear();
        if c.running() {
            return;
        }
        if let Some(g) = c.expanded.and_then(|g| c.groups.get_mut(g)) {
            for it in &mut g.items {
                if keys.contains(&lists::path_key(&it.path)) {
                    it.selected = on;
                }
            }
        }
    });
}

impl FileList for ShrinkList {
    fn keys(&self) -> Vec<u64> {
        rows().iter().map(|(p, _)| lists::path_key(p)).collect()
    }

    fn item(&self, row: usize) -> Option<Item> {
        let (path, size) = rows().into_iter().nth(row)?;
        Some(Item { key: lists::path_key(&path), path, size, is_dir: false })
    }

    fn items(&self, indices: &[usize]) -> Vec<Item> {
        let all = rows();
        indices
            .iter()
            .filter_map(|&i| {
                let (path, size) = all.get(i)?;
                Some(Item { key: lists::path_key(path), path: path.clone(), size: *size, is_dir: false })
            })
            .collect()
    }

    fn show(&self, sel: &Selection<u64>) {
        let keys = self.keys();
        with_ui(|ui| {
            let model = ui.global::<ShrinkState>().get_files();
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
        if with_ctl(|c| c.running()) {
            return Vec::new();
        }
        let n = items.len();
        let what = if n == 1 { "this file".to_string() } else { format!("these {n} files") };
        vec![
            Extra { id: "tick", label: "Tick".into(), detail: format!("Shrink {what} with the plan"), danger: false },
            Extra { id: "untick", label: "Untick".into(), detail: format!("Leave {what} out of the plan"), danger: false },
        ]
    }

    fn run_extra(&self, id: &str, items: &[Item]) {
        match id {
            "tick" => tick(items, true),
            "untick" => tick(items, false),
            _ => {}
        }
    }
}

pub fn register() {
    lists::register(lists::SHRINK, std::rc::Rc::new(ShrinkList));
}
