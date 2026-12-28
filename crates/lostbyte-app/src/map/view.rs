//! The map in the window: selecting blocks, going in and out, the keyboard, the note beside the
//! pointer and the way back in the top bar. The selection is the folder list's own, so that
//! both always show the same.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lostbyte_core::format;
use lostbyte_core::treemap::Rect;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{Nested, Sizes, hit_nested};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel};

use super::light::{Lens, Light};
use super::motion::{Motion, Shown, Way};
use super::moves::{self, Dir};
use crate::filetype::Bucket;
use crate::lists::{self, BIGGEST, TREE};
use crate::{AppWindow, Crumb, Frac, MapLine, MapTip, Shared, Zoom, frac_of, render_treemap};

/// How long the pointer rests on a block before the note shows.
const TIP_AFTER: Duration = Duration::from_millis(350);
/// Wheel movement that goes in or out, and the least time between two such steps.
const WHEEL_STEP: f32 = 80.0;
const WHEEL_REST: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct State {
    /// What the disk said about the file last selected.
    details: Option<(std::path::PathBuf, String)>,
    /// The blocks on show, in physical pixels.
    pub blocks: Vec<Nested>,
    pub lens: Lens,
    /// The folder that was on show before a part took the map.
    before: Option<std::path::PathBuf>,
    /// Shrink, build folders and temporary files in this scan; empty until they are needed.
    lights: Option<std::rc::Rc<[Light; 3]>>,
    /// What the open search found.
    pub found: Option<std::rc::Rc<Light>>,
    names: Vec<Name>,
    /// The names on the window. Laying out a text takes long, so a name keeps its row for as long
    /// as it is there: a frame only moves it.
    lines: std::rc::Rc<VecModel<MapLine>>,
    /// Which of `names` each row shows, and its key.
    rows: Vec<(usize, u64)>,
    /// The path whose map is on the window.
    pub place: String,
    /// A scan is running: the map shows what is known so far and does not react.
    pub live: bool,
    last_live: Option<LiveMap>,
    /// What is painted now, and the size of the picture. A motion starts from here, also when it
    /// takes the place of another one half way.
    screen: Vec<Shown>,
    screen_size: (u32, u32),
    moving: Option<Moving>,
    frames: Timer,
    /// Painted by turns, so that a frame needs no new memory.
    pictures: Vec<SharedPixelBuffer<Rgb8Pixel>>,
    /// Block under the pointer.
    hover: Option<usize>,
    tip: Timer,
    wheel: f32,
    wheel_at: Option<Instant>,
    /// Where the arrow keys go on from when nothing is selected.
    at: Option<NodeId>,
}

/// A name in its final place.
struct Name {
    /// The block it is on.
    block: usize,
    /// The same for this name in the next picture.
    key: u64,
    line: super::Line,
}

/// What a running scan has found up to a moment.
pub struct LiveMap {
    pub tree: Tree,
    pub kinds: Vec<u8>,
    /// How much of everything was read, from 0 to 1.
    pub share: f32,
}

struct Moving {
    motion: Motion,
    began: Instant,
    /// Milliseconds.
    time: f32,
    /// When the newest picture was painted, and [`crate::frames::count`] then.
    painted: (Instant, u64),
}

/// How often the map looks whether the window is ready for the next picture.
const FRAME: Duration = Duration::from_millis(2);
/// A window that does not draw, such as a covered one, gets a new picture after this time.
const UNSEEN: Duration = Duration::from_millis(40);
/// How long the map takes to go in or out, to rearrange, and to change its light.
const ZOOM_MS: f32 = 260.0;
const GLIDE_MS: f32 = 240.0;
const LIGHT_MS: f32 = 280.0;
/// While a scan runs a new picture comes several times in this time, so that the blocks keep
/// flowing; also how long the first picture takes.
const LIVE_MS: f32 = 560.0;
/// While a scan runs only the names of the largest blocks are shown, and only a few new ones come
/// with each picture.
const LIVE_NAMES: usize = 120;
const LIVE_NEW: usize = 24;

impl State {
    pub fn lights(&mut self, tree: &Tree) -> std::rc::Rc<[Light; 3]> {
        let made = self.lights.get_or_insert_with(|| {
            std::rc::Rc::new(crate::gain::counted(|c| {
                let temp = Light::of(tree, &c.temp).without(tree, c.kept.iter().flat_map(|k| k.iter()));
                [Light::of(tree, &c.shrink), Light::of(tree, &c.builds), temp]
            }))
        });
        std::rc::Rc::clone(made)
    }

    /// Another scan is on show: nothing known about the last one holds any more.
    pub fn forget(&mut self) {
        self.tip.stop();
        self.blocks = Vec::new();
        self.lights = None;
        self.found = None;
        self.hover = None;
        self.at = None;
        self.details = None;
        self.wheel = 0.0;
    }
}

/// Gives `f` what the map holds now: one part of what can be freed, or everything that is shown.
pub fn with_sizes<R>(a: &mut crate::App, tree: &Tree, f: impl FnOnce(Sizes) -> R) -> R {
    if let Some(i) = a.map.lens.part() {
        let lights = a.map.lights(tree);
        return f(Sizes::Only(&|id| lights[i].within(tree, id)));
    }
    let vis = a.visible_sizes.clone().filter(|_| !a.show_hidden);
    f(vis.as_deref().map(Vec::as_slice).into())
}

thread_local! {
    static APP: std::cell::RefCell<std::rc::Weak<std::cell::RefCell<crate::App>>> = const { std::cell::RefCell::new(std::rc::Weak::new()) };
}

/// The app, for what is called without it.
pub fn app() -> Option<Shared> {
    APP.with(|a| a.borrow().upgrade())
}

/// The scan on show and what its folders are.
pub fn scan() -> Option<(Arc<Tree>, Arc<lostbyte_core::classify::Labels>)> {
    let app = app()?;
    let a = app.try_borrow().ok()?;
    Some((a.tree.clone()?, a.labels.clone()))
}

