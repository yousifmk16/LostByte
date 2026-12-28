//! The opened group's file list as a [`FileList`]: Explorer-style selection, Space preview and
//! the right-click menu. The tick boxes stay what the plan runs; the menu ticks or unticks the
//! selected files in one go.

use std::path::PathBuf;

use slint::{ComponentHandle, Model};

use super::{own, shown_items, update, with_ctl, with_ui};
use crate::ShrinkState;
use crate::analyze_lists::{recycle_extra, recycle_files};
use crate::lists::{self, Extra, FileList, Item};
use crate::selection::Selection;

pub struct ShrinkList;

/// Extra height of a row with a warning under its name (`FileRow` in ui/shrink.slint).
const WARNING_HEIGHT: f32 = 18.0;

/// Height of every row the opened group shows.
fn heights(h: f32) -> Vec<f32> {
    let mut out = Vec::new();
    with_ui(|ui| {
        let files = ui.global::<ShrinkState>().get_files();
        out = files.iter().map(|f| if f.warning.is_empty() { h } else { h + WARNING_HEIGHT }).collect();
    });
    out
}

/// Top and height of `row` among rows of these heights.
fn span(heights: &[f32], row: usize) -> (f32, f32) {
    (heights.iter().take(row).sum(), heights.get(row).copied().unwrap_or(0.0))
}

/// The row at `y`: -1 above the first, one past the end below the last.
fn at(heights: &[f32], y: f32) -> i64 {
    if y < 0.0 {
        return -1;
    }
    let mut bottom = 0.0;
    heights
        .iter()
        .position(|h| {
            bottom += h;
            y < bottom
        })
        .unwrap_or(heights.len()) as i64
}

/// Paths and sizes of the rows the opened group shows, top to bottom.
fn rows() -> Vec<(PathBuf, u64)> {
    with_ctl(|c| shown_items(c).iter().map(|i| (i.path.clone(), i.size)).collect())
}

/// Ticks (`on`) or unticks the selected files of the opened group.
fn tick(items: &[Item], on: bool) {
    let keys: std::collections::HashSet<u64> = items.iter().map(|i| i.key).collect();
    update(|c| {
        c.start_error.clear();
        if let Some(g) = c.expanded.and_then(|g| c.groups.get_mut(g)) {
            for it in &mut g.items {
                if !it.queued && keys.contains(&lists::path_key(&it.path)) {
                    it.selected = on;
                    it.user_override = Some(on);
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

    fn row_span(&self, row: usize, h: f32) -> (f32, f32) {
        span(&heights(h), row)
    }

    fn row_at(&self, y: f32, h: f32) -> i64 {
        at(&heights(h), y)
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
            with_ctl(|c| own::show(&ui, c));
        });
    }

    fn extras(&self, items: &[Item]) -> Vec<Extra> {
        if items.iter().any(|i| super::is_queued(&i.path)) {
            return Vec::new();
        }
        let n = items.len();
        let what = if n == 1 { "this file".to_string() } else { format!("these {n} files") };
        let mut out = vec![
            Extra { id: "tick", label: "Tick".into(), detail: format!("Shrink {what} with the plan"), danger: false },
            Extra { id: "untick", label: "Untick".into(), detail: format!("Leave {what} out of the plan"), danger: false },
        ];
        out.extend(recycle_extra(items, None));
        out
    }

    fn run_extra(&self, id: &str, items: &[Item]) {
        match id {
            "tick" => tick(items, true),
            "untick" => tick(items, false),
            "recycle" if !items.iter().any(|i| super::is_queued(&i.path)) => recycle_files(&items.iter().map(|i| i.path.clone()).collect::<Vec<_>>()),
            _ => {}
        }
    }

    fn delete_id(&self) -> Option<&'static str> {
        Some("recycle")
    }
}

pub fn register() {
    lists::register(lists::SHRINK, std::rc::Rc::new(ShrinkList));
}

#[cfg(test)]
mod tests {
    use super::{at, span};

    #[test]
    fn rows_with_a_warning_are_taller() {
        let h = [30.0, 48.0, 30.0];
        assert_eq!(span(&h, 2), (78.0, 30.0));
        assert_eq!([-5.0, 0.0, 29.0, 30.0, 77.0, 78.0, 500.0].map(|y| at(&h, y)), [-1, 0, 0, 1, 1, 2, 3]);
    }
}
