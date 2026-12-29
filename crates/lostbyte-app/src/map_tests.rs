//! The map of the two-mode interface in a real window: clicks, double-clicks, the wheel and the
//! keyboard, over a scan of real (temporary) files.

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model};

use crate::after_delete_tests::Scanned;
use crate::lists::{self, TREE};
use crate::map::{moves, view};
use crate::{ListSel, TempFilesState, Zoom};

fn open() -> Scanned {
    open_with(&[])
}

fn open_with(more: &[&str]) -> Scanned {
    let s = Scanned::with(more);
    let ui = &s.page.ui;
    ui.set_explore(true);
    view::connect(ui, &s.app);
    crate::temp_files_view::connect(ui);
    crate::preview::connect(ui);
    s.page.wait(300);
    let root = s.app.borrow().tree.as_ref().unwrap().root();
    view::show_folder(ui, &s.app, root, Zoom::None);
    s.page.wait(300);
    s
}

fn id_of(s: &Scanned, rel: &str) -> lostbyte_core::tree::NodeId {
    let a = s.app.borrow();
    let tree = a.tree.as_ref().unwrap();
    let path = s.dir().join(rel);
    (0..tree.len() as u32).find(|&i| tree.path_buf(i) == path).unwrap_or_else(|| panic!("{rel} is not in the scan"))
}

/// The middle of the name strip of a folder, or of a file's block, in the window.
fn spot(s: &Scanned, rel: &str) -> LogicalPosition {
    let id = id_of(s, rel);
    let a = s.app.borrow();
    let tree = a.tree.as_ref().unwrap();
    let i = moves::block_of(tree, &a.map.blocks, id).unwrap_or_else(|| panic!("{rel} has no block"));
    let b = &a.map.blocks[i];
    let y = b.rect.y + b.head.unwrap_or(b.rect.h) / 2.0;
    LogicalPosition::new((b.rect.x + b.rect.w / 2.0) / a.scale + s.page.ui.get_map_x(), y / a.scale + s.page.ui.get_map_y())
}

fn press(s: &Scanned, position: LogicalPosition, button: PointerEventButton) {
    let w = s.page.ui.window();
    w.dispatch_event(WindowEvent::PointerMoved { position });
    w.dispatch_event(WindowEvent::PointerPressed { position, button });
    s.page.wait(20);
    w.dispatch_event(WindowEvent::PointerReleased { position, button });
}

/// Until every block is in its place: the clock of the tests' window can be ahead of the real one.
fn settle(s: &Scanned) {
    let began = std::time::Instant::now();
    s.page.wait(900);
    while view::moving(&s.app.borrow().map) {
        assert!(began.elapsed().as_secs() < 60, "the map never comes to rest");
        std::thread::sleep(std::time::Duration::from_millis(5));
        s.page.wait(20);
    }
}

fn click(s: &Scanned, rel: &str) {
    press(s, spot(s, rel), PointerEventButton::Left);
    // Longer than a double-click.
    settle(s);
}

fn double_click(s: &Scanned, rel: &str) {
    let at = spot(s, rel);
    press(s, at, PointerEventButton::Left);
    s.page.wait(60);
    press(s, at, PointerEventButton::Left);
    settle(s);
}

fn key(s: &Scanned, key: Key) {
    s.page.hold(key);
    s.page.let_go(key);
}

fn shown(s: &Scanned) -> String {
    let a = s.app.borrow();
    let path = a.tree.as_ref().unwrap().path_buf(a.focus);
    path.strip_prefix(s.dir()).unwrap().to_string_lossy().replace('\\', "/")
}

#[test]
fn a_click_selects_and_a_double_click_goes_in() {
    let s = open();
    let ui = &s.page.ui;
    click(&s, "one");
    assert_eq!((s.selected(TREE), shown(&s)), (vec!["one".to_string()], String::new()));
    assert_eq!(ui.get_map_picks().row_count(), 1);
    click(&s, "two/two 00.bin");
    assert_eq!(s.selected(TREE), ["two/two 00.bin"]);
    assert!(!lists::menu_is_open(), "a click only selects");
    double_click(&s, "two");
    assert_eq!((s.selected(TREE), shown(&s)), (Vec::<String>::new(), "two".to_string()), "nothing is selected inside");
    assert_eq!(ui.get_map_picks().row_count(), 0);
    let way: Vec<String> = ui.get_crumbs().iter().map(|c| c.name.to_string()).collect();
    assert_eq!((way, ui.get_here().to_string()), (vec!["data".to_string()], "two".to_string()));
    ui.invoke_crumb_chosen(ui.get_crumbs().row_data(0).unwrap().id);
    assert_eq!(shown(&s), "");
    assert_eq!(ui.get_crumbs().row_count(), 0);
}

#[test]
fn ctrl_click_adds_and_takes_away() {
    let s = open();
    let w = s.page.ui.window();
    click(&s, "one");
    w.dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
    click(&s, "two");
    let mut both = s.selected(TREE);
    both.sort();
    assert_eq!(both, ["one", "two"]);
    assert_eq!(s.page.ui.get_map_picks().row_count(), 2);
    click(&s, "one");
    assert_eq!(s.selected(TREE), ["two"]);
    w.dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
}

