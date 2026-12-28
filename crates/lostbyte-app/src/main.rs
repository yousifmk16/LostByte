slint::include_modules!();

mod after_delete;
#[cfg(test)]
mod after_delete_tests;
mod analyze_actions;
mod analyze_lists;
mod deep_scan;
mod clock;
mod commands;
mod temp_files_view;
mod crash;
mod filetype;
mod drop_files;
mod finder;
mod choices;
mod cleanup;
mod gain;
mod folder_picker;
mod history_view;
mod lists;
mod map;
#[cfg(test)]
mod list_scroll_tests;
#[cfg(test)]
mod shell_tests;
#[cfg(test)]
mod map_tests;
mod places;
mod preview;
mod recycle_bin;
mod render;
mod rows;
mod scan_task;
mod selection;
mod settings;
mod shell_menu;
mod shrink_view;
mod size_guard;
mod updater;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lostbyte_core::classify::Labels;
use lostbyte_core::format;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::{self, Block};
use slint::{ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::filetype::{Bucket, bucket_for_ext};
use crate::rows::TreeModel;
use crate::scan_task::{Derived, Outcome, Running};
use crate::settings::{Mode, Settings};
use crate::settings::view::{Env, View};

struct App {
    model: Rc<TreeModel>,
    tree: Option<Arc<Tree>>,
    /// Main kind of every folder of `tree`, for treemap and list colors.
    kinds: Rc<Vec<u8>>,
    /// Deep scan labels of `tree` (what each item is, who needs it).
    labels: Arc<Labels>,
    /// Folder the treemap shows.
    focus: NodeId,
    /// Last treemap layout, in physical pixels, for hover and double-click.
    blocks: Vec<Block>,
    last_hover: Option<NodeId>,
    /// The map of the two-mode interface.
    map: map::view::State,
    /// Physical pixels per logical pixel at the last render.
    scale: f32,
    running: Option<Running>,
    progress_timer: Timer,
    /// The scan thread drops its result here, then wakes the UI thread.
    inbox: Arc<Mutex<Option<Outcome>>>,
    style: render::Style,
    motion: f32,
    zoom_timer: Rc<Timer>,
    /// Lets rows shown by opening a folder slide in a moment after they are added.
    fresh_timer: Timer,
    /// Debounces the search box.
    search_timer: Timer,
    /// What the search box found, in the order shown.
    found: Vec<NodeId>,
    /// The command typed in the search box, and what it acts on when that is more than one result.
    command: Option<(commands::Command, Option<Vec<NodeId>>)>,
    /// Biggest files, in the order shown, and their rows.
    biggest: Vec<NodeId>,
    biggest_visible: Vec<NodeId>,
    biggest_all: Vec<NodeId>,
    biggest_model: Rc<VecModel<FileItem>>,
    /// Precomputed visible sizes when the tree contains hidden items.
    visible_sizes: Option<Arc<Vec<u64>>>,
    has_hidden: bool,
    hidden_bytes: u64,
    /// Bytes and file count per extension.
    breakdown: Vec<(String, u64, u64)>,
    /// Where something was deleted that `tree` may still list, and whether that is being looked
    /// into.
    deleted: Vec<PathBuf>,
    catching_up: bool,
    /// While a split handle is dragged the treemap redraws at most this often.
    last_render: Instant,
    last_treemap_size: (u32, u32),
    resize_timer: Timer,
}

#[derive(Debug, Clone, PartialEq)]
enum Zoom {
    None,
    In(Frac),
    Out(NodeId),
}

impl App {
    fn new(model: Rc<TreeModel>, style: render::Style, motion: f32) -> Shared {
        Rc::new(RefCell::new(App {
            model,
            tree: None,
            kinds: Rc::default(),
            labels: Arc::default(),
            focus: 0,
            blocks: Vec::new(),
            last_hover: None,
            map: map::view::State::default(),
            scale: 1.0,
            running: None,
            progress_timer: Timer::default(),
            inbox: Arc::new(Mutex::new(None)),
            style,
            motion,
            zoom_timer: Rc::new(Timer::default()),
            fresh_timer: Timer::default(),
            search_timer: Timer::default(),
            found: Vec::new(),
            command: None,
            biggest: Vec::new(),
            biggest_visible: Vec::new(),
            biggest_all: Vec::new(),
            biggest_model: Rc::new(VecModel::default()),
            visible_sizes: None,
            has_hidden: false,
            hidden_bytes: 0,
            breakdown: Vec::new(),
            deleted: Vec::new(),
            catching_up: false,
            last_render: Instant::now(),
            last_treemap_size: (0, 0),
            resize_timer: Timer::default(),
        }))
    }

    /// Takes `tree` and what was worked out from it in place of the ones on show.
    fn hold(&mut self, tree: Arc<Tree>, mut d: Derived) {
        // Release previous scan buffers before storing the new ones to keep peak RAM tight.
        self.tree = None;
        self.kinds = Rc::default();
        self.labels = Arc::default();
        self.visible_sizes = None;
        self.blocks.clear();
        self.map.forget();
        self.blocks.shrink_to_fit();

        d.kinds.shrink_to_fit();
        self.kinds = Rc::new(d.kinds);
        d.labels.shrink_to_fit();
        self.labels = Arc::new(d.labels);
        self.visible_sizes = d.visible_sizes.map(|mut v| {
            v.shrink_to_fit();
            Arc::new(v)
        });
        self.hidden_bytes = d.hidden_bytes;
        self.has_hidden = d.hidden_bytes > 0 || self.visible_sizes.is_some();
        self.biggest_visible = d.biggest_visible;
        self.biggest_all = if self.has_hidden { d.biggest_all } else { Vec::new() };
        self.breakdown = d.breakdown;
        self.tree = (!tree.is_empty()).then_some(tree);
        self.last_treemap_size = (0, 0);
    }
}

type Shared = Rc<RefCell<App>>;

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    if !lostbyte_core::elevation::is_elevated() && std::env::var_os("LOSTBYTE_NO_ELEVATE").is_none() {
        let args: String = std::env::args()
            .skip(1)
            .map(|a| scan_task::quote_windows_arg(&a))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = lostbyte_core::elevation::relaunch_elevated(&args);
        return Ok(());
    }
    let launched = Instant::now();
    crash::install();
    let dir = settings::store::default_dir();
    let (prefs, load_note) = match dir.as_deref() {
        Some(d) => settings::store::load(d),
        None => (Settings::default(), settings::store::LoadNote::Missing),
    };
    settings::set_current(prefs.clone());
    if let Some(f) = settings::window::scale_override(prefs.ui_scale) {
        // SAFETY: still single-threaded; nothing else reads the environment yet.
        unsafe { std::env::set_var("SLINT_SCALE_FACTOR", f.to_string()) };
    }
    settings::window::select_backend(&prefs.palette, settings::view::title_theme(&prefs));

    filetype::set_dark(prefs.dark());
    let ui = AppWindow::new()?;
    let drop_weak = ui.as_weak();
    let view_slot: Rc<std::cell::OnceCell<Rc<View>>> = Rc::default();
    let themed = view_slot.clone();
    size_guard::install(ui.window(), move |event| {
        let Some(ui) = drop_weak.upgrade() else { return };
        if let size_guard::DropEvent::Maximized(is_max) = event {
            ui.set_window_maximized(is_max);
            return;
        }
        if let size_guard::DropEvent::ThemeChanged = event {
            // Later: the window is still handling the change.
            let view = themed.get().cloned();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(view) = view {
                    view.system_theme_changed(&ui);
                }
            });
            return;
        }
        if ui.get_page() != 1 {
            return;
        }
        match event {
            size_guard::DropEvent::Hover => shrink_view::on_drop_hover(&ui, true),
            size_guard::DropEvent::Cancel => shrink_view::on_drop_hover(&ui, false),
            size_guard::DropEvent::Drop(path) => shrink_view::on_file_dropped(&ui, path),
            size_guard::DropEvent::Maximized(_) | size_guard::DropEvent::ThemeChanged => {}
        }
    });
    // Frameless integrated title bar controls (drag, double-click maximize, min/max/close, 8-way resize).
    {
        use slint::winit_030::WinitWindowAccessor;
        use slint::winit_030::winit::window::ResizeDirection;

        let last_down: Rc<std::cell::Cell<Option<Instant>>> = Rc::new(std::cell::Cell::new(None));
        let w = ui.as_weak();
        ui.on_window_drag(move || {
            let Some(ui) = w.upgrade() else { return };
            let now = Instant::now();
            if let Some(prev) = last_down.get()
                && now.duration_since(prev) <= Duration::from_millis(350)
            {
                last_down.set(None);
                ui.window().with_winit_window(|ww| {
                    let next = !ww.is_maximized();
                    ww.set_maximized(next);
                    ui.set_window_maximized(next);
                });
                return;
            }
            last_down.set(Some(now));
            ui.window().with_winit_window(|ww| {
                let _ = ww.drag_window();
            });
        });

        let w = ui.as_weak();
        ui.on_window_minimize(move || {
            if let Some(ui) = w.upgrade() {
                ui.window().with_winit_window(|ww| ww.set_minimized(true));
            }
        });

        let w = ui.as_weak();
        ui.on_window_toggle_maximize(move || {
            if let Some(ui) = w.upgrade() {
                ui.window().with_winit_window(|ww| {
                    let next = !ww.is_maximized();
                    ww.set_maximized(next);
                    ui.set_window_maximized(next);
                });
            }
        });

        let w = ui.as_weak();
        ui.on_window_close(move || {
            if w.upgrade().is_none_or(|ui| shrink_view::close_requested(&ui)) {
                let _ = slint::quit_event_loop();
            }
        });
        // Alt+F4 and the taskbar's Close.
        let w = ui.as_weak();
        ui.window().on_close_requested(move || {
            if w.upgrade().is_none_or(|ui| shrink_view::close_requested(&ui)) {
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        });

        let w = ui.as_weak();
        ui.on_window_resize(move |dir| {
            let rd = match dir {
                0 => ResizeDirection::North,
                1 => ResizeDirection::South,
                2 => ResizeDirection::East,
                3 => ResizeDirection::West,
                4 => ResizeDirection::NorthWest,
                5 => ResizeDirection::NorthEast,
                6 => ResizeDirection::SouthWest,
                7 => ResizeDirection::SouthEast,
                _ => return,
            };
            if let Some(ui) = w.upgrade() {
                ui.window().with_winit_window(|ww| {
                    let _ = ww.drag_resize_window(rd);
                });
            }
        });
    }
    // The two-mode interface is not finished: only test programs ask for it.
    // 1 opens the Map, 2 opens Clean up, anything else what the settings say.
    let asked = std::env::var("LOSTBYTE_NEW_UI").unwrap_or_default();
    let new_ui = !asked.is_empty();
    ui.set_new_ui(new_ui);
    ui.global::<Theme>().set_modern(new_ui);
    let model = Rc::new(TreeModel::default());
    model.set_show_hidden(prefs.show_hidden);
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_rows(ModelRc::from(model.clone()));
    let w = ui.as_weak();
    model.set_selection_listener(move |row| {
        if let Some(ui) = w.upgrade() {
            ui.set_selected_row(row);
        }
    });

    let view = settings::view::connect(&ui, Env { dir });
    let _ = view_slot.set(view.clone());

    if let settings::store::LoadNote::Corrupt(p) = &load_note {
        ui.global::<Prefs>().set_save_note(
            format!(
                "The settings file was damaged, so defaults are in use. The old file is kept as {}.",
                p.display()
            )
            .into(),
        );
    }

    let args: Vec<String> = std::env::args().collect();
    let auto_resume = args.iter().any(|a| a == "--auto-resume");
    shrink_view::set_auto_resume(auto_resume);
    let shrink_path = shell_menu::shrink_arg(&args);
    let arg_path = shrink_path.clone().or_else(|| args.get(1).filter(|a| !a.starts_with("--")).cloned());
    let start_path = arg_path
        .clone()
        .or_else(|| (!prefs.default_path.is_empty()).then(|| prefs.default_path.clone()))
        .unwrap_or_else(default_path);
    ui.set_path(start_path.into());
    if prefs.remember_tab {
        ui.set_page(prefs.last_page);
    }
    // Screenshot hook: open page 0..4 right away.
    if let Some(page) = std::env::var("LOSTBYTE_PAGE").ok().and_then(|p| p.parse::<i32>().ok()).filter(|p| (0..5).contains(p)) {
        ui.set_page(page);
    }
    if shrink_path.is_some() {
        ui.set_page(1);
    }

    let app = App::new(model, treemap_style(&prefs), prefs.motion_factor());

    ui.set_biggest(ModelRc::from(app.borrow().biggest_model.clone()));
    lists::connect(&ui);
    analyze_lists::register(&ui, &app, app.borrow().biggest_model.clone());
    connect(&ui, &app);
    after_delete::connect(&ui, &app);
    connect_settings(&ui, &app, &view);
    shrink_view::connect(&ui);
    updater::connect(&ui);
    temp_files_view::connect(&ui);
    if new_ui {
        map::view::connect(&ui, &app);
        gain::connect(&ui);
        cleanup::connect(&ui);
        open_mode(&ui, &view, &asked);
    }
    analyze_actions::connect(&ui, &app, &view);
    shell_menu::connect(&ui);
    history_view::connect(&ui);
    preview::connect(&ui);
    preview_for_demo();
    lists::demo_from_env();
    if args.iter().any(|a| a == "--temp-files") {
        temp_files_view::open_temp(&ui);
    }

    // Started with a path (for example after "Restart as administrator"): scan right away.
    // Otherwise show the last scan of the default drive right away, if one was saved.
    if let Some(path) = arg_path {
        start_scan(&ui, &app, &path);
    } else if prefs.start_with_last_scan {
        load_cached(&ui, &app, &ui.get_path());
    }
    log_first_frame(&ui, launched);
    ui.show()?;
    drop_files::install(&ui);
    view.refresh_icon(&ui);
    slint::run_event_loop()?;
    view.save_now();
    lostbyte_core::scan::flush_cache_saves();
    ui.hide()
}

