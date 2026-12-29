//! The shared top bar and menu of the two-mode interface, in a real window.

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

use crate::list_scroll_tests::Page;
use crate::temp_files_view;
use crate::recycle_bin::Bin;
use crate::{AppWindow, GainState, HistoryState, ShrinkState, TempFilesState};

fn open() -> Page {
    let page = Page::empty();
    page.ui.show().unwrap();
    page.wait(300);
    page
}

fn click(page: &Page, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let w = page.ui.window();
    w.dispatch_event(WindowEvent::PointerMoved { position });
    w.dispatch_event(WindowEvent::PointerPressed { position, button });
    w.dispatch_event(WindowEvent::PointerReleased { position, button });
    page.wait(300);
}

fn key(page: &Page, key: Key) {
    page.hold(key);
    page.let_go(key);
}

/// Opens the menu (the app icon at the top left) and goes down `n` lines.
fn menu(page: &Page, n: usize) -> &AppWindow {
    click(page, 30.0, 30.0);
    for _ in 0..n {
        key(page, Key::DownArrow);
    }
    &page.ui
}

#[test]
fn the_menu_opens_every_page_from_the_keyboard() {
    let page = open();
    for n in 1..=2 {
        let ui = menu(&page, n);
        key(&page, Key::Return);
        assert_eq!(ui.get_page(), n as i32 + 2);
        // The way back is next to the name.
        click(&page, 120.0, 30.0);
        assert_eq!(ui.get_page(), 0, "back from {n}");
    }
}

#[test]
fn escape_closes_the_menu_and_export_waits_for_a_scan() {
    let page = open();
    let exported = std::rc::Rc::new(std::cell::Cell::new(0));
    let e = exported.clone();
    page.ui.on_export_csv(move || e.set(e.get() + 1));
    menu(&page, 1);
    key(&page, Key::Escape);
    key(&page, Key::Return);
    assert_eq!(page.ui.get_page(), 0);
    // Without a scan the export line is passed over: four down is the first line again.
    menu(&page, 4);
    key(&page, Key::Return);
    assert_eq!((exported.get(), page.ui.get_page()), (0, 3));
    page.ui.set_page(0);
    page.ui.set_has_tree(true);
    menu(&page, 4);
    key(&page, Key::Return);
    assert_eq!(exported.get(), 1);
}

#[test]
fn enter_never_deletes_for_good() {
    let page = open();
    temp_files_view::connect(&page.ui);
    let ask = page.ui.global::<TempFilesState>();
    temp_files_view::request_erase(vec![("/a/b.txt".into(), 1, 0, false)], None);
    page.wait(300);
    assert!(ask.get_confirm_open() && ask.get_confirm_final());
    key(&page, Key::Return);
    assert!(!ask.get_confirm_open(), "Cancel has the keyboard");
}

#[test]
fn deleting_originals_in_history_always_asks() {
    let page = open();
    let state = page.ui.global::<HistoryState>();
    let deleted = std::rc::Rc::new(std::cell::Cell::new(0));
    let d = deleted.clone();
    state.on_confirm_all(move || d.set(d.get() + 1));
    state.set_loaded(true);
    state.set_pending_count(2);
    state.set_pending_text("2 files".into());
    page.ui.set_page(3);
    page.wait(1000);
    // The middle and the left end of the button that asks, and "Delete for good" left of it.
    let (button, left_end, delete) = ((1087.0, 190.0), (1011.0, 190.0), (930.0, 190.0));
    // A second click, as in a double click, and Enter both land on "Keep them".
    for at in [button, left_end] {
        click(&page, at.0, at.1);
        click(&page, at.0, at.1);
        assert_eq!(deleted.get(), 0);
    }
    click(&page, button.0, button.1);
    key(&page, Key::Return);
    assert_eq!(deleted.get(), 0);
    // With other files the question has to be asked again: this opens it, and answers nothing.
    click(&page, button.0, button.1);
    state.set_pending_text("3 files".into());
    page.wait(300);
    click(&page, delete.0, delete.1);
    assert_eq!(deleted.get(), 0);
    // Every time, also after a yes.
    for n in 1..=2 {
        click(&page, button.0, button.1);
        assert_eq!(deleted.get(), n - 1);
        click(&page, delete.0, delete.1);
        assert_eq!(deleted.get(), n);
    }
}

#[test]
fn emptying_the_bin_always_asks_and_the_total_follows() {
    let page = open();
    let ui = &page.ui;
    temp_files_view::connect(ui);
    crate::gain::connect(ui);
    let (ask, gain) = (ui.global::<TempFilesState>(), ui.global::<GainState>());
    // An empty bin asks nothing.
    temp_files_view::set_only_bin(Bin::default());
    page.wait(300);
    assert!(!gain.get_any(), "{}", gain.get_total());
    ask.invoke_bin_empty();
    assert!(!ask.get_confirm_open());

    temp_files_view::set_only_bin(Bin { bytes: 5 << 30, items: 12 });
    page.wait(300);
    assert_eq!(gain.get_total(), "5.0 GB");
    assert_eq!(gain.get_bin().share, 1.0);
    ui.global::<crate::Prefs>().set_confirm_before_delete(false);
    ask.invoke_bin_empty();
    assert!(ask.get_confirm_open() && ask.get_confirm_always() && ask.get_confirm_final());
    assert!(ask.get_confirm_body().contains("12 items, 5.0 GB in all"), "{}", ask.get_confirm_body());
    page.wait(300);
    key(&page, Key::Return);
    assert!(!ask.get_confirm_open() && !ask.get_busy(), "Cancel has the keyboard");
    page.wait(300);
    assert_eq!(gain.get_total(), "5.0 GB");
}