#[test]
fn the_keyboard_does_all_of_it() {
    let s = open();
    let ui = &s.page.ui;
    ui.invoke_keys_to_tree();
    s.page.wait(100);
    key(&s, Key::RightArrow);
    let first = s.selected(TREE);
    assert_eq!(first.len(), 1);
    assert!(first[0].starts_with("one/"), "{first:?}");
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
    key(&s, Key::UpArrow);
    ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
    assert_eq!(s.selected(TREE), ["one"], "Ctrl+Up selects the folder around it");
    key(&s, Key::Return);
    s.page.wait(600);
    assert_eq!((shown(&s).as_str(), s.selected(TREE).len()), ("one", 0));
    key(&s, Key::Backspace);
    s.page.wait(600);
    assert_eq!(shown(&s), "");
    // The arrows go on from where it was.
    key(&s, Key::Return);
    assert_eq!(s.selected(TREE), ["one"]);
    key(&s, Key::Escape);
    assert!(s.selected(TREE).is_empty());
    // At the top there is nowhere to go out to.
    key(&s, Key::Backspace);
    assert_eq!(shown(&s), "");
    // Without a selection Delete asks nothing; with one it asks, and Cancel has the keyboard.
    let ask = ui.global::<TempFilesState>();
    key(&s, Key::Delete);
    assert!(!ask.get_confirm_open());
    click(&s, "two");
    key(&s, Key::Delete);
    assert!(ask.get_confirm_open());
    s.page.wait(300);
    key(&s, Key::Return);
    s.page.wait(100);
    assert!(!ask.get_confirm_open());
    assert!(s.dir().join("two").exists());
    // The map has the keyboard back.
    key(&s, Key::Escape);
    assert!(s.selected(TREE).is_empty());
}

#[test]
fn the_wheel_goes_in_and_out_one_step_at_a_time() {
    let s = open();
    let position = spot(&s, "one/one 00.bin");
    let turn = |delta_y| {
        s.page.ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y });
        s.page.wait(20);
    };
    turn(30.0);
    assert_eq!(shown(&s), "", "a small movement does nothing");
    turn(60.0);
    assert_eq!(shown(&s), "one");
    turn(-240.0);
    assert_eq!(shown(&s), "one", "the rest of the same turn does nothing");
    std::thread::sleep(std::time::Duration::from_millis(520));
    turn(-240.0);
    assert_eq!(shown(&s), "");
}

#[test]
fn a_right_click_opens_the_menu_for_what_is_under_it() {
    let s = open();
    press(&s, spot(&s, "two"), PointerEventButton::Right);
    s.page.wait(300);
    assert!(lists::menu_is_open());
    assert_eq!(s.selected(TREE), ["two"]);
    assert_eq!(s.page.ui.global::<ListSel>().get_menu_title(), "two");
}

#[test]
fn a_found_item_shows_on_the_map() {
    let s = open();
    let id = id_of(&s, "three/deep/last.log");
    crate::find(&s.page.ui, &s.app, id);
    s.page.wait(500);
    assert_eq!(s.selected(TREE), ["three/deep/last.log"]);
    let a = s.app.borrow();
    assert!(moves::block_near(a.tree.as_ref().unwrap(), &a.map.blocks, id).is_some());
}

#[test]
fn after_a_delete_nothing_else_gets_selected() {
    let s = open();
    double_click(&s, "two");
    click(&s, "two/two 00.bin");
    std::fs::remove_file(s.dir().join("two/two 00.bin")).unwrap();
    assert!(s.catch_up(&["two/two 00.bin"]));
    assert!(s.selected(TREE).is_empty());
    assert_eq!(shown(&s), "two");
    // The folder on show goes away: the map shows the one around it.
    std::fs::remove_dir_all(s.dir().join("two")).unwrap();
    assert!(s.catch_up(&["two"]));
    assert_eq!(shown(&s), "");
    assert_eq!(s.page.ui.get_crumbs().row_count(), 0);
}

#[test]
fn the_note_beside_the_pointer_waits_and_goes_away() {
    let s = open();
    let ui = &s.page.ui;
    let point = |position| ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    point(spot(&s, "one"));
    s.page.wait(100);
    assert!(!ui.get_tip_on(), "not while passing over");
    s.page.wait(400);
    assert!(ui.get_tip_on());
    let tip = ui.get_map_tip();
    assert_eq!(tip.name, "one");
    assert!(tip.size.ends_with("of data") && tip.facts.starts_with("40 files"), "{} / {}", tip.size, tip.facts);
    assert_eq!(tip.hint, "Double-click to go in");
    point(spot(&s, "two/two 00.bin"));
    assert!(!ui.get_tip_on(), "gone as soon as the pointer is on something else");
    s.page.wait(500);
    assert_eq!(ui.get_map_tip().hint, "Double-click to preview");
    // Nothing is said about what is selected alone; that is described below the map.
    click(&s, "two/two 00.bin");
    assert!(!ui.get_tip_on());
}