fn log_first_frame(ui: &AppWindow, launched: Instant) {
    let Some(out) = std::env::var_os("LOSTBYTE_STARTUP_LOG") else {
        return;
    };
    let write = move |how: &str| {
        let line = format!(
            "{how} {:.1} ms\n",
            launched.elapsed().as_secs_f64() * 1000.0
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&out)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    };
    let done = std::cell::Cell::new(false);
    let w = write.clone();
    let hooked = ui.window().set_rendering_notifier(move |state, _| {
        if matches!(state, slint::RenderingState::AfterRendering) && !done.replace(true) {
            w("first-frame");
        }
    });
    if hooked.is_err() {
        let _ = slint::invoke_from_event_loop(move || write("event-loop"));
    }
}

fn treemap_style(s: &Settings) -> render::Style {
    let t = s.tokens();
    render::Style {
        cushion: s.treemap_style == settings::TreemapStyle::Cushion,
        frames: s.treemap_frames,
        by_age: s.treemap_color == settings::TreemapColor::Age,
        background: [t.canvas.0, t.canvas.1, t.canvas.2],
        now: now_secs(),
        show_hidden: s.show_hidden,
        // Set in physical pixels at each render (it follows the window scale).
        header: 0.0,
    }
}

/// Applies the Show hidden files switch to the tree rows, and leaves a treemap focus that just
/// went out of sight for the scan's top.
fn show_hidden(ui: &AppWindow, app: &Shared, show: bool) {
    let (model, tree, focus) = {
        let a = app.borrow();
        (a.model.clone(), a.tree.clone(), a.focus)
    };
    model.set_show_hidden(show);
    lists::refreshed(lists::TREE);
    if let Some(tree) = tree {
        if !show && std::iter::once(focus).chain(tree.ancestors(focus)).any(|id| tree.node(id).hidden) {
            set_focus(ui, app, tree.root(), false);
        }
        show_biggest(app, &tree, show);
    }
}