/// Which of `paths` the map shows with everything in them. With one part on the map, a folder is
/// drawn with only what belongs to the part, so an action on it would reach files that are not
/// on show. Without a part everything counts as shown.
pub fn shows_all_of(paths: &[&Path]) -> Vec<bool> {
    let Some(app) = app() else { return vec![true; paths.len()] };
    let Ok(mut a) = app.try_borrow_mut() else { return vec![false; paths.len()] };
    let (Some(part), Some(tree)) = (a.map.lens.part(), a.tree.clone()) else { return vec![true; paths.len()] };
    a.map.lights(&tree)[part].holds_all_of(&tree, paths)
}

/// Why nothing that changes files may be done with `paths` now, if so: see [`shows_all_of`].
pub fn refusal(paths: &[&Path]) -> Option<String> {
    let hidden = shows_all_of(paths).iter().filter(|&&all| !all).count();
    if hidden == 0 {
        return None;
    }
    let lens = app().and_then(|a| Some(a.try_borrow().ok()?.map.lens));
    let (what, how) = match lens {
        Some(Lens::Shrink) => ("media that can shrink", "Open Shrink"),
        Some(Lens::Builds) => ("build folders", "Review and clean"),
        _ => ("temporary files", "Review and clean"),
    };
    let which = match paths {
        [one] => format!("“{}” holds more than that", one.file_name().unwrap_or(one.as_os_str()).to_string_lossy()),
        _ => "the selection holds more than that".into(),
    };
    Some(format!("Not done: the map shows only {what}, and {which}. Clear the selection and use {how}, or press Escape until the whole map is back."))
}

/// How much of each of `ids` can be freed, all three parts together.
pub fn freed_in(tree: &Tree, ids: &[NodeId]) -> Vec<u64> {
    let lights = app().and_then(|app| Some(app.try_borrow_mut().ok()?.map.lights(tree)));
    let of = |id| lights.iter().flat_map(|l| l.iter()).map(|l| l.within(tree, id)).fold(0, u64::saturating_add).min(tree.node(id).size);
    ids.iter().map(|&id| of(id)).collect()
}

pub fn connect(ui: &AppWindow, app: &Shared) {
    APP.with(|a| *a.borrow_mut() = std::rc::Rc::downgrade(app));
    ui.set_map_lines(ModelRc::from(app.borrow().map.lines.clone()));
    ui.invoke_keys_to_tree();
    let bind = || (ui.as_weak(), app.clone());
    let (w, a) = bind();
    ui.on_map_hover(move |x, y| {
        if let Some(ui) = w.upgrade() {
            hover(&ui, &a, x, y);
        }
    });
    let (w, a) = bind();
    ui.on_map_left(move || {
        if let Some(ui) = w.upgrade() {
            leave(&ui, &a);
        }
    });
    let (w, a) = bind();
    ui.on_map_picked(move |x, y, add| {
        let Some(ui) = w.upgrade() else { return };
        hide_tip(&ui, &a);
        match hit(&a, x, y).and_then(|i| target(&a, i)) {
            Some(id) => select(&ui, &a, id, add),
            None => lists::clear(TREE),
        }
    });
    let (w, a) = bind();
    ui.on_map_entered(move |x, y| {
        let Some(ui) = w.upgrade() else { return };
        if let Some(i) = hit(&a, x, y) {
            enter(&ui, &a, i);
        }
    });
    let (w, a) = bind();
    ui.on_map_menu(move |x, y, wx, wy| {
        let Some(ui) = w.upgrade() else { return };
        hide_tip(&ui, &a);
        if let Some(id) = hit(&a, x, y).and_then(|i| target(&a, i)) {
            if !lists::is_selected(TREE, u64::from(id)) {
                select(&ui, &a, id, false);
            }
            open_menu(&ui, &a, id, wx, wy);
        }
    });
    let (w, a) = bind();
    ui.on_map_wheel(move |x, y, by| {
        if let Some(ui) = w.upgrade() {
            wheel(&ui, &a, x, y, by);
        }
    });
    let (w, a) = bind();
    ui.on_map_key(move |name, ctrl, shift| w.upgrade().is_some_and(|ui| key(&ui, &a, &name, ctrl, shift)));
    let (w, a) = bind();
    ui.on_lens_chosen(move |tile| {
        if let Some(ui) = w.upgrade() {
            let lens = if tile == 0 { a.borrow().map.lens } else { Lens::of_tile(tile) };
            set_lens(&ui, &a, lens);
        }
    });
    let (w, a) = bind();
    ui.on_kind_chosen(move |label| {
        if let (Some(ui), Some(kind)) = (w.upgrade(), Bucket::ALL.into_iter().find(|b| b.label() == label.as_str())) {
            set_lens(&ui, &a, Lens::Kind(kind));
        }
    });
    let (w, a) = bind();
    ui.on_pick_act(move |what, x, y| {
        if let Some(ui) = w.upgrade() {
            pick_act(&ui, &a, &what, x, y);
        }
    });
    let (w, a) = bind();
    ui.on_crumb_chosen(move |id| {
        // -1: one step out.
        if let Some(ui) = w.upgrade() {
            go_out(&ui, &a, NodeId::try_from(id).ok());
        }
    });
}

/// What can be freed has changed: the map marks and lights it anew.
pub fn lights_changed(ui: &AppWindow) {
    let Some(app) = APP.with(|a| a.borrow().upgrade()) else { return };
    app.borrow_mut().map.lights = None;
    let tree = app.borrow().tree.clone();
    if let Some(tree) = tree {
        // The folder on show may have nothing of the part any more.
        let gone = {
            let mut a = app.borrow_mut();
            let focus = a.focus;
            a.map.lens.part().is_some() && focus != tree.root() && with_sizes(&mut a, &tree, |s| s.of(&tree, focus)) == 0
        };
        if gone {
            show_folder(ui, &app, tree.root(), Zoom::None);
        }
        render_treemap(ui, &app, Zoom::None);
        crate::analyze_actions::show_selection(ui, &app);
    }
}