#[test]
fn a_smaller_scan_after_a_delete_forgets_the_old_place() {
    let s = open();
    // Going out leaves the place of the folder it came from.
    double_click(&s, "two");
    key(&s, Key::Backspace);
    s.page.wait(600);
    std::fs::remove_dir_all(s.dir().join("one")).unwrap();
    std::fs::remove_dir_all(s.dir().join("two")).unwrap();
    assert!(s.catch_up(&["one", "two"]));
    s.page.ui.invoke_keys_to_tree();
    s.page.wait(100);
    key(&s, Key::RightArrow);
    let now = s.selected(TREE);
    assert!(now.len() == 1 && now[0].starts_with("three"), "{now:?}");
}

#[test]
fn a_tile_gives_its_part_the_whole_map_and_escape_brings_the_rest_back() {
    let s = open();
    let ui = &s.page.ui;
    crate::gain::set_counted(crate::gain::Counted { builds: vec![(s.dir().join("two"), 1 << 40)], ..Default::default() });
    view::lights_changed(ui);
    double_click(&s, "one");
    ui.invoke_lens_chosen(2);
    s.page.wait(200);
    let names = || {
        let a = s.app.borrow();
        let tree = a.tree.clone().unwrap();
        a.map.blocks.iter().filter(|b| b.depth == 0).map(|b| tree.name(b.node).to_string()).collect::<Vec<_>>()
    };
    assert_eq!((ui.get_lens(), shown(&s).as_str()), (2, ""), "from the top of the scan");
    assert_eq!(names(), ["two"], "and only what belongs to the part");
    click(&s, "two");
    assert_eq!(ui.get_pick().count, 1);
    key(&s, Key::Escape);
    assert_eq!((s.selected(TREE).len(), ui.get_lens()), (0, 2), "first the selection goes");
    // Inside a place it is still the part.
    double_click(&s, "two");
    assert_eq!((ui.get_lens(), shown(&s).as_str()), (2, "two"));
    key(&s, Key::Backspace);
    assert_eq!((ui.get_lens(), shown(&s).as_str()), (2, ""));
    key(&s, Key::Escape);
    s.page.wait(200);
    assert_eq!((ui.get_lens(), shown(&s).as_str()), (0, "one"), "back where the map was");
    key(&s, Key::Backspace);
    assert!(names().len() > 1);

    // Something found that is not in the part shows on the map of everything.
    ui.invoke_lens_chosen(2);
    view::reveal(ui, &s.app, id_of(&s, "one"));
    assert_eq!(ui.get_lens(), 0);
    assert_eq!(s.selected(TREE), ["one"]);
    ui.invoke_lens_chosen(2);
    view::reveal(ui, &s.app, id_of(&s, "two"));
    assert_eq!(ui.get_lens(), 2, "and something that is in it stays there");
    // Nothing left of the part where the map is.
    double_click(&s, "two");
    crate::gain::set_counted(crate::gain::Counted::default());
    view::lights_changed(ui);
    assert_eq!((shown(&s).as_str(), names().len(), ui.get_part_empty()), ("", 0, true));

    // The same tile again also brings everything back, and a kind takes its place.
    ui.invoke_lens_chosen(2);
    assert_eq!((ui.get_lens(), ui.get_part_empty()), (0, false));
    ui.invoke_lens_chosen(4);
    ui.invoke_kind_chosen("Video".into());
    assert_eq!((ui.get_lens(), ui.get_lens_kind().as_str()), (0, "Video"));
    ui.invoke_kind_chosen("Video".into());
    assert_eq!(ui.get_lens_kind(), "");
}

#[test]
fn a_row_of_the_list_shows_on_the_map() {
    let s = open();
    let ui = &s.page.ui;
    let row_of = |rel: &str| {
        let id = id_of(&s, rel);
        s.app.borrow().model.ids().iter().position(|&i| i == id).unwrap() as i32
    };
    let list = ui.global::<ListSel>();
    list.invoke_clicked(0, row_of("one"), false, false);
    s.page.wait(500);
    assert_eq!((s.selected(TREE), shown(&s)), (vec!["one".to_string()], String::new()), "the map stays where it is");
    assert_eq!(ui.get_map_picks().row_count(), 1);
    assert_eq!((ui.get_pick().name.as_str(), ui.get_pick().is_dir), ("one", true));
    // A file inside, while the map shows another folder.
    double_click(&s, "two");
    list.invoke_clicked(0, row_of("one/one 05.bin"), false, false);
    s.page.wait(600);
    assert_eq!((s.selected(TREE), shown(&s).as_str()), (vec!["one/one 05.bin".to_string()], "one"));
    assert!(!lists::menu_is_open());
}