/// Fills the Biggest files list from `tree` and forgets what was selected in it.
fn show_biggest(app: &Shared, tree: &Tree, show_hidden: bool) {
    fill_biggest(app, tree, show_hidden);
    lists::clear(lists::BIGGEST);
}

/// Fills the Biggest files list from `tree`, reusing precomputed ids when available.
fn fill_biggest(app: &Shared, tree: &Tree, show_hidden: bool) {
    let (cached, kinds) = {
        let a = app.borrow();
        let ids = if show_hidden && a.has_hidden {
            a.biggest_all.clone()
        } else {
            a.biggest_visible.clone()
        };
        (ids, a.kinds.clone())
    };
    let ids = if cached.is_empty() && !tree.is_empty() {
        finder::biggest_files(tree, finder::BIGGEST, show_hidden)
    } else {
        cached
    };
    let items: Vec<FileItem> = ids.iter().map(|&id| finder::item(tree, &kinds, id)).collect();
    let model = {
        let mut a = app.borrow_mut();
        a.biggest = ids;
        a.biggest_model.clone()
    };
    model.set_vec(items);
}

/// Shows `id` from Biggest files or the search: selects it in the tree (opening its folders),
/// and zooms the treemap to its folder.
fn find(ui: &AppWindow, app: &Shared, id: NodeId) {
    if ui.get_new_ui() {
        // In Clean up the map is behind "Explore all folders".
        ui.set_explore(true);
        map::view::reveal(ui, app, id);
        return;
    }
    let (model, zoom, folder) = {
        let a = app.borrow();
        let Some(tree) = a.tree.as_ref() else { return };
        let node = tree.node(id);
        let folder = if node.is_dir || node.parent == lostbyte_core::tree::NO_PARENT { id } else { node.parent };
        let zoom = if folder == a.focus {
            Zoom::None
        } else {
            a.blocks
                .iter()
                .find(|b| b.node == folder)
                .map(|b| Zoom::In(frac_of(&b.rect, ui.get_treemap_width() * a.scale, ui.get_treemap_height() * a.scale)))
                .unwrap_or(Zoom::None)
        };
        (a.model.clone(), zoom, folder)
    };
    app.borrow_mut().focus = folder;
    model.select(Some(id));
    if let Some(row) = model.reveal(id) {
        ui.invoke_scroll_to_row(row as i32);
    }
    lists::select_only(lists::TREE, u64::from(id));
    render_treemap(ui, app, zoom);
    analyze_actions::show_selection(ui, app);
}

/// Lets the rows of a folder that was just opened slide in.
fn settle_rows(app: &Shared) {
    let a = app.borrow();
    let m = a.model.clone();
    a.fresh_timer.start(TimerMode::SingleShot, Duration::from_millis(40), move || m.settle());
}

/// Opens the chosen mode, or asks for it the first time. The question counts as asked once it
/// shows: closing the window without an answer keeps the Map.
fn open_mode(ui: &AppWindow, view: &View, asked: &str) {
    let s = settings::current();
    let mode = match asked {
        "1" => Mode::Map,
        "2" => Mode::CleanUp,
        _ => s.mode,
    };
    ui.set_choosing(mode == Mode::Unset);
    let mode = if mode == Mode::Unset { Mode::Map } else { mode };
    ui.set_clean(mode == Mode::CleanUp);
    let s = Settings { mode, ..s };
    settings::view::write_prefs(ui, &s);
    view.apply(ui, s);
}

fn connect_settings(ui: &AppWindow, app: &Shared, view: &Rc<View>) {
    let a = app.clone();
    view.on_change(move |ui, s| {
        let style = treemap_style(s);
        let hidden_changed = a.borrow().style.show_hidden != style.show_hidden;
        let recolor = filetype::set_dark(s.dark());
        let restyle = {
            let mut app = a.borrow_mut();
            app.motion = s.motion_factor();
            let changed = render::Style {
                now: 0,
                ..app.style
            } != render::Style { now: 0, ..style };
            app.style = style;
            changed
        };
        if hidden_changed {
            show_hidden(ui, &a, style.show_hidden);
        }
        if recolor {
            show_kind_colors(ui, &a);
        }
        let clean = s.mode == Mode::CleanUp;
        if ui.get_new_ui() && ui.get_clean() != clean {
            ui.set_clean(clean);
            ui.set_explore(false);
            cleanup::refresh(ui);
        }
        // The new map also shows the palette.
        if restyle || recolor || ui.get_new_ui() {
            render_treemap(ui, &a, Zoom::None);
        }
        shrink_view::on_settings_changed(ui, s, recolor);
    });
    let (w, v) = (ui.as_weak(), view.clone());
    ui.on_page_changed(move |page| {
        let Some(ui) = w.upgrade() else { return };
        if page == temp_files_view::PAGE {
            temp_files_view::page_opened();
        }
        let s = settings::current();
        if s.last_page != page {
            v.apply(
                &ui,
                Settings {
                    last_page: page,
                    ..s
                },
            );
        }
    });
}

/// Screenshot hook: `LOSTBYTE_PREVIEW=<file>[|<file>...]` opens the preview on those files.
fn preview_for_demo() {
    let Some(list) = std::env::var_os("LOSTBYTE_PREVIEW").filter(|v| !v.is_empty()) else { return };
    let items: Vec<std::path::PathBuf> = list.to_string_lossy().split('|').map(std::path::PathBuf::from).collect();
    Timer::single_shot(Duration::from_millis(900), move || preview::open(items, 0));
}

fn default_path() -> String {
    places::ALL_DRIVES.into()
}

