//! Explorer-style selection for any list: click, Ctrl+click, Shift+click, Ctrl+A, Shift+arrows,
//! drag across rows. Items are kept by key (node id, path hash), so the selection survives a
//! refresh that reorders or drops rows. The list's current order is passed in on every call.

use std::collections::HashSet;
use std::hash::Hash;

#[derive(Debug, Clone)]
pub struct Selection<K> {
    set: HashSet<K>,
    anchor: Option<K>,
    focus: Option<K>,
}

impl<K> Default for Selection<K> {
    fn default() -> Self {
        Selection { set: HashSet::new(), anchor: None, focus: None }
    }
}

impl<K: Eq + Hash + Clone> Selection<K> {
    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn contains(&self, k: &K) -> bool {
        self.set.contains(k)
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.set.iter()
    }

    pub fn focus(&self) -> Option<&K> {
        self.focus.as_ref()
    }

    /// Row of the focused item in `order`.
    pub fn focus_index(&self, order: &[K]) -> Option<usize> {
        let f = self.focus.as_ref()?;
        order.iter().position(|k| k == f)
    }

    /// Selected rows of `order`, top to bottom.
    pub fn indices(&self, order: &[K]) -> Vec<usize> {
        order.iter().enumerate().filter(|(_, k)| self.set.contains(k)).map(|(i, _)| i).collect()
    }

    /// Plain click: only this row.
    pub fn click(&mut self, order: &[K], i: usize) {
        let Some(k) = order.get(i) else { return };
        self.set.clear();
        self.set.insert(k.clone());
        self.anchor = Some(k.clone());
        self.focus = Some(k.clone());
    }

    /// Ctrl+click: adds or removes this row; it becomes the anchor for a following Shift+click.
    pub fn toggle(&mut self, order: &[K], i: usize) {
        let Some(k) = order.get(i) else { return };
        if !self.set.remove(k) {
            self.set.insert(k.clone());
        }
        self.anchor = Some(k.clone());
        self.focus = Some(k.clone());
    }

    /// Shift+click: everything from the anchor to this row. With `add` (Ctrl+Shift) the range
    /// is added to what is already selected.
    pub fn range(&mut self, order: &[K], i: usize, add: bool) {
        let Some(k) = order.get(i).cloned() else { return };
        let from = self.anchor.as_ref().and_then(|a| order.iter().position(|x| x == a)).unwrap_or(i);
        if !add {
            self.set.clear();
        }
        let (a, b) = if from <= i { (from, i) } else { (i, from) };
        self.set.extend(order[a..=b].iter().cloned());
        if self.anchor.is_none() {
            self.anchor = Some(k.clone());
        }
        self.focus = Some(k);
    }

    /// Drag from row `from` to row `to` (either can be past the ends; they are clamped).
    pub fn drag(&mut self, order: &[K], from: i64, to: i64) {
        if order.is_empty() {
            return;
        }
        let last = order.len() as i64 - 1;
        let (from, to) = (from.clamp(0, last) as usize, to.clamp(0, last) as usize);
        self.anchor = Some(order[from].clone());
        self.range(order, to, false);
    }

    pub fn select_all(&mut self, order: &[K]) {
        self.set = order.iter().cloned().collect();
        if self.focus.as_ref().is_none_or(|f| !self.set.contains(f)) {
            self.focus = order.first().cloned();
        }
        if self.anchor.as_ref().is_none_or(|a| !self.set.contains(a)) {
            self.anchor = order.first().cloned();
        }
    }

    pub fn clear(&mut self) {
        self.set.clear();
        self.anchor = None;
        self.focus = None;
    }

    /// Arrow keys: moves the focus `delta` rows. With `extend` (Shift) the selection runs from
    /// the anchor to the new row; without it only the new row is selected. Returns the new row.
    pub fn step(&mut self, order: &[K], delta: i64, extend: bool) -> Option<usize> {
        if order.is_empty() {
            return None;
        }
        let last = order.len() as i64 - 1;
        let at = match self.focus_index(order) {
            Some(i) => (i as i64 + delta).clamp(0, last),
            None if delta < 0 => last,
            None => 0,
        } as usize;
        if extend {
            self.range(order, at, false);
        } else {
            self.click(order, at);
        }
        Some(at)
    }

    /// After the items got new keys: `to` tells the new key of one that is still there. The
    /// focus goes to the first item still selected when its own is gone.
    pub fn rekey(&mut self, order: &[K], to: impl Fn(&K) -> Option<K>) {
        self.set = self.set.iter().filter_map(&to).collect();
        self.anchor = self.anchor.as_ref().and_then(&to);
        self.focus = self.focus.as_ref().and_then(&to);
        self.retain(order);
        let first = order.iter().find(|k| self.set.contains(k));
        self.focus = self.focus.take().or_else(|| first.cloned());
        self.anchor = self.anchor.take().or_else(|| self.focus.clone());
    }