#[test]
fn the_row_says_what_is_selected() {
    let s = open();
    let ui = &s.page.ui;
    assert_eq!(ui.get_pick().count, 0);
    click(&s, "two");
    let p = ui.get_pick();
    assert!(p.count == 1 && !p.whole && p.meta.contains("40 files"), "{p:?}");
    ui.invoke_pick_act("enter".into(), 0.0, 0.0);
    s.page.wait(500);
    assert_eq!((shown(&s).as_str(), ui.get_pick().count), ("two", 0));
    // The whole scan can be selected in the list, but has no Recycle Bin button.
    ui.global::<ListSel>().invoke_clicked(0, 0, false, false);
    assert!(ui.get_pick().whole);
    ui.invoke_selection_recycle();
    assert!(!ui.global::<TempFilesState>().get_confirm_open());
    // What the disk says comes later, stays when the map is drawn again, and is only about its file.
    click(&s, "two/two 03.bin");
    let file = lists::selection(0)[0].path.clone();
    crate::map::view::set_details(ui, file.clone(), "8 KB on disk".into());
    ui.invoke_treemap_resized();
    assert!(ui.get_pick().meta.ends_with(", 8 KB on disk"), "{}", ui.get_pick().meta);
    click(&s, "two/two 04.bin");
    crate::map::view::set_details(ui, file, "8 KB on disk".into());
    assert!(!ui.get_pick().meta.contains("on disk"), "{}", ui.get_pick().meta);
    ui.invoke_pick_act("clear".into(), 0.0, 0.0);
    assert_eq!(ui.get_pick().count, 0);
}

#[test]
fn the_biggest_files_and_the_map_share_one_selection() {
    let s = open();
    let ui = &s.page.ui;
    let list = ui.global::<ListSel>();
    let big = lists::BIGGEST;
    let sorted = |l: i32| {
        let mut v = s.selected(l);
        v.sort();
        v
    };
    list.invoke_clicked(big, 0, false, false);
    s.page.wait(500);
    assert_eq!((sorted(big).len(), ui.get_pick().count), (1, 1));
    assert_eq!(sorted(big), sorted(TREE));
    list.invoke_clicked(big, 2, true, false);
    assert_eq!((sorted(big).len(), ui.get_pick().count), (2, 2));
    assert_eq!(sorted(big), sorted(TREE));
    list.invoke_clicked(big, 4, false, true);
    assert_eq!(sorted(big), sorted(TREE));
    assert!(list.invoke_key(big, "down".into(), false, false));
    assert_eq!((sorted(big).len(), sorted(big)), (1, sorted(TREE)));
    assert!(list.invoke_key(big, "esc".into(), false, false));
    assert_eq!((sorted(big).len(), sorted(TREE).len(), ui.get_pick().count), (0, 0, 0));
    // And the other way: a folder is no file of that list.
    list.invoke_clicked(big, 1, false, false);
    s.page.wait(500);
    lists::clear(TREE);
    assert_eq!(sorted(big).len(), 0);
    list.invoke_clicked(big, 1, false, false);
    view::select(ui, &s.app, id_of(&s, "two"), false);
    assert_eq!((sorted(big).len(), sorted(TREE)), (0, vec!["two".to_string()]));
}

#[test]
fn the_clean_up_list_works_with_mouse_and_keyboard() {
    let s = open();
    let ui = &s.page.ui;
    ui.set_explore(false);
    crate::cleanup::connect(ui);
    crate::temp_files_view::set_builds(&[(s.dir().join("one"), 3000), (s.dir().join("two"), 5000)]);
    let c = ui.global::<crate::CleanState>();
    c.invoke_slab_chosen(crate::cleanup::BUILDS);
    s.page.wait(300);
    let ticks = || c.get_rows().iter().map(|r| r.ticked).collect::<Vec<_>>();
    assert_eq!((ticks(), c.get_act_text().as_str(), c.get_can_act()), (vec![false, false], "Nothing ticked", false));
    assert!(!c.get_rows().row_data(0).unwrap().changed.is_empty(), "the scan knows when it changed");
    ui.invoke_keys_to_tree();
    s.page.wait(100);
    let type_key = |t: slint::SharedString| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text: t });
        s.page.wait(80);
    };
    type_key(Key::DownArrow.into());
    type_key(" ".into());
    assert_eq!(ticks(), [false, true]);
    assert_eq!(c.get_act_text(), "Delete 1 build folder, get 2.9 KB…");
    c.invoke_act();
    let q = ui.global::<TempFilesState>();
    assert!(q.get_confirm_open());
    assert_eq!(q.get_confirm_detail().to_string(), s.dir().join("one").display().to_string());
    q.invoke_confirm_cancel();
    c.invoke_all_toggled();
    assert_eq!((ticks(), c.get_all()), (vec![true, true], 2));
    c.invoke_all_toggled();
    assert_eq!((ticks(), c.get_all()), (vec![false, false], 0));
    assert!(s.dir().join("one").exists());
}