fn connect(ui: &AppWindow, app: &Shared) {
    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_scan(move |path| {
        if let Some(ui) = w.upgrade() {
            start_scan(&ui, &a, &path);
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_biggest_clicked(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let id = a.borrow().biggest.get(i as usize).copied();
        if let Some(id) = id {
            find(&ui, &a, id);
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_search_chosen(move |i| {
        let Some(ui) = w.upgrade() else { return };
        choose_found(&ui, &a, i, false);
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_search_accepted(move |text| {
        let Some(ui) = w.upgrade() else { return };
        // Typed faster than the search follows: it must not act on what an older text found.
        let waits = a.borrow().search_timer.running();
        if waits {
            a.borrow().search_timer.stop();
            run_search(&ui, &a, &text);
        }
        choose_found(&ui, &a, ui.get_search_current(), true);
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_search_opened(move || {
        if let Some(ui) = w.upgrade() {
            // An edit from just before must not bring its results back.
            a.borrow().search_timer.stop();
            run_search(&ui, &a, "");
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_search_closed(move || {
        if let Some(ui) = w.upgrade() {
            map::view::light_found(&ui, &a, &[]);
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_search_edited(move |text| {
        let (w, a2) = (w.clone(), a.clone());
        a.borrow().search_timer.start(TimerMode::SingleShot, Duration::from_millis(40), move || {
            if let Some(ui) = w.upgrade() {
                run_search(&ui, &a2, &text);
            }
        });
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_export_csv(move || {
        let Some(ui) = w.upgrade() else { return };
        let Some(tree) = a.borrow().tree.clone() else {
            return;
        };
        ui.set_status("Exporting CSV…".into());
        let w2 = w.clone();
        let spawned = std::thread::Builder::new().name("export-csv".into()).spawn(move || {
            let msg = match export_csv(&tree) {
                Ok(p) => format!(
                    "Exported {} (and the extension list next to it)",
                    p.display()
                ),
                Err(e) => format!("Could not export CSV: {e}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w2.upgrade() {
                    ui.set_status(msg.into());
                }
            });
        });
        if let Err(e) = spawned {
            ui.set_status(format!("Could not export CSV: {e}").into());
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_scan_finished(move || {
        if let Some(ui) = w.upgrade() {
            finish_scan(&ui, &a);
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_row_clicked(move |index| {
        let Some(ui) = w.upgrade() else { return };
        let model = a.borrow().model.clone();
        let Some(entry) = model.entry(index as usize) else {
            return;
        };
        let is_dir = a
            .borrow()
            .tree
            .as_ref()
            .is_some_and(|t| t.node(entry.id).is_dir);
        model.select(Some(entry.id));
        if is_dir {
            model.toggle(index as usize);
            settle_rows(&a);
        }
        if ui.get_new_ui() {
            map::view::follow(&ui, &a, entry.id);
        } else if is_dir {
            set_focus(&ui, &a, entry.id, false);
        }
        analyze_actions::show_selection(&ui, &a);
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_treemap_resized(move || {
        let Some(ui) = w.upgrade() else { return };
        let scale = ui.window().scale_factor();
        let tw = (ui.get_treemap_width() * scale).round() as u32;
        let th = (ui.get_treemap_height() * scale).round() as u32;
        if tw == 0 || th == 0 {
            return;
        }
        // While a split handle is dragged, let Slint stretch the existing image smoothly at
        // 60+ FPS and only re-rasterize if the pointer pauses or when the drag ends.
        if ui.global::<Theme>().get_dragging() {
            let (w, a2) = (ui.as_weak(), a.clone());
            a.borrow().resize_timer.start(TimerMode::SingleShot, Duration::from_millis(120), move || {
                if let Some(ui) = w.upgrade() {
                    render_treemap(&ui, &a2, Zoom::None);
                }
            });
            return;
        }
        if a.borrow().last_treemap_size == (tw, th) {
            a.borrow().resize_timer.stop();
            return;
        }
        const MIN_WINDOW_INTERVAL: Duration = Duration::from_millis(32);
        let since = a.borrow().last_render.elapsed();
        if since < MIN_WINDOW_INTERVAL {
            let (w, a2) = (ui.as_weak(), a.clone());
            a.borrow().resize_timer.start(TimerMode::SingleShot, MIN_WINDOW_INTERVAL - since, move || {
                if let Some(ui) = w.upgrade() {
                    render_treemap(&ui, &a2, Zoom::None);
                }
            });
            return;
        }
        a.borrow().resize_timer.stop();
        render_treemap(&ui, &a, Zoom::None);
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_treemap_hover(move |x, y| {
        let Some(ui) = w.upgrade() else { return };
        let mut app = a.borrow_mut();
        let Some(tree) = app.tree.clone() else {
            return;
        };
        let hit = treemap::hit(&app.blocks, x * app.scale, y * app.scale).cloned();
        let hit_id = hit.as_ref().map(|b| b.node);
        if hit_id == app.last_hover {
            return;
        }
        app.last_hover = hit_id;
        match hit {
            Some(b) => {
                ui.set_hover_block(frac_of(
                    &b.rect,
                    ui.get_treemap_width() * app.scale,
                    ui.get_treemap_height() * app.scale,
                ));
                ui.set_has_hover_block(true);
                let node = tree.node(b.node);
                let name = tree.name(b.node);
                let kind = if node.is_dir {
                    format!("Folder · {} files", format::count(u64::from(node.files)))
                } else {
                    let bucket = lostbyte_core::tree::extension_of(name.as_ref()).map_or(Bucket::Other, bucket_for_ext);
                    let modified = rows::modified_text(node.modified, now_secs());
                    if modified.is_empty() {
                        bucket.label().to_string()
                    } else {
                        format!("{} · modified {modified}", bucket.label())
                    }
                };
                let [r, g, bl] = render::block_rgb_styled(&tree, &app.kinds, b.node, &app.style);
                ui.set_hover_name(name.as_ref().into());
                ui.set_hover_size(format::bytes(node.size).into());
                ui.set_hover_kind(kind.into());
                ui.set_hover_swatch(slint::Color::from_rgb_u8(r, g, bl));
            }
            None => {
                ui.set_has_hover_block(false);
                ui.set_hover_name(SharedString::default());
            }
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_treemap_left(move || {
        a.borrow_mut().last_hover = None;
        if let Some(ui) = w.upgrade() {
            ui.set_has_hover_block(false);
            ui.set_hover_name(SharedString::default());
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_treemap_clicked(move |x, y| {
        let Some(ui) = w.upgrade() else { return };
        enum Click {
            Zoom(NodeId, Option<Frac>),
            Select(NodeId),
        }
        let click = {
            let app = a.borrow();
            let Some(tree) = app.tree.as_ref() else {
                return;
            };
            treemap::hit(&app.blocks, x * app.scale, y * app.scale)
                .and_then(|b| render::child_of_focus(tree, app.focus, b.node))
                .map(|c| {
                    if tree.node(c).is_dir && !tree.children(c).is_empty() {
                        let from = app.blocks.iter().find(|b| b.node == c).map(|b| {
                            frac_of(
                                &b.rect,
                                ui.get_treemap_width() * app.scale,
                                ui.get_treemap_height() * app.scale,
                            )
                        });
                        Click::Zoom(c, from)
                    } else {
                        Click::Select(c)
                    }
                })
        };
        match click {
            Some(Click::Zoom(c, from)) => set_focus_zoom(&ui, &a, c, true, from.map_or(Zoom::None, Zoom::In)),
            Some(Click::Select(c)) => {
                let model = a.borrow().model.clone();
                if let Some(row) = model.reveal(c) {
                    ui.invoke_scroll_to_row(row as i32);
                }
                lists::select_only(lists::TREE, u64::from(c));
            }
            None => {}
        }
    });

    let (w, a) = (ui.as_weak(), app.clone());
    ui.on_go_up(move || {
        let Some(ui) = w.upgrade() else { return };
        let parent = {
            let app = a.borrow();
            let Some(tree) = app.tree.as_ref() else {
                return;
            };
            tree.ancestors(app.focus).next().map(|p| (p, app.focus))
        };
        if let Some((p, from)) = parent {
            set_focus_zoom(&ui, &a, p, true, Zoom::Out(from));
        }
    });
}

/// Result `i` was clicked, or Enter pressed on it (`enter`): runs the typed command on it (Enter:
/// on all it found, when it is for all), or shows it when there is none.
fn choose_found(ui: &AppWindow, app: &Shared, i: i32, enter: bool) {
    let (id, command) = {
        let a = app.borrow();
        (a.found.get(i as usize).copied(), a.command.clone())
    };
    let Some(id) = id else { return };
    let Some((command, all)) = command else { return find(ui, app, id) };
    let ids = all.filter(|_| enter).unwrap_or_else(|| vec![id]);
    let items: Vec<lists::Item> = ids.iter().filter_map(|&id| analyze_lists::item_of(app, id)).collect();
    // Later: the popup is still closing, and a question opens in its place.
    Timer::single_shot(Duration::ZERO, move || lists::run_command(command.verb.action(), &items));
}

/// Runs the search box's query over the scan and shows the best matches, or what a typed command
/// would act on.
fn run_search(ui: &AppWindow, app: &Shared, text: &str) {
    let (tree, show) = {
        let a = app.borrow();
        (a.tree.clone(), a.style.show_hidden)
    };
    let Some(tree) = tree else { return };
    // A file really called "scan 001.pdf" is looked for, not scanned.
    let command = commands::parse(text).filter(|_| finder::search(&tree, text, 1, show).is_empty());
    if let Some(cmd) = command {
        let selected = lists::selection(lists::TREE).iter().filter_map(|i| NodeId::try_from(i.key).ok()).collect();
        let labels = app.borrow().labels.clone();
        let mut found = commands::look(&tree, &labels, &cmd, selected, show);
        let all = found.all.then(|| found.ids.clone());
        found.ids.truncate(finder::MATCHES);
        show_found(ui, app, &tree, &found.ids);
        map::view::light_found(ui, app, &found.ids);
        ui.set_search_current(0);
        ui.set_search_note(found.note.into());
        let mut a = app.borrow_mut();
        a.found = found.ids;
        a.command = Some((cmd, all));
        return;
    }
    let text = text.trim().trim_matches('"');
    let ids = finder::search(&tree, text, finder::MATCHES, show);
    let note = if text.is_empty() {
        commands::HINT.to_string()
    } else if text.trim().chars().count() < finder::MIN_QUERY {
        "Type at least two letters of a file or folder name.".to_string()
    } else if ids.is_empty() {
        format!("Nothing in this scan is called “{}”.", text.trim())
    } else {
        String::new()
    };
    show_found(ui, app, &tree, &ids);
    map::view::light_found(ui, app, &ids);
    ui.set_search_current(0);
    ui.set_search_note(note.into());
    let mut a = app.borrow_mut();
    a.found = ids;
    a.command = None;
}

/// Lists `ids` as the search results.
fn show_found(ui: &AppWindow, app: &Shared, tree: &Tree, ids: &[NodeId]) {
    let kinds = app.borrow().kinds.clone();
    let items: Vec<FileItem> = ids.iter().map(|&id| finder::item(tree, &kinds, id)).collect();
    ui.set_search_results(ModelRc::new(VecModel::from(items)));
}

/// Hands the scan thread's result to the UI thread.
fn deliver(ui: &AppWindow, app: &Shared) -> impl FnOnce(Outcome) + Send + use<> {
    let inbox = app.borrow().inbox.clone();
    let weak = ui.as_weak();
    move |outcome: Outcome| {
        *inbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_scan_finished();
            }
        });
    }
}

/// Shows the saved result of the last scan of `path` (if any) through the normal finish path.
fn load_cached(ui: &AppWindow, app: &Shared, path: &str) {
    let _ = scan_task::spawn_cached(PathBuf::from(path.trim()), deliver(ui, app));
}

/// Folder for exports: Documents if it exists, else the home folder, else the temp folder.
fn export_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    match home {
        Some(h) if h.join("Documents").is_dir() => h.join("Documents"),
        Some(h) => h,
        None => std::env::temp_dir(),
    }
}

/// File-name-safe stem for an export of `root_path` made at `now`, e.g. "LostByte C 2026-12-18 1504".
fn export_stem(root_path: &str, now: i64) -> String {
    let place: String = root_path
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let when = lostbyte_core::export::iso8601_utc(now)
        .map(|t| {
            t.chars()
                .take(16)
                .collect::<String>()
                .replace('T', " ")
                .replace(':', "")
        })
        .unwrap_or_default();
    format!("LostByte {place} {when}").trim().to_string()
}

/// Writes the whole tree and the extension list as CSV files next to each other.
fn export_csv(tree: &Tree) -> std::io::Result<PathBuf> {
    use std::io::BufWriter;
    let dir = export_dir();
    let stem = export_stem(&tree.path(tree.root()), now_secs());
    let main = dir.join(format!("{stem}.csv"));
    let exts = dir.join(format!("{stem} extensions.csv"));
    lostbyte_core::export::export_csv(
        tree,
        BufWriter::new(std::fs::File::create(&main)?),
        &lostbyte_core::export::ExportOptions::default(),
    )?;
    lostbyte_core::export::export_extensions_csv(
        tree,
        BufWriter::new(std::fs::File::create(&exts)?),
    )?;
    Ok(main)
}

fn start_scan(ui: &AppWindow, app: &Shared, path: &str) {
    let path = path.trim().to_string();
    if path.is_empty() || app.borrow().running.is_some() {
        return;
    }
    lists::close_scan_menu(ui);
    // Free the previous tree first: on a big drive it can be hundreds of MB.
    {
        let mut a = app.borrow_mut();
        a.tree = None;
        a.kinds = Rc::default();
        a.labels = Arc::default();
        a.blocks.clear();
        a.map.forget();
        a.biggest.clear();
        a.biggest_visible.clear();
        a.biggest_all.clear();
        a.visible_sizes = None;
        a.has_hidden = false;
        a.breakdown.clear();
        a.last_treemap_size = (0, 0);
        a.found.clear();
        a.command = None;
        a.model.set_tree(None, Rc::default(), Arc::default());
    }
    let biggest = app.borrow().biggest_model.clone();
    biggest.set_vec(Vec::new());
    lists::clear(lists::BIGGEST);
    lists::clear(lists::TREE);
    ui.set_search_results(ModelRc::default());
    ui.set_treemap_labels(ModelRc::default());
    shrink_view::on_tree(ui, None, None);
    history_view::on_tree(ui, None);
    temp_files_view::on_tree(ui, None);
    analyze_actions::show_selection(ui, app);
    ui.set_treemap_image(Image::default());
    ui.set_types(ModelRc::default());
    ui.set_kinds(ModelRc::default());
    ui.set_focus_path(SharedString::default());
    ui.set_treemap_info(SharedString::default());
    ui.set_volume_text(SharedString::default());
    ui.set_scanned_text(SharedString::default());
    ui.set_capacity(ModelRc::default());
    ui.set_has_tree(false);
    ui.set_can_go_up(false);

    let running = match scan_task::spawn(PathBuf::from(&path), deliver(ui, app)) {
        Ok(r) => r,
        Err(e) => {
            ui.set_status(format!("Could not start the scan: {e}").into());
            return;
        }
    };

    ui.set_scanning(true);
    ui.set_status(format!("Scanning {path} ...").into());
    let progress = running.progress.clone();
    let started = running.started;
    let weak = ui.as_weak();
    let mut a = app.borrow_mut();
    a.progress_timer
        .start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if let Some(ui) = weak.upgrade() {
                let found = progress.found.load(Ordering::Relaxed);
                ui.set_status(
                    format!(
                        "Scanning {path} ...   {} entries found   {:.1} s",
                        format::count(found),
                        started.elapsed().as_secs_f64()
                    )
                    .into(),
                );
            }
        });
    a.running = Some(running);
}

fn finish_scan(ui: &AppWindow, app: &Shared) {
    let outcome = {
        let mut a = app.borrow_mut();
        let Some(outcome) = a.inbox.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        // A saved result that arrives after a real scan started or finished is stale: drop it.
        if outcome.cached_at.is_some() && (a.running.is_some() || a.tree.is_some()) {
            return;
        }
        a.progress_timer.stop();
        a.running = None;
        outcome
    };
    ui.set_scanning(false);

    let timed = match outcome.result {
        Ok(t) => t,
        Err(e) => {
            ui.set_status(format!("Scan failed: {e}").into());
            return;
        }
    };
    let derived = outcome.derived;
    let tree = Arc::new(timed.result.tree);
    let root = tree.root();
    let mut status = format!(
        "{} files · {} folders · scanned in {:.2} s by {}",
        format::count(if tree.is_empty() {
            0
        } else {
            u64::from(tree.node(root).files)
        }),
        format::count(tree.len().saturating_sub(if tree.is_empty() {
            0
        } else {
            u64::from(tree.node(root).files) as usize
        }) as u64),
        timed.elapsed.as_secs_f64(),
        timed.result.method.label(),
    );
    if timed.result.skipped > 0 {
        status.push_str(&format!(
            " · {} unreadable",
            format::count(timed.result.skipped)
        ));
    }
    if let Some(note) = &timed.fast_scan_note {
        status.push_str(&format!(" · fast scan not used: {note}"));
    }
    if let Some(note) = &outcome.note {
        status.push_str(&format!(" · {note}"));
    }
    if let Some(at) = outcome.cached_at {
        status = format!(
            "Last scan, from {} · press Scan to update · {status}",
            rows::modified_text(at, now_secs())
        );
    }
    if !ui.get_new_ui() {
        status.push_str(&format!(
            " · memory {} · types {:.0} ms · labels {:.0} ms{}",
            format::bytes(tree.approx_bytes() as u64),
            derived.breakdown_ms,
            derived.labels_timing.ms,
            if derived.labels_timing.from_cache { " (saved)" } else { "" },
        ));
    }
    ui.set_status(status.into());

    {
        let mut a = app.borrow_mut();
        a.hold(tree.clone(), derived);
        a.model.set_tree(Some(tree), a.kinds.clone(), a.labels.clone());
        a.focus = root;
        ui.set_has_tree(a.tree.is_some());
    }
    show_volume(ui, app);
    show_kinds(ui, app);
    let (tree, labels) = {
        let a = app.borrow();
        (a.tree.clone(), Some(a.labels.clone()))
    };
    if let Some(t) = &tree {
        let show = app.borrow().style.show_hidden;
        show_biggest(app, t, show);
    }
    ui.set_search_note("Type at least two letters of a file or folder name.".into());
    shrink_view::on_tree(ui, tree.clone(), labels);
    history_view::on_tree(ui, tree.clone());
    temp_files_view::on_tree(ui, tree);
    set_focus(ui, app, root, false);
    trim_memory();
    demo_select(ui, app);
    after_delete::catch_up(ui, app);
}

/// The drive's used and free space, and the bar of what the scan found on it.
fn show_volume(ui: &AppWindow, app: &Shared) {
    let a = app.borrow();
    let (scanned, path) = a.tree.as_ref().map_or_else(Default::default, |t| (t.node(t.root()).size, t.path(t.root())));
    let (volume_text, scanned_text, capacity) = volume_summary(&a.breakdown, scanned, &path);
    ui.set_volume_text(volume_text.into());
    ui.set_scanned_text(scanned_text.into());
    ui.set_place_size(if a.tree.is_some() { format::bytes(scanned).into() } else { Default::default() });
    ui.set_capacity(ModelRc::new(VecModel::from(capacity)));
}

/// The window turned light or dark: everything that shows kinds of files gets their new colors.
fn show_kind_colors(ui: &AppWindow, app: &Shared) {
    let (model, tree, show_hidden) = {
        let a = app.borrow();
        (a.model.clone(), a.tree.clone(), a.style.show_hidden)
    };
    model.recolor();
    let Some(tree) = tree else { return };
    fill_biggest(app, &tree, show_hidden);
    show_volume(ui, app);
    show_kinds(ui, app);
}

/// The By kind card and the hidden total.
fn show_kinds(ui: &AppWindow, app: &Shared) {
    let a = app.borrow();
    let (types, kinds) = type_rows(&a.breakdown);
    ui.set_types(ModelRc::new(VecModel::from(types)));
    ui.set_kinds(ModelRc::new(VecModel::from(kinds)));
    ui.set_hidden_text(if a.hidden_bytes > 0 { format::bytes(a.hidden_bytes).into() } else { Default::default() });
}

/// Asks the Windows heap and OS memory manager to compact freed blocks and trim the working set.
#[cfg(windows)]
pub(crate) fn trim_memory() {
    unsafe extern "system" {
        fn GetProcessHeap() -> *mut std::ffi::c_void;
        fn HeapCompact(heap: *mut std::ffi::c_void, flags: u32) -> usize;
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessWorkingSetSize(
            process: *mut std::ffi::c_void,
            min_ws: usize,
            max_ws: usize,
        ) -> i32;
    }
    // SAFETY: standard Win32 process heap & working-set trim calls on the current process.
    unsafe {
        let heap = GetProcessHeap();
        if !heap.is_null() {
            let _ = HeapCompact(heap, 0);
        }
        let proc = GetCurrentProcess();
        if !proc.is_null() {
            let _ = SetProcessWorkingSetSize(proc, usize::MAX, usize::MAX);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn trim_memory() {}

/// Screenshot hook: `LOSTBYTE_SELECT=<path below the scanned root, e.g. Windows\System32>`
/// selects and reveals that item after a scan; with `LOSTBYTE_SELECT_RECYCLE=1` it also asks to
/// move it to the Recycle Bin (opens the confirmation, nothing is moved without a click).
fn demo_select(ui: &AppWindow, app: &Shared) {
    let Ok(rel) = std::env::var("LOSTBYTE_SELECT") else { return };
    let id = {
        let a = app.borrow();
        let Some(tree) = a.tree.as_ref() else { return };
        let mut at = tree.root();
        for part in rel.split(['\\', '/']).filter(|p| !p.is_empty()) {
            match tree.children(at).find(|&c| tree.name(c).eq_ignore_ascii_case(part)) {
                Some(c) => at = c,
                None => return,
            }
        }
        at
    };
    set_focus(ui, app, id, true);
    if std::env::var("LOSTBYTE_SELECT_RECYCLE").as_deref() == Ok("1") {
        ui.invoke_selection_recycle();
    }
}

/// Makes `id` the treemap's focus and the selected tree row; optionally opens the tree to it.
fn set_focus(ui: &AppWindow, app: &Shared, id: NodeId, reveal: bool) {
    set_focus_zoom(ui, app, id, reveal, Zoom::None);
}

fn set_focus_zoom(ui: &AppWindow, app: &Shared, id: NodeId, reveal: bool, zoom: Zoom) {
    if ui.get_new_ui() {
        map::view::show_folder(ui, app, id, zoom);
        return;
    }
    let model = {
        let mut a = app.borrow_mut();
        a.focus = id;
        a.model.clone()
    };
    model.select(Some(id));
    if reveal && let Some(row) = model.reveal(id) {
        ui.invoke_scroll_to_row(row as i32);
    }
    lists::select_only(lists::TREE, u64::from(id));
    render_treemap(ui, app, zoom);
    analyze_actions::show_selection(ui, app);
}

fn frac_of(r: &treemap::Rect, w: f32, h: f32) -> Frac {
    let (w, h) = (w.max(1.0), h.max(1.0));
    Frac {
        l: r.x / w,
        t: r.y / h,
        w: r.w / w,
        h: r.h / h,
    }
}

fn ease_out_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t)
}

fn start_zoom(ui: &AppWindow, app: &mut App, from: Frac, out: bool) {
    // The map moves further, so it takes longer and slows down more softly.
    let calm = ui.get_new_ui();
    let duration = if calm { 300.0 } else { 150.0 } * app.motion;
    if duration < 1.0 {
        ui.set_treemap_prev(Image::default());
        return;
    }
    ui.set_zoom_from(from);
    ui.set_zoom_out(out);
    ui.set_zoom_t(0.0);
    ui.set_has_hover_block(false);
    let started = Instant::now();
    let w = ui.as_weak();
    let timer = Rc::downgrade(&app.zoom_timer);
    app.zoom_timer
        .start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(ui) = w.upgrade() else { return };
            let t = started.elapsed().as_secs_f32() * 1000.0 / duration;
            if t >= 1.0 {
                ui.set_zoom_t(1.0);
                ui.set_treemap_prev(Image::default());
                if let Some(t) = timer.upgrade() {
                    t.stop();
                }
            } else {
                ui.set_zoom_t(if calm { 1.0 - (1.0 - t).powi(4) } else { ease_out_quad(t) });
            }
        });
}

fn render_treemap(ui: &AppWindow, app: &Shared, zoom: Zoom) {
    let mut a = app.borrow_mut();
    a.last_hover = None;
    if zoom == Zoom::None && a.zoom_timer.running() {
        a.zoom_timer.stop();
        ui.set_zoom_t(1.0);
        ui.set_treemap_prev(Image::default());
    }
    let Some(tree) = a.tree.clone() else {
        a.blocks.clear();
        a.map.forget();
        ui.set_treemap_image(Image::default());
        ui.set_treemap_prev(Image::default());
        ui.set_treemap_labels(ModelRc::default());
        return;
    };
    let scale = ui.window().scale_factor();
    let w = (ui.get_treemap_width() * scale).round() as u32;
    let h = (ui.get_treemap_height() * scale).round() as u32;
    ui.set_focus_path(tree.path(a.focus).into());
    ui.set_can_go_up(a.focus != tree.root());
    if w == 0 || h == 0 {
        return;
    }
    let t = Instant::now();
    let kinds = a.kinds.clone();
    let style = render::Style {
        header: (ui.get_frame_header() * scale).round(),
        show_hidden: a.style.show_hidden || !a.has_hidden,
        ..a.style
    };
    let parts = if ui.get_new_ui() { a.map.lights(&tree) } else { Default::default() };
    let found = a.map.found.clone();
    let vis = a.visible_sizes.as_deref().map(Vec::as_slice);
    let (buffer, blocks, framed) = if ui.get_new_ui() {
        let vis = vis.filter(|_| !style.show_hidden);
        let look = map::Look::with(&settings::current(), now_secs());
        let lit = map::Lit { lens: a.map.lens, parts: &parts, found: found.as_deref() };
        let drawn = map::draw(&tree, &kinds, a.focus, w, h, scale, &look, vis, lit);
        let image = map::paint(&drawn.blocks, &drawn.coats, w, h, scale, &look, 1.0);
        ui.set_map_lines(ModelRc::new(VecModel::from(drawn.lines.into_iter().map(map_line).collect::<Vec<_>>())));
        a.map.blocks = drawn.blocks;
        a.map.coats = drawn.coats;
        (image, Vec::new(), Vec::new())
    } else {
        render::render_with_vis(&tree, &kinds, a.focus, w, h, &style, vis)
    };
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    a.last_render = Instant::now();
    a.last_treemap_size = (w, h);
    let labels: Vec<TmLabel> = framed
        .iter()
        .map(|&i| {
            let b = &blocks[i];
            let f = frac_of(&b.rect, w as f32, h as f32);
            let node = tree.node(b.node);
            TmLabel {
                l: f.l,
                t: f.t,
                w: f.w,
                text: format!("{}  {}", tree.name(b.node), format::bytes(node.size)).into(),
            }
        })
        .collect();
    ui.set_treemap_labels(ModelRc::new(VecModel::from(labels)));
    if zoom != Zoom::None {
        ui.set_treemap_prev(ui.get_treemap_image());
    }
    ui.set_treemap_image(Image::from_rgba8(buffer));
    match zoom {
        Zoom::None => {}
        Zoom::In(from) => start_zoom(ui, &mut a, from, false),
        Zoom::Out(child) => {
            let to = if ui.get_new_ui() {
                map::moves::block_near(&tree, &a.map.blocks, child).map(|i| a.map.blocks[i].rect)
            } else {
                blocks.iter().find(|b| b.node == child).map(|b| b.rect)
            };
            let to = to.map(|r| frac_of(&r, w as f32, h as f32));
            match to {
                Some(to) => start_zoom(ui, &mut a, to, true),
                None => ui.set_treemap_prev(Image::default()),
            }
        }
    }
    ui.set_treemap_info(
        format!(
            "{} blocks · drawn in {ms:.0} ms",
            format::count(blocks.len() as u64)
        )
        .into(),
    );
    a.blocks = blocks;
    a.scale = scale;
    drop(a);
    if ui.get_new_ui() {
        map::view::laid_out(ui, app);
    }
}

fn map_line(l: map::Line) -> MapLine {
    MapLine {
        x: l.x,
        y: l.y,
        w: l.w,
        text: l.text.into(),
        size: l.size,
        face: l.face as i32,
        weight: l.weight,
        on: l.on as i32,
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Drive bar texts and capacity segments: used space of the volume split by kind (shares of the
/// volume total), plus one grey segment for used space outside the scanned folder.
fn volume_summary(
    breakdown: &[(String, u64, u64)],
    scanned: u64,
    root_path: &str,
) -> (String, String, Vec<CapSeg>) {
    let (volume, scanned_text, rows) = volume_rows(breakdown, scanned, root_path);
    let mut start = 0.0;
    let segs = rows
        .into_iter()
        .map(|r| {
            let seg = CapSeg {
                start,
                share: r.share,
                color: r.color,
                label: r.label,
            };
            start += r.share;
            seg
        })
        .collect();
    (volume, scanned_text, segs)
}

fn volume_rows(
    breakdown: &[(String, u64, u64)],
    scanned: u64,
    root_path: &str,
) -> (String, String, Vec<TypeRow>) {
    let kinds = kind_totals(breakdown);
    let Some((free, total)) =
        shrink_view::space::free_and_total(std::path::Path::new(root_path)).filter(|&(_, t)| t > 0)
    else {
        // Volume size unknown: scale the bar to the scan itself.
        let total = scanned.max(1);
        let segs = kinds
            .iter()
            .map(|&(b, size, count)| kind_row(b, size, count, size as f64 / total as f64))
            .collect();
        return (
            format!("{} scanned", format::bytes(scanned)),
            String::new(),
            segs,
        );
    };
    let used = total.saturating_sub(free);
    let whole_drive = lostbyte_core::scan::mft::drive_root_letter(std::path::Path::new(root_path)).is_some();
    if !whole_drive {
        let denom = scanned.max(1) as f64;
        let segs: Vec<TypeRow> = kinds
            .iter()
            .map(|&(b, size, count)| kind_row(b, size, count, size as f64 / denom))
            .collect();
        return (
            format!("{} in {root_path}", format::bytes(scanned)),
            format!("{} free of {} on drive", format::bytes(free), format::bytes(total)),
            segs,
        );
    }
    let mut segs: Vec<TypeRow> = kinds
        .iter()
        .map(|&(b, size, count)| kind_row(b, size, count, size as f64 / total as f64))
        .collect();
    let outside = used.saturating_sub(scanned);
    if outside > 0 {
        segs.push(TypeRow {
            label: "Outside this scan".into(),
            size: format::bytes(outside).into(),
            count: SharedString::default(),
            share: (outside as f64 / total as f64) as f32,
            color: slint::Color::from_rgb_u8(58, 61, 69),
        });
    }
    let volume = format!(
        "{} used of {} · {} free",
        format::bytes(used),
        format::bytes(total),
        format::bytes(free)
    );
    let scanned_text = if outside > total / 100 {
        format!("{} in {root_path}", format::bytes(scanned))
    } else {
        String::new()
    };
    (volume, scanned_text, segs)
}

/// Size and file count per kind, biggest first, empty kinds left out.
fn kind_totals(breakdown: &[(String, u64, u64)]) -> Vec<(Bucket, u64, u64)> {
    let mut per_bucket: HashMap<Bucket, (u64, u64)> = HashMap::new();
    for (ext, size, count) in breakdown {
        let bucket = if ext == "(none)" {
            Bucket::Other
        } else {
            bucket_for_ext(ext)
        };
        let e = per_bucket.entry(bucket).or_default();
        e.0 += size;
        e.1 += count;
    }
    let mut buckets: Vec<_> = per_bucket
        .into_iter()
        .filter(|(_, (s, _))| *s > 0)
        .map(|(b, (s, c))| (b, s, c))
        .collect();
    buckets.sort_unstable_by_key(|b| std::cmp::Reverse(b.1));
    buckets
}

fn bucket_color(b: Bucket) -> slint::Color {
    let [r, g, bl] = b.rgb();
    slint::Color::from_rgb_u8(r, g, bl)
}

fn kind_row(bucket: Bucket, size: u64, count: u64, share: f64) -> TypeRow {
    TypeRow {
        label: bucket.label().into(),
        size: format::bytes(size).into(),
        count: format!("{} files", format::count(count)).into(),
        share: share as f32,
        color: bucket_color(bucket),
    }
}

/// Rows for the "Top 10 extensions" and "By kind" panels.
fn type_rows(breakdown: &[(String, u64, u64)]) -> (Vec<TypeRow>, Vec<TypeRow>) {
    let total: u64 = breakdown.iter().map(|e| e.1).sum();
    let share = |size: u64| {
        if total == 0 {
            0.0
        } else {
            (size as f64 / total as f64) as f32
        }
    };

    let types = breakdown
        .iter()
        .take(10)
        .map(|(ext, size, count)| {
            let bucket = if ext == "(none)" {
                Bucket::Other
            } else {
                bucket_for_ext(ext)
            };
            TypeRow {
                label: if ext == "(none)" {
                    "(no extension)".into()
                } else {
                    format!(".{ext}").into()
                },
                size: format::bytes(*size).into(),
                count: format!("{} files", format::count(*count)).into(),
                share: share(*size),
                // Same color as the treemap: unknown extensions get their own hue.
                color: if bucket == Bucket::Other && ext != "(none)" {
                    let [r, g, b] = crate::filetype::ext_rgb(ext);
                    slint::Color::from_rgb_u8(r, g, b)
                } else {
                    bucket_color(bucket)
                },
            }
        })
        .collect();

    let kinds = kind_totals(breakdown)
        .into_iter()
        .map(|(bucket, size, count)| kind_row(bucket, size, count, share(size) as f64))
        .collect();
    (types, kinds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_stem_is_file_name_safe() {
        assert_eq!(
            export_stem("C:\\", 1_797_600_000),
            "LostByte C 2026-12-18 1320"
        );
        assert_eq!(
            export_stem("/tmp/a b", 86_400),
            "LostByte tmp a b 1970-01-02 0000"
        );
    }

    #[test]
    fn type_rows_group_by_kind() {
        let breakdown = vec![
            ("mp4".to_string(), 600, 2),
            ("mkv".to_string(), 200, 1),
            ("jpg".to_string(), 150, 30),
            ("(none)".to_string(), 50, 5),
        ];
        let (types, kinds) = type_rows(&breakdown);
        assert_eq!(types.len(), 4);
        assert_eq!(types[0].label.as_str(), ".mp4");
        assert_eq!(types[3].label.as_str(), "(no extension)");
        assert_eq!(kinds.len(), 3);
        assert_eq!(kinds[0].label.as_str(), "Video");
        assert_eq!(kinds[0].count.as_str(), "3 files");
        assert!((kinds[0].share - 0.8).abs() < 1e-6);
        assert_eq!(kinds[2].label.as_str(), "Other");
    }

    #[test]
    #[ignore]
    fn perf_benchmark() {
        use std::time::Instant;
        let t_load = Instant::now();
        let c_path = PathBuf::from(r"C:\");
        let d_path = PathBuf::from(r"D:\");
        let (c_res, d_res) = rayon::join(
            || lostbyte_core::cache::load_result(&c_path).ok().flatten(),
            || lostbyte_core::cache::load_result(&d_path).ok().flatten(),
        );
        let (tree, focus_c, label_path) = match (c_res, d_res) {
            (Some((c, _)), Some((d, _))) => {
                let tree = Tree::combine(r"C:\; D:\", vec![c.tree, d.tree]);
                let focus_c = tree
                    .children(tree.root())
                    .find(|&id| tree.name(id).eq_ignore_ascii_case(r"C:\"))
                    .unwrap_or(tree.root());
                (tree, focus_c, PathBuf::from(r"C:\; D:\"))
            }
            (Some((c, _)), None) => {
                let r = c.tree.root();
                (c.tree, r, c_path)
            }
            _ => {
                let mut entries = vec![lostbyte_core::tree::RawEntry {
                    name: r"C:\".into(),
                    parent: lostbyte_core::tree::NO_PARENT,
                    size: 0,
                    is_dir: true,
                    hidden: false,
                    modified: 0,
                }];
                for d in 0..30u32 {
                    let did = entries.len() as NodeId;
                    entries.push(lostbyte_core::tree::RawEntry {
                        name: format!("Folder{d}").into(),
                        parent: 0,
                        size: 0,
                        is_dir: true,
                        hidden: d % 5 == 0,
                        modified: 1_700_000_000,
                    });
                    for f in 0..6_500u32 {
                        entries.push(lostbyte_core::tree::RawEntry {
                            name: format!("file_{d}_{f}.{}", ["mp4", "jpg", "dll", "json", "pdf", "bin"][(f % 6) as usize]).into(),
                            parent: did,
                            size: (u64::from(f) + 1) * 4096,
                            is_dir: false,
                            hidden: f % 17 == 0,
                            modified: 1_700_000_000,
                        });
                    }
                }
                let tree = Tree::build(entries, 0);
                let r = tree.root();
                (tree, r, PathBuf::from(r"C:\"))
            }
        };
        let cache_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let breakdown = tree.extension_breakdown();
        let extension_breakdown_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let kinds = filetype::folder_kinds(&tree);
        let folder_kinds_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let hidden = tree.hidden_total();
        let hidden_total_ms = t.elapsed().as_secs_f64() * 1000.0;

        let vis = lostbyte_core::treemap::visible_sizes(&tree, tree.root());
        let style_off = render::Style {
            header: 22.0,
            show_hidden: false,
            ..render::Style::default()
        };
        let t = Instant::now();
        let (_buf_off, blocks_off, _) = render::render_with_vis(&tree, &kinds, focus_c, 1060, 640, &style_off, Some(&vis));
        let treemap_hidden_off_ms = t.elapsed().as_secs_f64() * 1000.0;

        let style_on = render::Style {
            header: 22.0,
            show_hidden: true,
            ..render::Style::default()
        };
        let t = Instant::now();
        let (_buf_on, blocks_on, _) = render::render(&tree, &kinds, focus_c, 1060, 640, &style_on);
        let treemap_hidden_on_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let found = finder::search(&tree, "system", 12, false);
        let search_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let biggest = finder::biggest_files(&tree, 60, false);
        let biggest_ms = t.elapsed().as_secs_f64() * 1000.0;

        let (labels, _) = lostbyte_core::classify::store::label_with_cache(
            &tree,
            &label_path,
            &lostbyte_core::cache::default_dir(),
        );
        let opts = shrink_view::options::Options::default();
        let t = Instant::now();
        let collected = shrink_view::plan::collect(&tree, &labels, &opts);
        let shrink_collect_ms = t.elapsed().as_secs_f64() * 1000.0;

        let elevated = lostbyte_core::elevation::is_elevated();
        let now = std::time::SystemTime::now();
        let temp_jobs: Vec<(PathBuf, Option<Duration>)> = temp_files_view::temp::Place::ALL
            .iter()
            .filter(|p| !(p.needs_admin() && !elevated))
            .filter_map(|&p| Some((temp_files_view::temp::path_of(p)?, p.keep_newer_than())))
            .collect();
        let t = Instant::now();
        use rayon::prelude::*;
        let temp_files: u64 = temp_jobs
            .par_iter()
            .filter_map(|(p, keep)| temp_files_view::temp::measure(p, *keep, now).ok())
            .map(|s| s.files)
            .sum();
        let temp_measure_ms = t.elapsed().as_secs_f64() * 1000.0;

        println!("=== PERF BENCHMARK (nodes={}, exts={}, hidden_files={}) ===", tree.len(), breakdown.len(), hidden.0);
        println!("cache_load_ms={cache_load_ms:.2}");
        println!("extension_breakdown_ms={extension_breakdown_ms:.2}");
        println!("folder_kinds_ms={folder_kinds_ms:.2}");
        println!("hidden_total_ms={hidden_total_ms:.2}");
        println!("treemap_hidden_off_ms={treemap_hidden_off_ms:.2} (blocks={})", blocks_off.len());
        println!("treemap_hidden_on_ms={treemap_hidden_on_ms:.2} (blocks={})", blocks_on.len());
        println!("search_ms={search_ms:.2} (hits={})", found.len());
        println!("biggest_ms={biggest_ms:.2} (hits={})", biggest.len());
        println!("shrink_collect_ms={shrink_collect_ms:.2} (files={})", collected.total_files());
        println!("temp_measure_ms={temp_measure_ms:.2} (places={}, files={temp_files})", temp_jobs.len());
    }
}