/// Lights what the search found, as long as some of it is in the folder on show.
pub fn light_found(ui: &AppWindow, app: &Shared, ids: &[NodeId]) {
    {
        let mut a = app.borrow_mut();
        let Some(tree) = a.tree.clone() else { return };
        let light = Light::whole(&tree, ids);
        let seen = !ids.is_empty() && light.within(&tree, a.focus) > 0;
        if !seen && a.map.found.is_none() {
            return;
        }
        a.map.found = seen.then(|| std::rc::Rc::new(light));
    }
    render_treemap(ui, app, Zoom::None);
}

/// Lights `lens`, or shows the whole map again when it was lit already. A part of what can be
/// freed gets the map to itself, from the top of the scan; after it the map is back where it was.
pub fn set_lens(ui: &AppWindow, app: &Shared, lens: Lens) {
    let (lens, go) = {
        let mut a = app.borrow_mut();
        let Some(tree) = a.tree.clone() else { return };
        let lens = if a.map.lens == lens { Lens::None } else { lens };
        let (was, is) = (a.map.lens.part().is_some(), lens.part().is_some());
        a.map.lens = lens;
        if is && !was {
            a.map.before = (a.focus != tree.root()).then(|| tree.path_buf(a.focus));
        }
        let go = match (was, is) {
            (_, true) => Some(tree.root()),
            (true, false) => Some(a.map.before.take().and_then(|p| super::light::at(&tree, &p)).unwrap_or(tree.root())),
            _ => None,
        };
        (lens, go)
    };
    ui.set_lens(lens.tile());
    ui.set_lens_kind(if let Lens::Kind(k) = lens { k.label().into() } else { Default::default() });
    if let Ok(tile @ 1..=4) = usize::try_from(lens.tile()) {
        crate::gain::count_again(ui, tile - 1);
    }
    if lens != Lens::None {
        lists::clear(TREE);
        app.borrow_mut().map.at = None;
    }
    match go {
        Some(folder) => {
            show_folder(ui, app, folder, Zoom::None);
            if lens.part().is_none() {
                ui.set_status("The whole map again.".into());
            }
        }
        None => render_treemap(ui, app, Zoom::None),
    }
}

/// The blocks are on their way. They go by the real clock, not by that of the tests' window.
#[cfg(test)]
pub fn moving(m: &State) -> bool {
    m.frames.running()
}

/// Takes the picture off the window. The next one shows without a way to it.
pub fn clear(ui: &AppWindow, m: &mut State) {
    m.forget();
    m.frames.stop();
    m.moving = None;
    m.screen = Vec::new();
    m.pictures = Vec::new();
    m.names = Vec::new();
    m.rows = Vec::new();
    m.lines.set_vec(Vec::new());
    m.live = false;
    m.last_live = None;
    ui.set_treemap_image(Image::default());
    ui.set_map_riding(false);
    ui.set_map_still(true);
}

/// A scan of `place` begins. Its last map stays until there is something new to show.
pub fn scan_begins(ui: &AppWindow, m: &mut State, place: &str) {
    m.forget();
    if m.place != place {
        clear(ui, m);
        m.place = place.into();
    }
    m.live = true;
    ui.set_map_still(false);
    ui.set_map_riding(true);
    ui.set_has_hover_block(false);
}

/// Shows what the running scan has found so far, or shows it again after the window changed.
pub fn show_live(ui: &AppWindow, app: &Shared, now: Option<LiveMap>) {
    let mut a = app.borrow_mut();
    if !a.map.live {
        return;
    }
    if now.is_some() {
        a.map.last_live = now;
    }
    let Some(l) = a.map.last_live.take() else { return };
    let scale = ui.window().scale_factor();
    let size = |v: f32| (v * scale).round() as u32;
    let (w, h) = (size(ui.get_treemap_width()), size(ui.get_treemap_height()));
    if w > 0 && h > 0 {
        let look = super::Look::with(&crate::settings::current(), crate::now_secs());
        // What was read takes its share of the map, and keeps the shape it will have.
        let side = l.share.clamp(0.0, 1.0).sqrt();
        let part = |v: u32| ((v as f32 * side) as u32).max(1);
        let lit = super::Lit { lens: Lens::None, parts: &Default::default(), found: None };
        let drawn = super::draw(&l.tree, &l.kinds, l.tree.root(), part(w), part(h), scale, &look, None, lit);
        let mut new = vec![super::motion::unread((w, h), &look)];
        new.extend(super::motion::shown(&drawn));
        name(&mut a.map, drawn, 1);
        a.scale = scale;
        bring(ui, &mut a, new, (w, h), Way::Glide, &look);
    }
    a.map.last_live = Some(l);
}

/// The names of the next picture for [`bring`], in which `under` other blocks come first.
pub fn name(m: &mut State, drawn: super::Drawn, under: usize) {
    let mut before = (usize::MAX, 0u8);
    m.names.clear();
    for (block, line) in drawn.line_on.into_iter().zip(drawn.lines) {
        before = if before.0 == block { (block, before.1 + 1) } else { (block, 0) };
        let key = super::motion::hash(drawn.keys[block], &[before.1]);
        m.names.push(Name { block: block + under, key, line });
    }
    // Each row goes on with the name it had.
    let mut at: HashMap<u64, usize> = m.names.iter().enumerate().map(|(i, n)| (n.key, i)).collect();
    for i in (0..m.rows.len()).rev() {
        match at.remove(&m.rows[i].1) {
            Some(now) => m.rows[i].0 = now,
            None => {
                m.rows.remove(i);
                m.lines.remove(i);
            }
        }
    }
}

/// Adds the names that have no row yet, those of the largest blocks of `end` first, up to `new`
/// more and `all` together.
fn add_names(m: &mut State, end: &[Shown], new: usize, all: usize) {
    let mut has = vec![false; m.names.len()];
    m.rows.iter().for_each(|r| has[r.0] = true);
    let mut more: Vec<usize> = (0..m.names.len()).filter(|&i| !has[i]).collect();
    let area = |i: &usize| end.get(m.names[*i].block).map_or(0.0, |s| s.rect.w * s.rect.h);
    more.sort_by(|a, b| area(b).total_cmp(&area(a)));
    more.truncate(new.min(all.saturating_sub(m.rows.len())));
    for i in more {
        m.rows.push((i, m.names[i].key));
        m.lines.push(line(&m.names[i].line, 0.0, 0.0, 0.0));
    }
}