    /// After the list changed: forgets keys that are gone.
    pub fn retain(&mut self, order: &[K]) {
        let now: HashSet<&K> = order.iter().collect();
        self.set.retain(|k| now.contains(k));
        if self.focus.as_ref().is_some_and(|f| !now.contains(f)) {
            self.focus = None;
        }
        if self.anchor.as_ref().is_some_and(|a| !now.contains(a)) {
            self.anchor = self.focus.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order() -> Vec<u32> {
        (10..20).collect()
    }

    fn picked(s: &Selection<u32>) -> Vec<usize> {
        s.indices(&order())
    }

    #[test]
    fn click_selects_one_and_ctrl_click_toggles() {
        let o = order();
        let mut s = Selection::default();
        s.click(&o, 2);
        assert_eq!(picked(&s), vec![2]);
        s.toggle(&o, 5);
        s.toggle(&o, 7);
        assert_eq!(picked(&s), vec![2, 5, 7]);
        s.toggle(&o, 5);
        assert_eq!(picked(&s), vec![2, 7]);
        s.click(&o, 9);
        assert_eq!(picked(&s), vec![9]);
        s.click(&o, 99);
        assert_eq!(picked(&s), vec![9], "a click past the end changes nothing");
    }

    #[test]
    fn shift_click_runs_from_the_anchor_both_ways() {
        let o = order();
        let mut s = Selection::default();
        s.click(&o, 4);
        s.range(&o, 7, false);
        assert_eq!(picked(&s), vec![4, 5, 6, 7]);
        s.range(&o, 1, false);
        assert_eq!(picked(&s), vec![1, 2, 3, 4], "the anchor stays at the first click");
        s.toggle(&o, 8);
        s.range(&o, 9, true);
        assert_eq!(picked(&s), vec![1, 2, 3, 4, 8, 9], "Ctrl+Shift adds a range from the new anchor");
        let mut fresh = Selection::default();
        fresh.range(&o, 3, false);
        assert_eq!(fresh.indices(&o), vec![3], "no anchor yet: just that row");
    }

    #[test]
    fn select_all_and_clear() {
        let o = order();
        let mut s = Selection::default();
        s.select_all(&o);
        assert_eq!(s.len(), 10);
        assert_eq!(s.focus_index(&o), Some(0));
        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.focus(), None);
    }

    #[test]
    fn arrows_move_and_shift_arrows_extend() {
        let o = order();
        let mut s = Selection::default();
        assert_eq!(s.step(&o, 1, false), Some(0), "first press starts at the top");
        assert_eq!(s.step(&o, 1, true), Some(1));
        assert_eq!(s.step(&o, 1, true), Some(2));
        assert_eq!(picked(&s), vec![0, 1, 2]);
        assert_eq!(s.step(&o, -1, true), Some(1));
        assert_eq!(picked(&s), vec![0, 1]);
        assert_eq!(s.step(&o, 50, false), Some(9));
        assert_eq!(picked(&s), vec![9]);
        assert_eq!(s.step(&[], 1, false), None);
        let mut up = Selection::default();
        assert_eq!(up.step(&o, -1, false), Some(9), "Up with nothing selected starts at the bottom");
    }

    #[test]
    fn drag_selects_the_rows_passed_over_and_clamps() {
        let o = order();
        let mut s = Selection::default();
        s.drag(&o, 3, 6);
        assert_eq!(picked(&s), vec![3, 4, 5, 6]);
        s.drag(&o, 3, -4);
        assert_eq!(picked(&s), vec![0, 1, 2, 3]);
        s.drag(&o, 8, 40);
        assert_eq!(picked(&s), vec![8, 9]);
    }

    /// Every row of up to five clicks, Ctrl+clicks, Shift+clicks and Ctrl+Shift+clicks on four
    /// rows selects what Explorer's rules say, as what is selected may be deleted next.
    #[test]
    fn every_short_row_of_clicks() {
        let o: Vec<u32> = (10..14).collect();
        const KINDS: usize = 4;
        let ways = o.len() * KINDS;
        for clicks in 1..=5u32 {
            for code in 0..ways.pow(clicks) {
                let mut s = Selection::default();
                let (mut want, mut anchor) = ([false; 4], None);
                for i in 0..clicks {
                    let act = code / ways.pow(i) % ways;
                    let (row, kind) = (act % o.len(), act / o.len());
                    let from = anchor.unwrap_or(row);
                    let between = |r: usize| (from.min(row)..=from.max(row)).contains(&r);
                    match kind {
                        0 => s.click(&o, row),
                        1 => s.toggle(&o, row),
                        2 => s.range(&o, row, false),
                        _ => s.range(&o, row, true),
                    }
                    for (r, w) in want.iter_mut().enumerate() {
                        *w = match kind {
                            0 => r == row,
                            1 => *w != (r == row),
                            2 => between(r),
                            _ => *w || between(r),
                        };
                    }
                    anchor = Some(if kind < 2 { row } else { from });
                }
                let wanted: Vec<usize> = (0..o.len()).filter(|&r| want[r]).collect();
                assert_eq!(s.indices(&o), wanted, "{clicks} clicks, number {code}");
                assert_eq!(s.len(), wanted.len());
            }
        }
    }

    #[test]
    fn survives_a_refresh_by_key() {
        let o = order();
        let mut s = Selection::default();
        s.click(&o, 2);
        s.toggle(&o, 6);
        s.toggle(&o, 8);
        // The list is sorted the other way and key 16 (row 6) is gone.
        let new: Vec<u32> = o.iter().rev().copied().filter(|&k| k != 16).collect();
        s.retain(&new);
        assert_eq!(s.len(), 2);
        assert!(s.contains(&12) && s.contains(&18));
        assert_eq!(s.indices(&new), vec![1, 6]);
        assert_eq!(s.focus_index(&new), Some(1), "focus followed key 18 to its new row");
        s.retain(&[]);
        assert!(s.is_empty() && s.focus().is_none());
    }
}