#[test]
fn only_you_can_decide_ticks_nothing_and_asks() {
    use crate::choices::tests::{NOW, game, labels, tree_of};
    let s = open();
    let ui = &s.page.ui;
    ui.set_explore(false);
    crate::cleanup::connect(ui);
    crate::cleanup::set_now(NOW);
    let gb = 1u64 << 30;
    let files = [(r"Games\Old One\a.pak", 6 * gb, 400), (r"Games\Other\a.pak", 5 * gb, 300), (r"Videos\wedding.mov", 4 * gb, 900), (r"Videos\phone.zip", 2 * gb, 500), (r"Videos\new.mov", gb, 2)];
    let tree = std::sync::Arc::new(tree_of("Q:\\", &files));
    let names = labels(&tree, vec![game("The Old One", r"Q:\Games\Old One", Some("steam://uninstall/1")), game("Other", r"Q:\Games\Other", None)]);
    {
        let mut a = s.app.borrow_mut();
        a.tree = Some(tree.clone());
        a.labels = std::sync::Arc::new(names);
        a.focus = tree.root();
        a.map.forget();
        a.model.set_tree(Some(tree.clone()), a.kinds.clone(), a.labels.clone());
    }
    crate::cleanup::refresh(ui);
    let c = ui.global::<crate::CleanState>();
    assert_eq!((c.get_games().as_str(), c.get_old().as_str()), ("11.0 GB", "6.0 GB"));
    let tiles: Vec<_> = c.get_largest().iter().map(|t| (t.name.to_string(), t.rest)).collect();
    assert_eq!(tiles, [("Videos".to_string(), false), ("The Old One".into(), false), ("Other".into(), false)]);

    c.invoke_slab_chosen(crate::cleanup::GAMES);
    s.page.wait(200);
    let rows: Vec<_> = c.get_rows().iter().map(|r| (r.name.to_string(), r.can_uninstall, r.ticked)).collect();
    assert_eq!(rows, [("The Old One".to_string(), true, false), ("Other".into(), false, false)]);
    let q = ui.global::<TempFilesState>();
    c.invoke_removed(1);
    assert!(!q.get_confirm_open(), "nothing to start");
    c.invoke_removed(0);
    assert!(q.get_confirm_open() && q.get_confirm_title().contains("The Old One"), "{}", q.get_confirm_title());
    q.invoke_confirm_cancel();

    c.invoke_slab_chosen(crate::cleanup::OLD);
    s.page.wait(200);
    let ticks = || c.get_rows().iter().map(|r| r.ticked).collect::<Vec<_>>();
    assert_eq!((ticks(), c.get_can_act()), (vec![false, false], false));
    c.invoke_all_toggled();
    assert_eq!(ticks(), [false, false], "never ticked for the person");
    c.invoke_toggled(1);
    assert_eq!((ticks(), c.get_act_text().as_str()), (vec![false, true], "Move 1 file to the Recycle Bin…"));
    c.invoke_all_toggled();
    assert_eq!(ticks(), [false, false]);

    // A tile opens the map there.
    assert!(!ui.get_explore());
    c.invoke_explored(0);
    assert!(ui.get_explore());
    let videos = tree.children(tree.root()).find(|&id| tree.name(id) == "Videos").unwrap();
    assert_eq!(s.app.borrow().model.selected(), Some(videos));
    c.invoke_explored(-1);
    assert_eq!(s.app.borrow().focus, tree.root());
}

/// The scan is swapped for one where every item has another number: after a delete, a shrink run or
/// Undo, or by a new scan. The button must go on meaning the files that are ticked.
fn ticked_old_file(refreshed: bool) {
    use crate::choices::tests::{NOW, tree_of};
    let gb = 1u64 << 30;
    let files = [(r"A\first.mov", 5 * gb, 900), (r"Videos\big.mov", 4 * gb, 900), (r"Videos\ticked.zip", 3 * gb, 500), (r"Videos\last.iso", 2 * gb, 400), (r"Videos\a.iso", gb + 1, 400), (r"Videos\b.iso", gb, 400)];
    let s = open();
    let ui = &s.page.ui;
    ui.set_explore(false);
    crate::cleanup::connect(ui);
    crate::cleanup::set_now(NOW);
    let cache = tempfile::tempdir().unwrap();
    let mut tree = tree_of("Q:\\", &files);
    let derived = crate::scan_task::derive(&mut tree, std::path::Path::new("Q:\\"), cache.path());
    let tree = std::sync::Arc::new(tree);
    {
        let mut a = s.app.borrow_mut();
        a.hold(tree.clone(), derived);
        a.focus = tree.root();
        a.model.set_tree(Some(tree.clone()), a.kinds.clone(), a.labels.clone());
    }
    crate::cleanup::refresh(ui);
    let c = ui.global::<crate::CleanState>();
    c.invoke_slab_chosen(crate::cleanup::OLD);
    let names = || c.get_rows().iter().map(|r| (r.name.to_string(), r.ticked)).collect::<Vec<_>>();
    let row = names().iter().position(|r| r.0 == "ticked.zip").unwrap();
    c.invoke_toggled(row as i32);

    let find = |t: &lostbyte_core::tree::Tree, name: &str| (0..t.len() as u32).find(|&id| t.name(id) == name);
    let gone = [find(&tree, "A").unwrap(), find(&tree, "first.mov").unwrap(), find(&tree, "big.mov").unwrap()].into();
    let changes = lostbyte_core::tree::Changes { gone, ..Default::default() };
    if refreshed {
        crate::after_delete::show(ui, &s.app, crate::after_delete::follow(&tree, &changes, cache.path()));
        // In the same step, before any timer.
        assert_eq!(names(), [("ticked.zip".to_string(), true), ("last.iso".into(), false), ("a.iso".into(), false), ("b.iso".into(), false)]);
    } else {
        let mut new = tree.with(&changes).0;
        let derived = crate::scan_task::derive(&mut new, std::path::Path::new("Q:\\"), cache.path());
        s.app.borrow_mut().hold(std::sync::Arc::new(new), derived);
    }
    let now = s.app.borrow().tree.clone().unwrap();
    assert_ne!(find(&tree, "ticked.zip"), find(&now, "ticked.zip"), "the numbers moved");
    let q = ui.global::<TempFilesState>();
    c.invoke_act();
    assert!(q.get_confirm_open());
    assert!(q.get_confirm_title().contains("“ticked.zip”"), "{refreshed}: {}", q.get_confirm_title());
    q.invoke_confirm_cancel();
}