/// Every name in its place, above the blocks `end`.
fn all_names(m: &mut State, end: &[Shown], scale: f32) {
    let (new, all) = if m.live { (LIVE_NEW, LIVE_NAMES) } else { (usize::MAX, usize::MAX) };
    add_names(m, end, new, all);
    place_names(m, None, scale);
}

/// Puts the names where their blocks are. `blocks` are those of the picture the names belong to,
/// on their way and at its end; `None` when they are in their places.
fn place_names(m: &State, blocks: Option<(&[Shown], &[Shown])>, scale: f32) {
    let place = |n: &Name| {
        let l = &n.line;
        let ways = blocks.and_then(|(now, end)| Some((now.get(n.block)?.rect, end.get(n.block)?.rect, &now[n.block + 1..])));
        let Some((now, end, over)) = ways else { return line(l, 0.0, 0.0, 1.0) };
        let grown = (now.w / end.w.max(1.0)).min(now.h / end.h.max(1.0));
        let room = now.w / scale - (l.x - end.x / scale) * 2.0;
        let seen = ((grown - 0.5) / 0.35).min((room / l.w.max(1.0) - 0.6) / 0.35).clamp(0.0, 1.0);
        if seen == 0.0 {
            return line(l, 0.0, 0.0, 0.0);
        }
        let l = line(l, (now.x - end.x) / scale, (now.y - end.y) / scale, seen);
        // While blocks cross each other, a name must not shine through what is over it.
        let at = Rect { x: l.x * scale, y: l.y * scale, w: l.w * scale, h: l.size * 1.2 * scale };
        let covered = over.iter().map(|b| shared(&b.rect, &at)).fold(0.0, f32::max) / (at.w * at.h).max(1.0);
        MapLine { seen: seen * (1.0 - 3.0 * covered).max(0.0), ..l }
    };
    for (row, (i, _)) in m.rows.iter().enumerate() {
        let l = place(&m.names[*i]);
        if m.lines.row_data(row).is_some_and(|was| was != l) {
            m.lines.set_row_data(row, l);
        }
    }
}

/// The area that lies in both.
fn shared(a: &Rect, b: &Rect) -> f32 {
    let w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    w.max(0.0) * h.max(0.0)
}

fn line(l: &super::Line, dx: f32, dy: f32, seen: f32) -> MapLine {
    MapLine { x: l.x + dx, y: l.y + dy, w: l.w, text: l.text.as_str().into(), size: l.size, face: l.face as i32, weight: l.weight, on: l.on as i32, seen }
}

/// Brings `new`, `size` physical pixels large, on the window by `way`.
pub fn bring(ui: &AppWindow, a: &mut crate::App, new: Vec<Shown>, size: (u32, u32), way: Way, look: &super::Look) {
    let same_size = a.map.screen_size == size;
    let speed = a.motion;
    let m = &mut a.map;
    // Also for the way from the last picture of a scan to its result.
    let live = m.live || m.last_live.take().is_some();
    let old = std::mem::take(&mut m.screen);
    m.screen_size = size;
    let way_there = if old.is_empty() { !new.is_empty() } else { same_size };
    if speed > 0.0 && way_there {
        let full = Rect { x: 0.0, y: 0.0, w: size.0 as f32, h: size.1 as f32 };
        // Another folder without a place it came from: it settles from a little smaller.
        let known: std::collections::HashSet<u64> = old.iter().map(|s| s.key).collect();
        let strange = way == Way::Glide && !old.is_empty() && !new.iter().any(|s| known.contains(&s.key));
        let near = Rect { x: full.w * 0.03, y: full.h * 0.03, w: full.w * 0.94, h: full.h * 0.94 };
        let way = if strange { Way::In(near) } else { way };
        let first = old.is_empty();
        let motion = Motion::new(old, new.clone(), way, full, super::Coat::plain(look.ground));
        if !motion.is_still() {
            let time = speed * if way != Way::Glide { ZOOM_MS } else if live || first { LIVE_MS } else if motion.moves() { GLIDE_MS } else { LIGHT_MS };
            // The names go along when every block goes its own way.
            let ride = way == Way::Glide && motion.moves();
            ui.set_map_riding(ride || m.live);
            if m.live {
                add_names(m, &motion.at(1.0), LIVE_NEW, LIVE_NAMES);
            } else if !ride {
                all_names(m, &[], a.scale);
            }
            if motion.moves() {
                ui.set_map_still(false);
                ui.set_has_hover_block(false);
            }
            let now = Instant::now();
            m.moving = Some(Moving { motion, began: now, time, painted: (now, crate::frames::count()) });
            frame(ui, a);
            if !a.map.frames.running() {
                let w = ui.as_weak();
                a.map.frames.start(TimerMode::Repeated, FRAME, move || {
                    let (Some(ui), Some(app)) = (w.upgrade(), app()) else { return };
                    let mut a = app.borrow_mut();
                    let seen = a.map.moving.as_ref().is_none_or(|m| m.painted.1 != crate::frames::count() || m.painted.0.elapsed() > UNSEEN);
                    if seen {
                        frame(&ui, &mut a);
                    }
                });
            }
            return;
        }
    }
    m.moving = None;
    m.frames.stop();
    all_names(m, &new, a.scale);
    put(ui, m, new, a.scale, look, false);
    ui.set_map_riding(m.live);
    ui.set_map_still(!m.live);
}

