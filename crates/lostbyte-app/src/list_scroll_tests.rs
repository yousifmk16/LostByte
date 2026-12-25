//! Selecting several rows must never stop the list from scrolling: drives the real window with
//! pointer, wheel and key events on the History list, with a stand-in for its rows.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent, update_timers_and_animations};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, PlatformError, SharedString, VecModel};

use crate::lists::{self, FileList, HISTORY, Item};
use crate::selection::Selection;
use crate::{AppWindow, FileItem, HistoryRow, HistoryState};

const ROWS: usize = 200;
/// A point on a row of the list, and one under its last visible row.
const ON_LIST: f32 = 400.0;
const UNDER_LIST: f32 = 795.0;

struct TestPlatform {
    window: Rc<MinimalSoftwareWindow>,
    now: Rc<Cell<u64>>,
}

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.now.get())
    }
}

struct Rows;

impl FileList for Rows {
    fn keys(&self) -> Vec<u64> {
        (0..ROWS as u64).collect()
    }

    fn item(&self, row: usize) -> Option<Item> {
        Some(Item { key: row as u64, path: PathBuf::from(format!("{row}")), size: 1, is_dir: false })
    }

    fn show(&self, _: &Selection<u64>) {}
}

pub struct Page {
    pub ui: AppWindow,
    now: Rc<Cell<u64>>,
}

impl Page {
    /// The window, not shown yet.
    pub fn empty() -> Page {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let now = Rc::new(Cell::new(0));
        slint::platform::set_platform(Box::new(TestPlatform { window: window.clone(), now: now.clone() })).unwrap();
        let ui = AppWindow::new().unwrap();
        window.set_size(PhysicalSize::new(1200, 800));
        Page { ui, now }
    }

    fn open() -> Page {
        let page = Page::empty();
        let ui = &page.ui;
        lists::connect(ui);
        lists::register(HISTORY, Rc::new(Rows));
        let state = ui.global::<HistoryState>();
        state.set_loaded(true);
        state.set_total_count(ROWS as i32);
        state.set_rows(ModelRc::new(VecModel::from(vec![HistoryRow::default(); ROWS])));
        ui.set_page(3);
        ui.show().unwrap();
        page.wait(2000);
        page
    }

    /// Lets timers, animations and change handlers run.
    pub fn wait(&self, ms: u64) {
        for _ in 0..ms.div_ceil(20) {
            self.now.set(self.now.get() + 20);
            update_timers_and_animations();
            // Brings the rows in view into being, as drawing does.
            let _ = self.ui.window().take_snapshot();
        }
    }

    fn send(&self, e: WindowEvent) {
        self.ui.window().dispatch_event(e);
        self.wait(20);
    }

    fn at(y: f32) -> LogicalPosition {
        LogicalPosition::new(300.0, y)
    }

    fn press(&self, y: f32) {
        self.send(WindowEvent::PointerMoved { position: Self::at(y) });
        self.send(WindowEvent::PointerPressed { position: Self::at(y), button: PointerEventButton::Left });
    }

    /// The window's own events reach `lists` before Slint sees them.
    fn move_to(&self, y: f32) {
        lists::pointer_moved(y);
        self.send(WindowEvent::PointerMoved { position: Self::at(y) });
    }

    fn release(&self, y: f32) {
        lists::pointer_released();
        self.send(WindowEvent::PointerReleased { position: Self::at(y), button: PointerEventButton::Left });
    }

    pub fn wheel_down(&self, y: f32) {
        self.send(WindowEvent::PointerScrolled { position: Self::at(y), delta_x: 0.0, delta_y: -240.0 });
        self.wait(1000);
    }

    /// Clicks and tells which row was there.
    fn click(&self, y: f32) -> u64 {
        self.click_in(HISTORY, y)
    }

    pub fn click_in(&self, list: i32, y: f32) -> u64 {
        self.press(y);
        self.release(y);
        self.wait(1000);
        let picked = lists::selection(list);
        assert_eq!(picked.len(), 1, "a click selects one row");
        picked[0].key
    }

    pub fn hold(&self, key: Key) {
        self.send(WindowEvent::KeyPressed { text: SharedString::from(key) });
    }

    pub fn let_go(&self, key: Key) {
        self.send(WindowEvent::KeyReleased { text: SharedString::from(key) });
    }
}

#[test]
fn wheel_scrolls_while_shift_is_held() {
    let p = Page::open();
    let before = p.click(ON_LIST);
    p.hold(Key::Shift);
    p.wheel_down(ON_LIST);
    p.let_go(Key::Shift);
    assert!(p.click(ON_LIST) > before);
}