#[test]
fn a_ticked_old_file_is_the_same_after_the_scan_is_brought_up_to_date() {
    ticked_old_file(true);
}

#[test]
fn a_ticked_old_file_is_the_same_even_when_the_rows_are_out_of_date() {
    ticked_old_file(false);
}

#[test]
fn the_page_used_last_opens_next_time() {
    use crate::settings::{self, Mode, Settings, view};
    let s = open();
    let ui = &s.page.ui;
    settings::set_current(Settings::default());
    let v = view::connect(ui, view::Env { dir: None });
    crate::connect_settings(ui, &s.app, &v);
    crate::cleanup::connect(ui);

    crate::open_main_page(ui, &v);
    s.page.wait(100);
    assert!(!ui.get_explore(), "Free up is first");
    ui.set_explore(true);
    s.page.wait(100);
    assert_eq!(settings::current().mode, Mode::Explore);
    ui.global::<crate::Prefs>().invoke_changed();
    ui.global::<crate::Prefs>().invoke_reset();
    s.page.wait(100);
    assert_eq!((settings::current().mode, ui.get_explore()), (Mode::Explore, true), "a reset keeps the page");
    ui.set_explore(false);
    s.page.wait(100);
    assert_eq!(settings::current().mode, Mode::FreeUp);
}

#[test]
fn the_switch_in_the_top_bar_changes_the_page_with_mouse_and_keyboard() {
    let s = open();
    let ui = &s.page.ui;
    ui.show().unwrap();
    crate::cleanup::connect(ui);
    let middle = ui.window().size().to_logical(ui.window().scale_factor()).width / 2.0;
    press(&s, LogicalPosition::new(middle - 50.0, 30.0), PointerEventButton::Left);
    s.page.wait(200);
    assert!(!ui.get_explore());
    // The map stays where it was.
    let focus = s.app.borrow().focus;
    press(&s, LogicalPosition::new(middle + 50.0, 30.0), PointerEventButton::Left);
    s.page.wait(200);
    assert!(ui.get_explore());
    assert_eq!(s.app.borrow().focus, focus);
    // From another page it goes straight to the one pressed.
    ui.set_page(4);
    s.page.wait(200);
    press(&s, LogicalPosition::new(middle - 50.0, 30.0), PointerEventButton::Left);
    s.page.wait(200);
    assert_eq!((ui.get_page(), ui.get_explore()), (0, false));
}

#[test]
fn an_open_search_lights_its_matches_and_the_light_goes_with_it() {
    let s = open();
    let ui = &s.page.ui;
    let lit = || s.app.borrow().map.found.is_some();
    ui.invoke_search_opened();
    assert!(!lit());
    ui.invoke_search_edited("bin".into());
    s.page.wait(200);
    assert!(ui.get_search_results().row_count() > 0 && lit());
    ui.invoke_search_edited("no such name".into());
    s.page.wait(200);
    assert!(!lit(), "nothing found: the whole map stays in color");
    ui.invoke_search_edited("bin".into());
    s.page.wait(200);
    ui.invoke_search_closed();
    assert!(!lit());
}

/// A scan that found `sample` up to now.
fn found(share: f32) -> view::LiveMap {
    let tree = crate::rows::tests::sample();
    let kinds = crate::filetype::folder_kinds(&tree);
    view::LiveMap { tree, kinds, share }
}

fn lines(s: &Scanned) -> Vec<(String, f32)> {
    s.page.ui.get_map_lines().iter().map(|l| (l.text.to_string(), l.x)).collect()
}

#[test]
fn the_map_fills_while_a_scan_runs() {
    fills(1.0);
}

#[test]
fn it_also_fills_without_animations() {
    fills(0.0);
}