/// Paints the map where it is on its way now.
fn frame(ui: &AppWindow, a: &mut crate::App) {
    let Some(on) = a.map.moving.as_mut() else {
        a.map.frames.stop();
        return;
    };
    on.painted = (Instant::now(), crate::frames::count());
    let t = (on.began.elapsed().as_secs_f32() * 1000.0 / on.time).min(1.0);
    let eased = 1.0 - (1.0 - t).powi(4);
    let blocks = on.motion.at(eased);
    let look = super::Look::with(&crate::settings::current(), crate::now_secs());
    let scale = a.scale;
    if ui.get_map_riding() {
        let first = on.motion.first(eased);
        let end = on.motion.at(1.0);
        place_names(&a.map, Some((&blocks[first..], &end)), a.scale);
    }
    put(ui, &mut a.map, blocks, a.scale, &look, t < 1.0);
    // The blocks are as good as in their places: the names can come.
    if eased > 0.97 && !a.map.live {
        ui.set_map_still(true);
    }
    if t >= 1.0 {
        let end = a.map.screen.clone();
        all_names(&mut a.map, &end, scale);
        ui.set_map_riding(a.map.live);
        a.map.moving = None;
        a.map.frames.stop();
    }
}

fn put(ui: &AppWindow, m: &mut State, blocks: Vec<Shown>, scale: f32, look: &super::Look, moving: bool) {
    let (w, h) = m.screen_size;
    let mut picture = match m.pictures.len() {
        2 => m.pictures.remove(0),
        _ => SharedPixelBuffer::new(w, h),
    };
    if (picture.width(), picture.height()) != (w, h) {
        picture = SharedPixelBuffer::new(w, h);
    }
    let began = Instant::now();
    super::paint_into(&mut picture, &blocks, scale, look, moving);
    crate::frames::work(began.elapsed(), false);
    ui.set_treemap_image(Image::from_rgb8(picture.clone()));
    m.pictures.push(picture);
    m.screen = blocks;
    if !moving {
        // At rest one picture is enough.
        m.pictures.clear();
    }
}

/// A row of the folder list was clicked: shows it on the map, which moves only when it has to.
pub fn follow(ui: &AppWindow, app: &Shared, id: NodeId) {
    leave_part_without(ui, app, id);
    let (tree, seen, focus) = {
        let a = app.borrow();
        let Some(tree) = a.tree.clone() else { return };
        let seen = id == a.focus || moves::block_of(&tree, &a.map.blocks, id).is_some();
        (tree, seen, a.focus)
    };
    app.borrow_mut().map.at = Some(id);
    let folder = if id == tree.root() { id } else { tree.node(id).parent };
    if !seen && folder != focus {
        app.borrow_mut().focus = folder;
        render_treemap(ui, app, Zoom::None);
        show_place(ui, app);
    }
}

/// Gives the map back to everything when `id`, which is to show, is not in the part that has it.
fn leave_part_without(ui: &AppWindow, app: &Shared, id: NodeId) {
    {
        let mut a = app.borrow_mut();
        let Some(tree) = a.tree.clone().filter(|_| a.map.lens.part().is_some()) else { return };
        if id != tree.root() && with_sizes(&mut a, &tree, |s| s.of(&tree, id)) > 0 {
            return;
        }
        a.map.lens = Lens::None;
        a.map.before = None;
        a.focus = tree.root();
    }
    ui.set_lens(0);
    render_treemap(ui, app, Zoom::None);
    show_place(ui, app);
}

fn hit(app: &Shared, x: f32, y: f32) -> Option<usize> {
    let a = app.borrow();
    let b = hit_nested(&a.map.blocks, x * a.scale, y * a.scale)?;
    a.map.blocks.iter().position(|o| std::ptr::eq(o, b))
}

/// What a click on block `i` selects: its item, and for a block of small items the folder they
/// are in. Nothing for the small items of the folder on show, which is not on the map itself.
/// Of folders that share one block it is the outermost; with one part on the map the innermost,
/// as the ones around it can hold more than the map shows.
fn target(app: &Shared, i: usize) -> Option<NodeId> {
    let a = app.borrow();
    let part = a.map.lens.part().is_some();
    a.map.blocks.get(i).map(|b| if part && b.rest == 0 { b.end } else { b.node }).filter(|&id| id != a.focus)
}

/// Selects `id` on the map and in the folder list; `add` puts it into the selection or takes
/// it out.
pub fn select(ui: &AppWindow, app: &Shared, id: NodeId, add: bool) {
    let model = app.borrow().model.clone();
    let Some(row) = model.reveal(id) else {
        // The map of a part also holds what is hidden, which the lists do not have.
        lists::clear(TREE);
        if let Some(tree) = app.borrow().tree.as_ref() {
            ui.set_status(format!("{} is in a hidden folder. To select it, turn on Show hidden and Windows files in the menu.", tree.name(id)).into());
        }
        return;
    };
    app.borrow_mut().map.at = Some(id);
    ui.invoke_scroll_to_row(row as i32);
    if add {
        lists::toggle(TREE, u64::from(id));
    } else {
        lists::select_only(TREE, u64::from(id));
    }
}

fn selected_block(app: &Shared) -> Option<usize> {
    let a = app.borrow();
    let tree = a.tree.as_ref()?;
    let id = lists::focused(TREE).filter(|&k| lists::is_selected(TREE, k)).and_then(|k| NodeId::try_from(k).ok()).or(a.map.at)?;
    moves::block_near(tree, &a.map.blocks, id)
}

/// Goes into folder block `i`, or shows what a file looks like.
fn enter(ui: &AppWindow, app: &Shared, i: usize) {
    hide_tip(ui, app);
    let (tree, b, focus) = {
        let a = app.borrow();
        let (Some(tree), Some(b)) = (a.tree.clone(), a.map.blocks.get(i).copied()) else { return };
        (tree, b, a.focus)
    };
    if b.rest > 0 && b.node == focus {
        ui.set_status(format!("These {} items are too small for a block of their own.", format::count(u64::from(b.rest))).into());
        return;
    }
    if !tree.node(b.end).is_dir {
        select(ui, app, b.node, false);
        if lists::is_selected(TREE, u64::from(b.node)) {
            lists::preview(TREE);
        }
        return;
    }
    if tree.children(b.end).is_empty() {
        ui.set_status(format!("{} is empty.", tree.name(b.end)).into());
        return;
    }
    // Small items zoom in from the folder they are in.
    let from = {
        let a = app.borrow();
        let own = if b.rest > 0 { moves::block_of(&tree, &a.map.blocks, b.node) } else { Some(i) };
        own.and_then(|i| a.map.blocks.get(i)).map(|b| share_of(ui, a.scale, b))
    };
    show_folder(ui, app, b.end, from.map_or(Zoom::None, Zoom::In));
    ui.set_status(format!("Inside {}. Scroll back or press Backspace to go out.", tree.name(b.end)).into());
}

