//! The map in the window: selecting blocks, going in and out, the keyboard, the note beside the
//! pointer and the way back in the top bar. The selection is the folder list's own, so that
//! both always show the same.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lostbyte_core::format;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{Nested, hit_nested};
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel};

use super::light::{Lens, Light};
use super::motion::{Motion, Shown, Way};
use super::moves::{self, Dir};
use crate::filetype::Bucket;
use crate::lists::{self, BIGGEST, TREE};
use crate::{AppWindow, Crumb, Frac, MapTip, Shared, Zoom, frac_of, render_treemap};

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
    /// Shrink, build folders and temporary files in this scan; empty until they are needed.
    lights: Option<std::rc::Rc<[Light; 3]>>,
    /// What the open search found.
    pub found: Option<std::rc::Rc<Light>>,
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

impl State {
    pub fn lights(&mut self, tree: &Tree) -> std::rc::Rc<[Light; 3]> {
        let made = self.lights.get_or_insert_with(|| {
            std::rc::Rc::new(crate::gain::counted(|c| [&c.shrink, &c.builds, &c.temp].map(|p| Light::of(tree, p))))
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

/// How much of each of `ids` can be freed, all three parts together.
pub fn freed_in(tree: &Tree, ids: &[NodeId]) -> Vec<u64> {
    let lights = app().and_then(|app| Some(app.try_borrow_mut().ok()?.map.lights(tree)));
    let of = |id| lights.iter().flat_map(|l| l.iter()).map(|l| l.within(tree, id)).fold(0, u64::saturating_add).min(tree.node(id).size);
    ids.iter().map(|&id| of(id)).collect()
}

pub fn connect(ui: &AppWindow, app: &Shared) {
    APP.with(|a| *a.borrow_mut() = std::rc::Rc::downgrade(app));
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
    if app.borrow().tree.is_some() {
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

/// Lights `lens`, or shows the whole map again when it was lit already.
pub fn set_lens(ui: &AppWindow, app: &Shared, lens: Lens) {
    let (lens, top) = {
        let mut a = app.borrow_mut();
        let Some(tree) = a.tree.clone() else { return };
        let lens = if a.map.lens == lens { Lens::None } else { lens };
        a.map.lens = lens;
        let part = match lens {
            Lens::Shrink => Some(0),
            Lens::Builds => Some(1),
            Lens::Temp => Some(2),
            _ => None,
        };
        // Nothing to light in here: the whole scan may have something.
        let dark = part.is_some_and(|i| a.map.lights(&tree)[i].within(&tree, a.focus) == 0);
        (lens, (dark && a.focus != tree.root()).then_some(tree.root()))
    };
    ui.set_lens(lens.tile());
    ui.set_lens_kind(if let Lens::Kind(k) = lens { k.label().into() } else { Default::default() });
    if lens != Lens::None {
        lists::clear(TREE);
        app.borrow_mut().map.at = None;
    }
    match top {
        Some(root) => show_folder(ui, app, root, Zoom::None),
        None => render_treemap(ui, app, Zoom::None),
    }
}

/// Takes the picture off the window. The next one shows without a way to it.
pub fn clear(ui: &AppWindow, m: &mut State) {
    m.forget();
    m.frames.stop();
    m.moving = None;
    m.screen = Vec::new();
    m.pictures = Vec::new();
    ui.set_treemap_image(Image::default());
    ui.set_map_still(true);
}

/// Brings `new`, `size` physical pixels large, on the window by `way`.
pub fn bring(ui: &AppWindow, a: &mut crate::App, new: Vec<Shown>, size: (u32, u32), way: Way, look: &super::Look) {
    let same_size = a.map.screen_size == size;
    let speed = a.motion;
    let m = &mut a.map;
    let old = std::mem::take(&mut m.screen);
    m.screen_size = size;
    if speed > 0.0 && same_size && !old.is_empty() {
        let full = lostbyte_core::treemap::Rect { x: 0.0, y: 0.0, w: size.0 as f32, h: size.1 as f32 };
        // Another folder without a place it came from: it settles from a little smaller.
        let known: std::collections::HashSet<u64> = old.iter().map(|s| s.key).collect();
        let strange = way == Way::Glide && !new.is_empty() && !new.iter().any(|s| known.contains(&s.key));
        let near = lostbyte_core::treemap::Rect { x: full.w * 0.03, y: full.h * 0.03, w: full.w * 0.94, h: full.h * 0.94 };
        let way = if strange { Way::In(near) } else { way };
        let motion = Motion::new(old, new.clone(), way, full, super::Coat::plain(look.ground));
        if !motion.is_still() {
            let time = speed * if way != Way::Glide { ZOOM_MS } else if motion.moves() { GLIDE_MS } else { LIGHT_MS };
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
    put(ui, m, new, a.scale, look, false);
    ui.set_map_still(true);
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
    let blocks = on.motion.at(if t >= 1.0 { 1.0 } else { eased });
    let look = super::Look::with(&crate::settings::current(), crate::now_secs());
    put(ui, &mut a.map, blocks, a.scale, &look, t < 1.0);
    // The blocks are as good as in their places: the names can come.
    if eased > 0.97 {
        ui.set_map_still(true);
    }
    if t >= 1.0 {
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

fn hit(app: &Shared, x: f32, y: f32) -> Option<usize> {
    let a = app.borrow();
    let b = hit_nested(&a.map.blocks, x * a.scale, y * a.scale)?;
    a.map.blocks.iter().position(|o| std::ptr::eq(o, b))
}

/// What a click on block `i` selects: its item, and for a block of small items the folder they
/// are in. Nothing for the small items of the folder on show, which is not on the map itself.
fn target(app: &Shared, i: usize) -> Option<NodeId> {
    let a = app.borrow();
    a.map.blocks.get(i).map(|b| b.node).filter(|&id| id != a.focus)
}

/// Selects `id` on the map and in the folder list; `add` puts it into the selection or takes
/// it out.
pub fn select(ui: &AppWindow, app: &Shared, id: NodeId, add: bool) {
    let model = app.borrow().model.clone();
    let Some(row) = model.reveal(id) else { return };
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
        lists::preview(TREE);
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
        let a = app.borrow();
        let Some(tree) = a.tree.as_ref() else { return false };
        let vis = a.visible_sizes.as_deref().map(Vec::as_slice).filter(|_| !a.show_hidden);
        let to = match to {
            Some(id) => tree.ancestors(a.focus).find(|&p| p == id),
            None => moves::out_of(tree, a.focus, vis),
        };
        let Some(to) = to else { return false };
        (a.focus, to, tree.name(to).to_string())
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
    let mut facts = crate::PickFacts::default();
    let a = app.borrow();
    let items = lists::selection(TREE);
    if let (Some(tree), false) = (a.tree.as_ref(), items.is_empty()) {
        let ids: Vec<NodeId> = items.iter().filter_map(|i| NodeId::try_from(i.key).ok()).filter(|&i| (i as usize) < tree.len()).collect();
        facts.count = i32::try_from(ids.len()).unwrap_or(i32::MAX);
        facts.size = format::bytes(crate::analyze_lists::total_size(&items)).into();
        let whole = |id: NodeId| id == tree.root() || (tree.is_virtual() && tree.node(id).parent == tree.root());
        facts.whole = ids.iter().any(|&id| whole(id));
        if let Some(lights) = a.map.lights.as_ref() {
            facts.can_shrink = ids.iter().any(|&id| lights[0].within(tree, id) > 0);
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
    let a = app.borrow();
    let Some(tree) = a.tree.as_ref().filter(|t| a.focus != t.root()) else {
        ui.set_crumbs(ModelRc::default());
        return;
    };
    let mut way: Vec<Crumb> = tree
        .ancestors(a.focus)
        .map(|id| Crumb { id: id as i32, name: if id == tree.root() { top_name(tree).into() } else { tree.name(id).as_ref().into() } })
        .collect();
    way.reverse();
    ui.set_here(tree.name(a.focus).as_ref().into());
    let size = match a.visible_sizes.as_ref().filter(|_| !a.show_hidden) {
        Some(v) => lostbyte_core::treemap::node_visible_size(tree, v, a.focus),
        None => tree.node(a.focus).size,
    };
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
    let a = app.borrow();
    let tree = a.tree.as_ref()?;
    if b.node as usize >= tree.len() {
        return None;
    }
    let n = tree.node(b.end);
    let kind = super::kind_of(tree, &a.kinds, b.node);
    let around = if b.rest > 0 { b.node } else { n_parent(tree, b.node) };
    let whole = tree.node(around).size.max(1);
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
            let tops: Vec<NodeId> = {
                let a = app.borrow();
                a.map.blocks.iter().filter(|b| b.depth == 0 && b.rest == 0).map(|b| b.node).collect()
            };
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