#[test]
fn wheel_scrolls_and_selects_while_dragging() {
    let p = Page::open();
    p.press(ON_LIST);
    p.move_to(ON_LIST + 60.0);
    let before = lists::selected_count(HISTORY);
    assert!(before > 1);
    p.wheel_down(ON_LIST + 60.0);
    let after = lists::selected_count(HISTORY);
    assert!(after > before, "{after} rows after the wheel, {before} before");
    // The row the drag started on is far out of view by now; the drag goes on without it.
    p.wheel_down(ON_LIST + 60.0);
    p.wheel_down(ON_LIST + 60.0);
    p.move_to(ON_LIST + 120.0);
    let further = lists::selected_count(HISTORY);
    p.move_to(ON_LIST + 240.0);
    let after = lists::selected_count(HISTORY);
    assert!(after > further, "{after} rows after moving on, {further} before");
    p.release(ON_LIST + 240.0);
    assert_eq!(lists::selected_count(HISTORY), after, "letting go keeps the selection");
}

#[test]
fn dragging_past_the_edge_scrolls_until_released() {
    let p = Page::open();
    p.press(ON_LIST);
    p.move_to(ON_LIST + 60.0);
    p.move_to(UNDER_LIST);
    let in_view = lists::selected_count(HISTORY);
    p.wait(6000);
    let held = lists::selected_count(HISTORY);
    assert!(held > in_view + 5, "{held} rows held at the edge, {in_view} in view");
    p.release(UNDER_LIST);
    p.wait(2000);
    assert_eq!(lists::selected_count(HISTORY), held, "nothing moves after letting go");
}

#[test]
fn arrow_keys_go_through_the_search_results() {
    let p = Page::open();
    p.ui.window().set_size(PhysicalSize::new(1060, 460));
    p.ui.set_has_tree(true);
    let results: Vec<FileItem> = (0..12).map(|i| FileItem { name: format!("{i}").into(), ..Default::default() }).collect();
    p.ui.set_search_results(ModelRc::new(VecModel::from(results)));
    let chosen = Rc::new(Cell::new(-1));
    let c = chosen.clone();
    p.ui.on_search_chosen(move |i| c.set(i));
    let (c, w) = (chosen.clone(), p.ui.as_weak());
    p.ui.on_search_accepted(move |_| c.set(w.unwrap().get_search_current()));
    let open = || {
        p.ui.invoke_open_search();
        p.wait(200);
    };
    let press = |key: Key, times: usize| {
        for _ in 0..times {
            p.hold(key);
            p.let_go(key);
        }
        p.wait(200);
    };
    open();
    press(Key::Return, 1);
    assert_eq!(chosen.get(), 0, "Enter alone picks the first result");
    open();
    press(Key::DownArrow, 3);
    press(Key::UpArrow, 1);
    press(Key::Return, 1);
    assert_eq!(chosen.get(), 2);
    open();
    press(Key::DownArrow, 30);
    assert_eq!(p.ui.get_search_current(), 11, "stops at the last result");
    // The list scrolled along: its last row in view is the last result.
    let last = LogicalPosition::new(700.0, 380.0);
    p.send(WindowEvent::PointerMoved { position: last });
    p.send(WindowEvent::PointerPressed { position: last, button: PointerEventButton::Left });
    p.send(WindowEvent::PointerReleased { position: last, button: PointerEventButton::Left });
    p.wait(200);
    assert_eq!(chosen.get(), 11, "the last result shows");
}

#[test]
fn page_keys_move_by_the_rows_in_view() {
    let p = Page::open();
    let shown = |height: u32| {
        p.ui.window().set_size(PhysicalSize::new(1200, height));
        p.wait(2000);
        let from = p.click(ON_LIST);
        p.hold(Key::PageDown);
        p.wait(1000);
        let down = lists::selection(HISTORY)[0].key;
        p.hold(Key::PageUp);
        p.wait(1000);
        assert_eq!(lists::selection(HISTORY)[0].key, from, "Page Up goes back as far");
        down - from
    };
    let (small, large) = (shown(600), shown(1000));
    assert!(small >= 2 && small != 10, "{small} rows in a small window");
    assert!(large >= small + 5, "{large} rows in a tall window, {small} in a small one");
}

#[test]
fn keyboard_selection_stays_in_view() {
    let p = Page::open();
    let first = p.click(ON_LIST);
    p.hold(Key::Shift);
    for _ in 0..40 {
        p.send(WindowEvent::KeyPressed { text: SharedString::from(Key::DownArrow) });
    }
    p.let_go(Key::Shift);
    assert_eq!(lists::selected_count(HISTORY), 41);
    let there = p.click(ON_LIST);
    assert!(there > first + 20, "row {there} is under the pointer, {first} was");
}