/// Goes out to `to`, or one step.
pub fn go_out(ui: &AppWindow, app: &Shared, to: Option<NodeId>) -> bool {
    let (from, to, name) = {
        let mut a = app.borrow_mut();
        let focus = a.focus;
        let Some(tree) = a.tree.clone() else { return false };
        let to = match to {
            Some(id) => tree.ancestors(focus).find(|&p| p == id),
            None => with_sizes(&mut a, &tree, |s| moves::out_of(&tree, focus, s)),
        };
        let Some(to) = to else { return false };
        (focus, to, tree.name(to).to_string())
    };
    show_folder(ui, app, to, Zoom::Out(from));
    app.borrow_mut().map.at = Some(from);
    ui.set_status(format!("Back in {name}.").into());
    true
}

/// Puts folder `id` on show with nothing selected.
pub fn show_folder(ui: &AppWindow, app: &Shared, id: NodeId, zoom: Zoom) {
    let model = {
        let mut a = app.borrow_mut();
        a.focus = id;
        a.map.at = None;
        a.model.clone()
    };
    model.select(None);
    lists::clear(TREE);
    render_treemap(ui, app, zoom);
    show_place(ui, app);
}

/// Shows `id` on the map and selects it. The map moves only when `id` has no block of its own.
pub fn reveal(ui: &AppWindow, app: &Shared, id: NodeId) {
    leave_part_without(ui, app, id);
    let (tree, seen, scale) = {
        let a = app.borrow();
        let Some(tree) = a.tree.clone() else { return };
        let min = (24.0 * a.scale, 18.0 * a.scale);
        let seen = moves::block_of(&tree, &a.map.blocks, id).is_some_and(|i| {
            let r = a.map.blocks[i].rect;
            r.w > min.0 && r.h > min.1
        });
        (tree, seen, a.scale)
    };
    if id == tree.root() {
        show_folder(ui, app, id, Zoom::None);
        return;
    }
    if !seen {
        let folder = tree.node(id).parent;
        let zoom = {
            let a = app.borrow();
            let near = moves::block_of(&tree, &a.map.blocks, folder).and_then(|i| a.map.blocks.get(i));
            near.map_or(Zoom::None, |b| Zoom::In(share_of(ui, scale, b)))
        };
        show_folder(ui, app, folder, zoom);
    }
    select(ui, app, id, false);
    if moves::block_of(&tree, &app.borrow().map.blocks, id).is_none() {
        ui.set_status(format!("{} is selected. It is too small for a block of its own.", tree.name(id)).into());
    }
}

fn share_of(ui: &AppWindow, scale: f32, b: &Nested) -> Frac {
    frac_of(&b.rect, ui.get_treemap_width() * scale, ui.get_treemap_height() * scale)
}

/// Says what is selected, for the row below the map.
fn show_facts(ui: &AppWindow, app: &Shared) {
    let items = lists::selection(TREE);
    let paths: Vec<&Path> = items.iter().map(|i| i.path.as_path()).collect();
    let partly = shows_all_of(&paths).contains(&false);
    let mut facts = crate::PickFacts { partly, ..Default::default() };
    let a = app.borrow();
    if let (Some(tree), false) = (a.tree.as_ref(), items.is_empty()) {
        let ids: Vec<NodeId> = items.iter().filter_map(|i| NodeId::try_from(i.key).ok()).filter(|&i| (i as usize) < tree.len()).collect();
        facts.count = i32::try_from(ids.len()).unwrap_or(i32::MAX);
        facts.size = format::bytes(crate::analyze_lists::total_size(&items)).into();
        let whole = |id: NodeId| id == tree.root() || (tree.is_virtual() && tree.node(id).parent == tree.root());
        facts.whole = ids.iter().any(|&id| whole(id));
        if let Some(lights) = a.map.lights.as_ref() {
            // Another part on the map has other files than those that can shrink.
            facts.can_shrink = matches!(a.map.lens.part(), None | Some(0)) && ids.iter().any(|&id| lights[0].within(tree, id) > 0);
        }
        if let [id] = ids[..] {
            let n = tree.node(id);
            let [r, g, b] = super::kind_of(tree, &a.kinds, id).rgb();
            facts.swatch = slint::Color::from_rgb_u8(r, g, b);
            facts.name = if id == tree.root() { top_name(tree).into() } else { tree.name(id).as_ref().into() };
            facts.is_dir = n.is_dir;
            let share = n.size as f64 * 100.0 / tree.node(tree.root()).size.max(1) as f64;
            let mut meta = vec![if share < 1.0 { "less than 1% of the scan".into() } else { format!("{share:.0}% of the scan") }];
            if n.is_dir {
                meta.push(format!("{} {}", format::count(u64::from(n.files)), if n.files == 1 { "file" } else { "files" }));
            }
            let when = crate::rows::modified_text(n.modified, crate::now_secs());
            if !when.is_empty() {
                meta.push(format!("changed {when}"));
            }
            if let Some((_, more)) = a.map.details.as_ref().filter(|d| items.len() == 1 && d.0 == items[0].path) {
                meta.push(more.clone());
            }
            facts.meta = meta.join(", ").into();
        } else {
            let names: Vec<String> = ids.iter().take(6).map(|&id| tree.name(id).to_string()).collect();
            let more = if ids.len() > 6 { format!(" and {} more", format::count(ids.len() as u64 - 6)) } else { String::new() };
            facts.meta = format!("{}{more}", names.join(", ")).into();
        }
    }
    ui.set_pick(facts);
}

/// `more` about the file at `path` came from the disk; something else may be selected by now.
pub fn set_details(ui: &AppWindow, path: std::path::PathBuf, more: String) {
    let Some(app) = APP.with(|a| a.borrow().upgrade()) else { return };
    app.borrow_mut().map.details = Some((path, more));
    show_facts(ui, &app);
}