fn fills(motion: f32) {
    let s = open();
    s.app.borrow_mut().motion = motion;
    let ui = &s.page.ui;
    let tree = s.app.borrow_mut().tree.take();
    // Another place: nothing of the old map stays.
    view::scan_begins(ui, &mut s.app.borrow_mut().map, "X:\\");
    assert!(lines(&s).is_empty() && !ui.get_map_still());
    view::show_live(ui, &s.app, Some(found(0.25)));
    settle(&s);
    let quarter = lines(&s);
    assert!(!quarter.is_empty() && ui.get_map_riding() && !ui.get_map_still(), "names, but nothing to press");
    let half = ui.get_treemap_width() / 2.0;
    assert!(quarter.iter().all(|l| l.1 < half), "a quarter was read: {quarter:?}");
    // Drawn again, for a new size of the window: the same.
    crate::render_treemap(ui, &s.app, Zoom::None);
    settle(&s);
    assert_eq!(lines(&s), quarter);
    view::show_live(ui, &s.app, Some(found(1.0)));
    settle(&s);
    let all = lines(&s);
    let still_there = quarter.iter().filter(|l| all.iter().any(|a| a.0 == l.0)).count();
    assert!(still_there > 0 && all.iter().any(|l| l.1 > half), "{all:?}");
    // The result takes over.
    {
        let mut a = s.app.borrow_mut();
        a.map.live = false;
        a.tree = tree;
    }
    let root = s.app.borrow().tree.as_ref().unwrap().root();
    view::show_folder(ui, &s.app, root, Zoom::None);
    settle(&s);
    assert!(ui.get_map_still() && !ui.get_map_riding());
    assert!(lines(&s).iter().any(|l| l.0.starts_with("one")), "{:?}", lines(&s));
    // Again the same place: its map stays until there is something new.
    s.app.borrow_mut().map.place = "X:\\".into();
    view::scan_begins(ui, &mut s.app.borrow_mut().map, "X:\\");
    assert!(!lines(&s).is_empty());
    // A scan that fails leaves nothing.
    view::clear(ui, &mut s.app.borrow_mut().map);
    assert!(lines(&s).is_empty() && ui.get_map_still() && !ui.get_map_riding());
    view::show_live(ui, &s.app, Some(found(1.0)));
    assert!(lines(&s).is_empty(), "too late");
}

/// Temporary files have the map: "two" goes except for one recent file, of "one" only the folders
/// "x" and "y" go, and of "three" only the folder "deep", which shares its block with "three".
fn open_with_temp_on_the_map() -> Scanned {
    let s = open_with(&["one/x/large.bin", "one/y/large.bin", "three/deep/large.bin"]);
    let ui = &s.page.ui;
    crate::analyze_actions::connect_selection(ui);
    let dir = s.dir();
    crate::gain::set_counted(crate::gain::Counted {
        temp: ["two", "one/x", "one/y", "three/deep"].map(|p| (dir.join(p), 1 << 40)).to_vec(),
        kept: vec![std::sync::Arc::new(vec![(dir.join("two/two 00.bin"), 2000)])],
        ..Default::default()
    });
    view::lights_changed(ui);
    ui.invoke_lens_chosen(3);
    settle(&s);
    ui.invoke_keys_to_tree();
    s.page.wait(100);
    s
}

/// Nothing was asked, nothing runs, and the status says why. Forgets the status.
fn refused(s: &Scanned, how: &str) {
    let ui = &s.page.ui;
    s.page.wait(100);
    let ask = ui.global::<TempFilesState>();
    assert!(!ask.get_confirm_open() && !ask.get_busy(), "{how} goes on");
    let status = ui.get_status();
    assert!(status.starts_with("Not done: the map shows only temporary files"), "{how}: {status}");
    ui.set_status("".into());
}

/// The question is open. Closes it.
fn asked(s: &Scanned, how: &str) {
    s.page.wait(300);
    let ask = s.page.ui.global::<TempFilesState>();
    assert!(ask.get_confirm_open(), "{how} asks: {}", s.page.ui.get_status());
    ask.invoke_confirm_cancel();
    s.page.wait(300);
    assert!(!ask.get_confirm_open());
}

#[test]
fn keys_never_delete_what_a_part_leaves_out_of_the_map() {
    let s = open_with_temp_on_the_map();
    let w = s.page.ui.window();
    w.dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
    w.dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    w.dispatch_event(WindowEvent::KeyReleased { text: "a".into() });
    w.dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
    let mut all = s.selected(TREE);
    all.sort();
    assert_eq!(all, ["one", "three/deep", "two"]);
    key(&s, Key::Delete);
    refused(&s, "Ctrl+A and Delete");
    w.dispatch_event(WindowEvent::KeyPressed { text: Key::Shift.into() });
    key(&s, Key::Delete);
    w.dispatch_event(WindowEvent::KeyReleased { text: Key::Shift.into() });
    refused(&s, "Ctrl+A and Shift+Delete");
    // The recent file is not on the map, but would go with its folder.
    click(&s, "two");
    key(&s, Key::Delete);
    refused(&s, "a folder with a kept file");
    // What the map shows with everything in it can go.
    click(&s, "three/deep");
    key(&s, Key::Delete);
    asked(&s, "a whole temporary folder");
    // With the whole map back, so can the rest.
    key(&s, Key::Escape);
    key(&s, Key::Escape);
    assert_eq!(s.page.ui.get_lens(), 0);
    settle(&s);
    click(&s, "two");
    key(&s, Key::Delete);
    asked(&s, "the same folder on the whole map");
}

