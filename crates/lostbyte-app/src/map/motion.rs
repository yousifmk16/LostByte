//! The map in motion. Every frame is a list of blocks painted at full size, so a zoom, a block
//! that moves and a color that changes all cost the same as the map at rest.

use std::collections::HashMap;

use lostbyte_core::treemap::{Nested, Rect};

use super::{Coat, Drawn};

/// A block as it is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shown {
    /// The same for the same item in two pictures, also when they come from different scans.
    /// 0 for the ground behind a folder that opens.
    pub key: u64,
    pub rect: Rect,
    /// An opened folder, which has others on top of it.
    pub frame: bool,
    pub coat: Coat,
}

/// The way from one picture to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Way {
    /// Every block goes to its new place and color.
    Glide,
    /// Into what was at this place in the old picture.
    In(Rect),
    /// Out to the picture in which the old one has this place.
    Out(Rect),
}

pub struct Motion {
    old: Vec<Shown>,
    new: Vec<Shown>,
    /// Where each of `new` starts, for [`Way::Glide`].
    start: Vec<(Rect, Coat)>,
    way: Way,
    full: Rect,
    ground: Coat,
    /// There was no picture before: the blocks come one after the other.
    fresh: bool,
}

/// How much of the time passes until the last block of a first picture starts to grow.
const FRESH_SPREAD: f32 = 0.6;

pub fn shown(d: &Drawn) -> Vec<Shown> {
    let each = d.blocks.iter().zip(&d.coats).zip(&d.keys);
    each.map(|((b, &coat), &key)| Shown { key, rect: b.rect, frame: b.head.is_some(), coat }).collect()
}

/// The space of a scan that was not read yet: the whole map, under everything else.
pub fn unread(size: (u32, u32), look: &super::Look) -> Shown {
    let rect = Rect { x: 0.0, y: 0.0, w: size.0 as f32, h: size.1 as f32 };
    Shown { key: hash(2, b"unread"), rect, frame: true, coat: Coat::plain(look.shells[0]) }
}

/// The key of every block: its name and the keys of the folders around it. `top` stands for the
/// folder on show, and `name` gives the name of a block's item.
pub fn keys(blocks: &[Nested], top: &str, name: impl Fn(&Nested) -> u64) -> Vec<u64> {
    let mut around: Vec<u64> = vec![hash(1, top.as_bytes())];
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        around.truncate(usize::from(b.depth) + 1);
        let up = around.last().copied().unwrap_or(1);
        let key = hash(up ^ u64::from(b.rest > 0), &name(b).to_le_bytes()).max(1);
        around.push(key);
        out.push(key);
    }
    out
}