/// The biggest files show what is selected on the map, as far as they have it.
fn show_in_biggest(app: &Shared) {
    let picks: Vec<u64> = {
        let a = app.borrow();
        a.biggest.iter().map(|&id| u64::from(id)).filter(|&k| lists::is_selected(TREE, k)).collect()
    };
    if lists::selected_keys(BIGGEST) != picks {
        lists::select_keys(BIGGEST, &picks);
    }
}

/// The person selected `keys` in the biggest files: the map shows and acts on the same ones.
pub fn biggest_picked(ui: &AppWindow, keys: &[u64]) {
    let Some(app) = APP.with(|a| a.borrow().upgrade()) else { return };
    let mut now = lists::selected_keys(TREE);
    let mut wanted = keys.to_vec();
    now.sort_unstable();
    wanted.sort_unstable();
    if now == wanted {
        return;
    }
    let ids: Vec<NodeId> = keys.iter().filter_map(|&k| NodeId::try_from(k).ok()).collect();
    let model = app.borrow().model.clone();
    for &id in &ids {
        model.reveal(id);
    }
    lists::select_keys(TREE, keys);
    if let [id] = ids[..] {
        follow(ui, &app, id);
    }
}

/// Frames the selected blocks. A selected item without a block of its own has no frame.
pub fn show_picks(ui: &AppWindow, app: &Shared) {
    show_facts(ui, app);
    show_in_biggest(app);
    let a = app.borrow();
    let picks: Vec<Frac> = match a.tree.as_ref() {
        Some(tree) if lists::selected_count(TREE) > 0 => {
            let on = |id: NodeId| lists::is_selected(TREE, u64::from(id));
            let run = |b: &Nested| on(b.node) || (b.end != b.node && (on(b.end) || tree.ancestors(b.end).take_while(|&p| p != b.node).any(on)));
            a.map.blocks.iter().filter(|b| b.rest == 0 && run(b)).map(|b| share_of(ui, a.scale, b)).collect()
        }
        _ => Vec::new(),
    };
    ui.set_map_picks(ModelRc::new(VecModel::from(picks)));
}

/// The way from the scan's top to the folder on show, for the top bar.
pub fn show_place(ui: &AppWindow, app: &Shared) {
    let mut a = app.borrow_mut();
    let focus = a.focus;
    let Some(tree) = a.tree.clone().filter(|t| focus != t.root()) else {
        ui.set_crumbs(ModelRc::default());
        return;
    };
    let mut way: Vec<Crumb> = tree
        .ancestors(focus)
        .map(|id| Crumb { id: id as i32, name: if id == tree.root() { top_name(&tree).into() } else { tree.name(id).as_ref().into() } })
        .collect();
    way.reverse();
    ui.set_here(tree.name(focus).as_ref().into());
    let size = with_sizes(&mut a, &tree, |s| s.of(&tree, focus));
    ui.set_here_size(format::bytes(size).into());
    ui.set_crumbs(ModelRc::new(VecModel::from(way)));
}

/// "D:\" for a drive, the last part for a folder.
fn top_name(tree: &Tree) -> String {
    let path = tree.path(tree.root());
    Path::new(&path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned())
}

fn hover(ui: &AppWindow, app: &Shared, x: f32, y: f32) {
    ui.set_tip_x(x);
    ui.set_tip_y(y);
    let i = hit(app, x, y);
    if app.borrow().map.hover == i {
        return;
    }
    hide_tip(ui, app);
    let mut a = app.borrow_mut();
    a.map.hover = i;
    let Some(b) = i.and_then(|i| a.map.blocks.get(i)).copied() else {
        ui.set_has_hover_block(false);
        return;
    };
    ui.set_hover_block(share_of(ui, a.scale, &b));
    ui.set_has_hover_block(true);
    let (w, a2) = (ui.as_weak(), app.clone());
    a.map.tip.start(TimerMode::SingleShot, TIP_AFTER, move || {
        let Some(ui) = w.upgrade() else { return };
        // What is selected alone is described below the map.
        let known = lists::selected_count(TREE) == 1 && lists::is_selected(TREE, u64::from(b.node));
        if known && b.rest == 0 {
            return;
        }
        if let Some(tip) = tip_of(&a2, &b) {
            ui.set_map_tip(tip);
            ui.set_tip_on(true);
        }
    });
}

fn tip_of(app: &Shared, b: &Nested) -> Option<MapTip> {
    let mut a = app.borrow_mut();
    let tree = &*a.tree.clone()?;
    if b.node as usize >= tree.len() {
        return None;
    }
    let n = tree.node(b.end);
    let kind = super::kind_of(tree, &a.kinds, b.node);
    let around = if b.rest > 0 { b.node } else { n_parent(tree, b.node) };
    let whole = with_sizes(&mut a, tree, |s| s.of(tree, around)).max(1);
    let share = b.size as f64 * 100.0 / whole as f64;
    let share = if share > 0.0 && share < 1.0 { "less than 1%".to_string() } else { format!("{share:.0}%") };
    let of = if around == tree.root() { top_name(tree) } else { tree.name(around).to_string() };
    let mut facts = Vec::new();
    if b.rest == 0 {
        if n.is_dir {
            facts.push(format!("{} {}", format::count(u64::from(n.files)), if n.files == 1 { "file" } else { "files" }));
        }
        let when = crate::rows::modified_text(n.modified, crate::now_secs());
        if !when.is_empty() {
            facts.push(format!("changed {when}"));
        }
    }
    let [r, g, bl] = kind.rgb();
    Some(MapTip {
        name: super::block_name(tree, b).into(),
        size: format!("{}, {share} of {of}", format::bytes(b.size)).into(),
        facts: facts.join(", ").into(),
        kind: if b.rest > 0 { "Too small for blocks of their own".into() } else { kind.label().into() },
        swatch: slint::Color::from_rgb_u8(r, g, bl),
        hint: match (b.rest > 0 && b.node == a.focus, n.is_dir) {
            (true, _) => "",
            (_, true) => "Double-click to go in",
            _ => "Double-click to preview",
        }
        .into(),
    })
}