#[test]
fn the_menu_and_the_row_leave_alone_what_a_part_leaves_out() {
    let s = open_with_temp_on_the_map();
    let ui = &s.page.ui;
    let list = ui.global::<ListSel>();
    let line = |id: &str| list.get_menu_items().iter().find(|l| l.id == id);
    for (rel, on) in [("one", false), ("two", false), ("one/x", true), ("three/deep", true)] {
        for id in ["recycle", "erase", "pack"] {
            press(&s, spot(&s, rel), PointerEventButton::Right);
            s.page.wait(300);
            assert_eq!(line(id).map(|l| l.enabled), Some(on), "{id} for {rel}");
            ui.invoke_close_file_menu();
            if !on {
                // Even when it gets through.
                list.invoke_menu_chosen(id.into());
                refused(&s, id);
            }
            s.page.wait(300);
        }
        click(&s, rel);
        assert_eq!(ui.get_pick().partly, !on, "the row for {rel}");
        ui.invoke_selection_recycle();
        if on { asked(&s, "the row") } else { refused(&s, "the row") }
    }
    click(&s, "one");
    ui.invoke_selection_uninstall();
    refused(&s, "the uninstaller");
}

#[test]
fn commands_and_shrinking_leave_alone_what_a_part_leaves_out() {
    let s = open_with_temp_on_the_map();
    let item = |rel: &str| crate::analyze_lists::item_of(&s.app, id_of(&s, rel)).unwrap();
    for what in ["recycle", "erase", "compress-any", "unpack"] {
        for rel in ["one", "one/one 00.bin", "two", "two/two 00.bin", "three"] {
            lists::run_command(what, &[item(rel)]);
            refused(&s, &format!("{what} {rel}"));
        }
        // One of them is enough.
        lists::run_command(what, &[item("three/deep"), item("one")]);
        refused(&s, what);
    }
    lists::run_command("recycle", &[item("two/two 01.bin")]);
    asked(&s, "delete of a file on the map");
    for what in ["shrink-list", "encode", "compress"] {
        lists::run_command(what, &[item("one")]);
        refused(&s, what);
    }
}

#[test]
fn a_command_typed_on_free_up_does_not_mind_the_map_behind_it() {
    let s = open_with_temp_on_the_map();
    s.page.ui.set_explore(false);
    let item = |rel: &str| crate::analyze_lists::item_of(&s.app, id_of(&s, rel)).unwrap();
    for what in ["recycle", "erase"] {
        lists::run_by_name(what, &[item("one")]);
        asked(&s, what);
        // The selection was made on the map.
        lists::run_command(what, &[item("one")]);
        refused(&s, what);
    }
}

#[test]
fn only_what_is_on_the_map_goes_on_to_shrink() {
    let s = Scanned::with(&["a.mp4", "b.mp4"]);
    let ui = &s.page.ui;
    ui.set_explore(true);
    view::connect(ui, &s.app);
    let (a, b) = (s.dir().join("a.mp4"), s.dir().join("b.mp4"));
    let root = crate::analyze_lists::item_of(&s.app, s.app.borrow().tree.as_ref().unwrap().root()).unwrap();
    let files = || {
        let mut f: Vec<_> = lists::files_to_shrink(TREE, std::slice::from_ref(&root)).into_iter().map(|f| f.0).collect();
        f.sort();
        f
    };
    assert_eq!(files(), [a.clone(), b]);
    crate::gain::set_counted(crate::gain::Counted { shrink: vec![(a.clone(), 2)], ..Default::default() });
    view::lights_changed(ui);
    ui.invoke_lens_chosen(1);
    assert_eq!(files(), [a]);
}

#[test]
fn the_preview_leaves_alone_what_a_part_leaves_out() {
    let s = open_with_temp_on_the_map();
    let p = s.page.ui.global::<crate::PreviewState>();
    let item = |rel: &str| crate::analyze_lists::item_of(&s.app, id_of(&s, rel)).unwrap();
    lists::run_command("preview", &[item("two/two 00.bin")]);
    s.page.wait(300);
    for forever in [false, true] {
        p.set_note("".into());
        p.invoke_delete_file(forever);
        s.page.wait(100);
        assert!(!s.page.ui.global::<TempFilesState>().get_confirm_open());
        assert!(p.get_note().starts_with("Not done"), "{}", p.get_note());
    }
    p.set_note("".into());
    p.invoke_shrink_file();
    assert!(p.get_note().starts_with("Not done"), "{}", p.get_note());
    lists::run_command("preview", &[item("two/two 01.bin")]);
    s.page.wait(300);
    p.invoke_delete_file(false);
    asked(&s, "a file on the map");
}