/// A run of the shrink queue, as the box at the bottom sees it.
fn running(page: &Page, cpu: i32) -> ShrinkState<'_> {
    let s = page.ui.global::<ShrinkState>();
    s.set_show_strip(true);
    s.set_cpu_percent(cpu);
    s.set_run_progress(0.4);
    s.set_running(true);
    page.wait(400);
    s
}

/// Presses `up` above the lower edge of the box, `x` from the middle of the window.
fn press_box(page: &Page, x: f32, up: f32) {
    let w = page.ui.window();
    let size = w.size().to_logical(w.scale_factor());
    click(page, size.width / 2.0 + x, size.height - 34.0 - up);
}

#[test]
fn the_progress_box_grows_when_pressed_and_shrinks_again() {
    let page = open();
    let ui = &page.ui;
    press_box(&page, 0.0, 18.0);
    assert!(!ui.get_run_box_open(), "nothing runs, so there is no box");
    let s = running(&page, 100);
    press_box(&page, 0.0, 18.0);
    assert!(ui.get_run_box_open());
    press_box(&page, 0.0, 400.0);
    assert!(!ui.get_run_box_open(), "a press outside makes it small");
    // The keyboard is on it.
    press_box(&page, 0.0, 18.0);
    key(&page, Key::Escape);
    assert!(!ui.get_run_box_open());
    press_box(&page, 0.0, 18.0);
    // Its page shows the same, so there is no box.
    ui.set_page(1);
    page.wait(300);
    assert!(!ui.get_run_box_open());
    ui.set_page(0);
    page.wait(300);
    press_box(&page, 0.0, 18.0);
    assert!(ui.get_run_box_open());
    // The pop-up has its buttons there.
    s.set_ask(true);
    page.wait(300);
    assert!(!ui.get_run_box_open());
    press_box(&page, 0.0, 18.0);
    assert!(!ui.get_run_box_open() && s.get_ask());
    s.set_ask(false);
    page.wait(300);
    press_box(&page, 0.0, 18.0);
    assert!(ui.get_run_box_open());
    // A cancelled run takes the box with it.
    s.set_show_strip(false);
    s.set_running(false);
    page.wait(300);
    assert!(!ui.get_run_box_open());
}

#[test]
fn a_finished_run_shows_a_full_line_for_a_moment() {
    let page = open();
    let s = running(&page, 100);
    s.set_running(false);
    page.wait(1000);
    press_box(&page, 0.0, 18.0);
    assert!(page.ui.get_run_box_open(), "still there");
    page.wait(6000);
    assert!(page.ui.get_run_box_open(), "and it does not go away while it is open");
    key(&page, Key::Escape);
    page.wait(6000);
    press_box(&page, 0.0, 18.0);
    assert!(!page.ui.get_run_box_open(), "then it is gone");
}

#[test]
fn what_waits_is_offered_in_the_box() {
    let page = open();
    let s = page.ui.global::<ShrinkState>();
    let started = std::rc::Rc::new(std::cell::Cell::new(0));
    let n = started.clone();
    s.on_start_now(move || n.set(n.get() + 1));
    s.set_wait_title("Stopped, 2 of 4 files left".into());
    s.set_run_progress(0.5);
    page.wait(300);
    press_box(&page, 0.0, 18.0);
    assert!(page.ui.get_run_box_open());
    page.wait(300);
    press_box(&page, -170.0, 16.0 + 18.0);
    assert_eq!(started.get(), 1);
    press_box(&page, 170.0, 16.0 + 18.0);
    assert_eq!((page.ui.get_page(), page.ui.get_run_box_open()), (1, false));
}

#[test]
fn the_cpu_button_becomes_a_slider_and_the_choice_is_kept() {
    let page = open();
    let ui = &page.ui;
    let s = running(&page, 100);
    let told = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (t, saved) = (told.clone(), std::rc::Rc::new(std::cell::Cell::new(0)));
    s.on_cpu_edited(move |v| t.borrow_mut().push(v));
    let n = saved.clone();
    ui.global::<crate::Prefs>().on_changed(move || n.set(n.get() + 1));
    press_box(&page, 0.0, 18.0);
    // The button is above the last row of the box.
    let row = 16.0 + 40.0 + 16.0 + 20.0;
    press_box(&page, -150.0, row);
    assert_eq!((told.borrow().clone(), s.get_cpu_percent()), (vec![50], 50), "on: the slider, where it was");
    // Arrow keys and the slider itself.
    key(&page, Key::RightArrow);
    key(&page, Key::LeftArrow);
    key(&page, Key::LeftArrow);
    assert_eq!(told.borrow()[1..], [55, 50, 45]);
    press_box(&page, 20.0, row);
    let by_hand = s.get_cpu_percent();
    assert!((50..=70).contains(&by_hand) && by_hand % 5 == 0, "{by_hand}");
    // Off uses all of it, and on again goes back to the same place.
    press_box(&page, 190.0, row);
    assert_eq!(s.get_cpu_percent(), 100);
    press_box(&page, -150.0, row);
    assert_eq!(s.get_cpu_percent(), by_hand);
    assert_eq!(ui.global::<crate::Prefs>().get_cpu_percent(), by_hand, "the next run starts with it");
    assert_eq!(saved.get(), told.borrow().len(), "and every change is saved");
}