fn n_parent(tree: &Tree, id: NodeId) -> NodeId {
    tree.ancestors(id).next().unwrap_or(id)
}

fn hide_tip(ui: &AppWindow, app: &Shared) {
    app.borrow().map.tip.stop();
    ui.set_tip_on(false);
}

fn leave(ui: &AppWindow, app: &Shared) {
    hide_tip(ui, app);
    app.borrow_mut().map.hover = None;
    ui.set_has_hover_block(false);
}

/// The blocks were laid out anew: what the pointer was on is not there any more.
pub fn laid_out(ui: &AppWindow, app: &Shared) {
    leave(ui, app);
    show_picks(ui, app);
}

/// Turning the wheel forward goes into the outermost folder under the pointer, back goes out.
fn wheel(ui: &AppWindow, app: &Shared, x: f32, y: f32, by: f32) {
    let go = {
        let mut a = app.borrow_mut();
        let m = &mut a.map;
        if m.wheel_at.is_some_and(|t| t.elapsed() < WHEEL_REST) {
            return;
        }
        m.wheel = if m.wheel * by > 0.0 { m.wheel + by } else { by };
        let go = m.wheel.abs() >= WHEEL_STEP;
        if go {
            m.wheel = 0.0;
            m.wheel_at = Some(Instant::now());
        }
        go
    };
    if !go {
        return;
    }
    if by < 0.0 {
        go_out(ui, app, None);
        return;
    }
    let folder = hit(app, x, y).and_then(|i| {
        let a = app.borrow();
        let top = (0..=i).rev().find(|&i| a.map.blocks[i].depth == 0)?;
        let b = a.map.blocks[top];
        (b.rest == 0 && a.tree.as_ref()?.node(b.end).is_dir).then_some(top)
    });
    if let Some(i) = folder {
        enter(ui, app, i);
    }
}

/// A button of the row below the map, for what is selected.
fn pick_act(ui: &AppWindow, app: &Shared, what: &str, x: f32, y: f32) {
    let one = lists::focused(TREE).filter(|&k| lists::is_selected(TREE, k)).and_then(|k| NodeId::try_from(k).ok());
    match what {
        "clear" => lists::clear(TREE),
        "enter" => {
            let Some(id) = one else { return };
            let (Some(tree), i) = ({
                let a = app.borrow();
                let i = a.tree.as_ref().and_then(|t| moves::block_of(t, &a.map.blocks, id));
                (a.tree.clone(), i)
            }) else {
                return;
            };
            match i {
                Some(i) => enter(ui, app, i),
                // Too small for a block, or shown as a whole already.
                None if tree.node(id).is_dir && !tree.children(id).is_empty() => show_folder(ui, app, id, Zoom::None),
                None => {}
            }
        }
        "menu" => {
            if let Some(id) = one {
                open_menu(ui, app, id, x, y);
            }
        }
        _ => lists::act(TREE, what),
    }
    ui.invoke_keys_to_tree();
}

fn open_menu(ui: &AppWindow, app: &Shared, id: NodeId, x: f32, y: f32) {
    let model = app.borrow().model.clone();
    if let Some(row) = model.reveal(id) {
        ui.global::<crate::ListSel>().invoke_menu(TREE, row as i32, x, y);
    }
}

fn key(ui: &AppWindow, app: &Shared, name: &str, ctrl: bool, shift: bool) -> bool {
    if app.borrow().tree.is_none() {
        return false;
    }
    hide_tip(ui, app);
    let at = selected_block(app);
    let select_block = |i: Option<usize>, add: bool| {
        if let Some(id) = i.and_then(|i| target(app, i)) {
            select(ui, app, id, add);
        }
        true
    };
    if let Some(dir) = Dir::of(name) {
        let to = {
            let a = app.borrow();
            match (ctrl, dir, at) {
                (true, Dir::Up, Some(i)) => moves::around(&a.map.blocks, i),
                (true, Dir::Down, Some(i)) => moves::within(&a.map.blocks, i),
                _ => moves::next(&a.map.blocks, at, dir),
            }
        };
        let new = to.and_then(|i| target(app, i)).is_some_and(|id| !lists::is_selected(TREE, u64::from(id)));
        return if shift && !new { true } else { select_block(to, shift) };
    }
    let picked = lists::selected_count(TREE);
    match name {
        "backspace" => go_out(ui, app, None),
        "enter" if picked == 0 => select_block(at.or_else(|| moves::next(&app.borrow().map.blocks, None, Dir::Right)), false),
        "enter" => match at {
            Some(i) => {
                enter(ui, app, i);
                true
            }
            None => false,
        },
        "properties" | "copy" if picked > 0 => {
            lists::act(TREE, name);
            true
        }
        "menu" => {
            let Some((id, b)) = at.and_then(|i| Some((target(app, i)?, app.borrow().map.blocks[i]))) else { return true };
            if picked == 0 {
                select(ui, app, id, false);
            }
            let f = share_of(ui, app.borrow().scale, &b);
            let (w, h) = (ui.get_treemap_width(), ui.get_treemap_height());
            open_menu(ui, app, id, ui.get_map_x() + f.l * w + 20.0, ui.get_map_y() + f.t * h + 24.0);
            true
        }
        "a" if ctrl => {
            let tops: Vec<usize> = {
                let a = app.borrow();
                (0..a.map.blocks.len()).filter(|&i| a.map.blocks[i].depth == 0 && a.map.blocks[i].rest == 0).collect()
            };
            let tops: Vec<NodeId> = tops.into_iter().filter_map(|i| target(app, i)).collect();
            let model = app.borrow().model.clone();
            let keys: Vec<u64> = tops.iter().filter(|&&id| model.reveal(id).is_some()).map(|&id| u64::from(id)).collect();
            lists::select_keys(TREE, &keys);
            true
        }
        "esc" if picked == 0 && app.borrow().map.lens != Lens::None => {
            set_lens(ui, app, Lens::None);
            true
        }
        "esc" | "space" | "delete" if picked > 0 => ui.global::<crate::ListSel>().invoke_key(TREE, name.into(), ctrl, shift),
        _ => false,
    }
}
