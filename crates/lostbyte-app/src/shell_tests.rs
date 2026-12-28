//! The shared top bar and menu of the two-mode interface, in a real window.

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

use crate::list_scroll_tests::Page;
use crate::temp_files_view;
use crate::recycle_bin::Bin;
use crate::{AppWindow, GainState, TempFilesState};

fn open() -> Page {
    let page = Page::empty();
    page.ui.set_new_ui(true);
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

/// Opens the menu (left of the window's own buttons, 1200 wide) and goes down `n` lines.
fn menu(page: &Page, n: usize) -> &AppWindow {
    click(page, 1200.0 - 144.0 - 8.0 - 18.0, 30.0);
    for _ in 0..n {
        key(page, Key::DownArrow);
    }
    &page.ui
}

#[test]
fn the_menu_opens_every_page_from_the_keyboard() {
    let page = open();
    for n in 1..=4 {
        let ui = menu(&page, n);
        key(&page, Key::Return);
        assert_eq!(ui.get_page(), n as i32);
        // The way back is next to the name.
        click(&page, 190.0, 30.0);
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
    // Without a scan the export line is passed over: six down is About.
    menu(&page, 6);
    key(&page, Key::Return);
    assert_eq!(exported.get(), 0);
    key(&page, Key::Escape);
    page.ui.set_has_tree(true);
    menu(&page, 6);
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