/// FNV-1a.
pub fn hash(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed ^ 0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn between(a: &Rect, b: &Rect, t: f32) -> Rect {
    Rect { x: mix(a.x, b.x, t), y: mix(a.y, b.y, t), w: mix(a.w, b.w, t), h: mix(a.h, b.h, t) }
}

/// Where `r` goes when `from` becomes `to`.
fn carried(r: &Rect, from: &Rect, to: &Rect) -> Rect {
    let (sx, sy) = (to.w / from.w.max(0.01), to.h / from.h.max(0.01));
    Rect { x: to.x + (r.x - from.x) * sx, y: to.y + (r.y - from.y) * sy, w: r.w * sx, h: r.h * sy }
}

fn middle(r: &Rect) -> Rect {
    Rect { x: r.x + r.w / 2.0, y: r.y + r.h / 2.0, w: 0.0, h: 0.0 }
}

impl Coat {
    fn towards(&self, to: &Coat, t: f32) -> Coat {
        let c = |i: usize| mix(f32::from(self.color[i]), f32::from(to.color[i]), t).round() as u8;
        Coat { color: [c(0), c(1), c(2)], lit: mix(self.lit, to.lit, t), corner: mix(self.corner, to.corner, t) }
    }
}

impl Motion {
    pub fn new(old: Vec<Shown>, new: Vec<Shown>, way: Way, full: Rect, ground: Coat) -> Motion {
        let fresh = old.is_empty();
        let (old, start) = if way == Way::Glide { starts(old, &new) } else { (old, Vec::new()) };
        Motion { old, new, start, way, full, ground, fresh }
    }

    /// Whether any block changes its place, so that names cannot stay where they are.
    pub fn moves(&self) -> bool {
        self.way != Way::Glide || !self.old.is_empty() || self.start.iter().zip(&self.new).any(|(s, n)| s.0 != n.rect)
    }

    /// Where the blocks of the new picture begin in [`Motion::at`] `t` of a [`Way::Glide`].
    pub fn first(&self, t: f32) -> usize {
        if t >= 1.0 { 0 } else { self.old.len() }
    }

    /// Whether anything changes at all.
    pub fn is_still(&self) -> bool {
        !self.moves() && self.start.iter().zip(&self.new).all(|(s, n)| s.1 == n.coat)
    }

    /// What to paint at `t`, from 0 to 1.
    pub fn at(&self, t: f32) -> Vec<Shown> {
        if t >= 1.0 {
            return self.new.clone();
        }
        let mut out = Vec::with_capacity(self.old.len() + self.new.len() + 1);
        let put = |out: &mut Vec<Shown>, all: &[Shown], from: &Rect, to: &Rect| {
            out.extend(all.iter().map(|s| Shown { rect: carried(&s.rect, from, to), ..*s }).filter(|s| self.meets(&s.rect)));
        };
        let hole = |rect| Shown { key: 0, rect, frame: true, coat: self.ground };
        match self.way {
            Way::Glide => {
                out.extend(self.old.iter().map(|s| Shown { rect: between(&s.rect, &middle(&s.rect), t), ..*s }));
                let late = if self.fresh { FRESH_SPREAD / self.new.len().max(1) as f32 } else { 0.0 };
                out.extend(self.new.iter().zip(&self.start).enumerate().map(|(i, (s, (r, c)))| {
                    let wait = i as f32 * late;
                    let t = ((t - wait) / (1.0 - wait)).max(0.0);
                    Shown { rect: between(r, &s.rect, t), coat: c.towards(&s.coat, t), ..*s }
                }));
            }
            Way::In(place) => {
                let now = between(&place, &self.full, t);
                put(&mut out, &self.old, &place, &now);
                out.push(hole(now));
                put(&mut out, &self.new, &self.full, &now);
            }
            Way::Out(place) => {
                let now = between(&self.full, &place, t);
                put(&mut out, &self.new, &place, &now);
                out.push(hole(now));
                put(&mut out, &self.old, &self.full, &now);
            }
        }
        out
    }

    fn meets(&self, r: &Rect) -> bool {
        r.x < self.full.w && r.y < self.full.h && r.x + r.w > 0.0 && r.y + r.h > 0.0
    }
}

/// Where each new block starts, and the old blocks that have no place in the new picture. A new
/// block without an old one starts where it would lie in the old folder around it, or grows from
/// its own middle.
fn starts(old: Vec<Shown>, new: &[Shown]) -> (Vec<Shown>, Vec<(Rect, Coat)>) {
    let was: HashMap<u64, &Shown> = old.iter().filter(|s| s.key != 0).map(|s| (s.key, s)).collect();
    // The opened folders around the block at hand: where each starts and ends.
    let mut around: Vec<(Rect, Rect)> = Vec::new();
    let mut out = Vec::with_capacity(new.len());
    for s in new {
        let (x, y) = (s.rect.x + s.rect.w / 2.0, s.rect.y + s.rect.h / 2.0);
        while around.last().is_some_and(|(_, to)| !to.contains(x, y)) {
            around.pop();
        }
        let start = match (was.get(&s.key), around.last()) {
            (Some(o), _) => (o.rect, o.coat),
            (None, Some((from, to))) => (carried(&s.rect, to, from), s.coat),
            (None, None) => (middle(&s.rect), s.coat),
        };
        if s.frame {
            around.push((start.0, s.rect));
        }
        out.push(start);
    }
    let now: std::collections::HashSet<u64> = new.iter().map(|s| s.key).collect();
    let gone = old.iter().filter(|s| s.key != 0 && !now.contains(&s.key)).copied().collect();
    (gone, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Rect = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 600.0 };

    /// Just before the end an eased time is already 1: this once crashed when many blocks left.
    #[test]
    fn the_new_blocks_are_found_at_every_moment() {
        let coat = Coat { color: [1; 3], lit: 0.0, corner: 0.0 };
        let block = |key| Shown { key, rect: Rect { x: key as f32, y: 0.0, w: 1.0, h: 1.0 }, frame: false, coat };
        let m = Motion::new((1..50).map(block).collect(), vec![block(7), block(90)], Way::Glide, FULL, coat);
        for t in [0.0f32, 0.5, 0.97, 0.99, 0.999, 1.0] {
            let eased = 1.0 - (1.0 - t).powi(4);
            let keys: Vec<u64> = m.at(eased)[m.first(eased)..].iter().map(|s| s.key).collect();
            assert_eq!(keys, [7, 90], "at {t}");
        }
    }

    fn coat(c: u8) -> Coat {
        Coat { color: [c; 3], lit: 0.0, corner: 0.0 }
    }

    fn block(key: u64, x: f32, y: f32, w: f32, h: f32, frame: bool) -> Shown {
        Shown { key, rect: Rect { x, y, w, h }, frame, coat: coat(key as u8 * 10) }
    }

    fn near(a: &Rect, b: &Rect) -> bool {
        [a.x - b.x, a.y - b.y, a.w - b.w, a.h - b.h].iter().all(|d| d.abs() < 0.01)
    }

    #[test]
    fn a_glide_starts_at_the_old_picture_and_ends_at_the_new_one() {
        let old = vec![block(1, 0.0, 0.0, 500.0, 600.0, false), block(2, 500.0, 0.0, 500.0, 600.0, false)];
        let new = vec![block(2, 0.0, 0.0, 700.0, 600.0, false), block(3, 700.0, 0.0, 300.0, 600.0, false)];
        let m = Motion::new(old.clone(), new.clone(), Way::Glide, FULL, coat(0));
        assert!(m.moves());
        let first = m.at(0.0);
        assert_eq!(first[0], old[0], "what goes away is painted below the rest");
        assert_eq!(first[1].rect, old[1].rect);
        assert_eq!((first[2].rect.w, first[2].rect.h), (0.0, 0.0), "what is new grows");
        assert_eq!(m.at(0.5)[1].rect, Rect { x: 250.0, y: 0.0, w: 600.0, h: 600.0 });
        assert_eq!(m.at(1.0), new);
    }

    #[test]
    fn a_first_picture_comes_block_by_block() {
        let new = vec![block(1, 0.0, 0.0, 500.0, 600.0, false), block(2, 500.0, 0.0, 500.0, 600.0, false)];
        let m = Motion::new(Vec::new(), new.clone(), Way::Glide, FULL, coat(0));
        assert!(m.moves() && m.first(0.0) == 0);
        assert!(m.at(0.0).iter().all(|s| s.rect.w == 0.0));
        let half = m.at(0.3);
        assert!(half[0].rect.w > 0.0 && half[1].rect.w == 0.0);
        assert_eq!(m.at(1.0), new);
        assert!(near(&m.at(0.99999)[1].rect, &new[1].rect) || m.at(0.99999)[1].rect.w > 499.0);
    }

    #[test]
    fn what_a_folder_shows_starts_inside_it() {
        let old = vec![block(1, 0.0, 0.0, 100.0, 60.0, false)];
        let new = vec![block(1, 0.0, 0.0, 1000.0, 600.0, true), block(2, 500.0, 300.0, 200.0, 100.0, false)];
        let m = Motion::new(old, new, Way::Glide, FULL, coat(0));
        assert!(near(&m.at(0.0)[1].rect, &Rect { x: 50.0, y: 30.0, w: 20.0, h: 10.0 }));
    }

    #[test]
    fn colors_change_without_moving() {
        let old = vec![block(1, 0.0, 0.0, 1000.0, 600.0, false)];
        let mut new = old.clone();
        assert!(Motion::new(old.clone(), new.clone(), Way::Glide, FULL, coat(0)).is_still());
        new[0].coat = Coat { color: [110; 3], lit: 1.0, corner: 1.0 };
        let m = Motion::new(old, new, Way::Glide, FULL, coat(0));
        assert!(!m.moves() && !m.is_still());
        assert_eq!(m.at(0.5)[0].coat, Coat { color: [60; 3], lit: 0.5, corner: 0.5 });
    }

    #[test]
    fn going_in_and_out_begins_and_ends_on_the_two_pictures() {
        let place = Rect { x: 200.0, y: 100.0, w: 500.0, h: 300.0 };
        let outer = vec![block(1, 200.0, 100.0, 500.0, 300.0, true), block(2, 700.0, 100.0, 300.0, 300.0, false)];
        let inner = vec![block(3, 0.0, 0.0, 500.0, 600.0, false), block(4, 500.0, 0.0, 500.0, 600.0, false)];
        let into = Motion::new(outer.clone(), inner.clone(), Way::In(place), FULL, coat(0));
        let first = into.at(0.0);
        assert!(near(&first[0].rect, &outer[0].rect) && near(&first[1].rect, &outer[1].rect));
        assert!(near(&first[3].rect, &Rect { x: 200.0, y: 100.0, w: 250.0, h: 300.0 }), "the inside lies in its folder");
        let last = into.at(0.9999);
        assert!(last.iter().any(|s| s.key == 4 && (s.rect.x - 500.0).abs() < 1.0), "and fills the map in the end");
        assert_eq!(into.at(1.0), inner);
        let out = Motion::new(inner.clone(), outer.clone(), Way::Out(place), FULL, coat(0));
        assert!(out.at(0.0).iter().any(|s| s.key == 3 && near(&s.rect, &inner[0].rect)));
        assert_eq!(out.at(1.0), outer);
        // Any moment can be the start of the next motion.
        let turned = Motion::new(into.at(0.4), outer.clone(), Way::Out(place), FULL, coat(0));
        assert_eq!(turned.at(1.0), outer);
        assert!(turned.at(0.3).iter().all(|s| s.rect.w.is_finite() && s.rect.h.is_finite()));
    }
}
