//! After a delete the Analyze page must show what is on disk, without a new scan and without
//! losing its place: drives the real window over a scan of real (temporary) files.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use lostbyte_core::scan::{Progress, scan};
use lostbyte_core::tree::NodeId;
use slint::platform::Key;
use slint::{ComponentHandle, Model, ModelRc};

use crate::list_scroll_tests::Page;
use crate::lists::{self, BIGGEST, TREE};
use crate::rows::TreeModel;
use crate::scan_task::derive;
use crate::{App, Shared, after_delete};

const ON_TREE: f32 = 330.0;

pub struct Scanned {
    pub page: Page,
    pub app: Shared,
    tmp: tempfile::TempDir,
}

/// Three folders: "one" and "two" hold 40 files each, "three" holds a folder.
fn files(dir: &Path) {
    for (f, size) in [("one", 4000), ("two", 2000)] {
        fs::create_dir_all(dir.join(f)).unwrap();
        for i in 0..40 {
            fs::write(dir.join(f).join(format!("{f} {i:02}.bin")), vec![0u8; size - i * 10]).unwrap();
        }
    }
    fs::create_dir_all(dir.join("three").join("deep")).unwrap();
    fs::write(dir.join("three").join("deep").join("last.log"), vec![0u8; 50]).unwrap();
    fs::write(dir.join("three").join("other.log"), vec![0u8; 40]).unwrap();
}

impl Scanned {
    pub fn open() -> Scanned {
        Scanned::with(&[])
    }

    /// With the list open beside the map.
    fn listed() -> Scanned {
        let s = Scanned::open();
        s.page.ui.set_explore(true);
        s.page.ui.set_list_open(true);
        s.page.wait(500);
        s
    }

    /// The usual test files and `more` in the scanned folder; those in a folder are large enough
    /// for a block on the map.
    pub fn with(more: &[&str]) -> Scanned {
        let page = Page::empty();
        let tmp = tempfile::tempdir().unwrap();
        files(&tmp.path().join("data"));
        for name in more {
            let path = tmp.path().join("data").join(name);
            let bytes = if name.contains('/') { vec![0u8; 30_000] } else { b"text".to_vec() };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let ui = &page.ui;
        let model = Rc::new(TreeModel::default());
        ui.set_rows(ModelRc::from(model.clone()));
        let app = App::new(model.clone(), false, 0.0);
        ui.set_biggest(ModelRc::from(app.borrow().biggest_model.clone()));
        lists::connect(ui);
        let biggest = app.borrow().biggest_model.clone();
        crate::analyze_lists::register(ui, &app, biggest);
        crate::connect(ui, &app);
        let s = Scanned { page, app, tmp };
        let mut tree = scan(&s.dir(), &Progress::default()).unwrap().result.tree;
        let derived = derive(&mut tree, &s.dir(), &s.cache());
        let tree = Arc::new(tree);
        {
            let mut a = s.app.borrow_mut();
            a.hold(tree.clone(), derived);
            a.model.set_tree(Some(tree.clone()), a.kinds.clone(), a.labels.clone());
            a.focus = tree.root();
        }
        crate::show_volume(&s.page.ui, &s.app);
        crate::show_kinds(&s.page.ui, &s.app);
        crate::show_biggest(&s.app, &tree, false);
        s.page.ui.set_has_tree(true);
        s.page.ui.set_page(0);
        s.page.ui.show().unwrap();
        s.page.wait(500);
        s
    }

    pub fn dir(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cache")
    }

    /// Path below the scanned folder.
    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(self.dir()).unwrap().to_string_lossy().replace('\\', "/")
    }

    /// The folder the map shows.
    fn focus(&self) -> String {
        let a = self.app.borrow();
        self.rel(&a.tree.as_ref().unwrap().path_buf(a.focus))
    }

    fn toggle(&self, rel: &str) {
        let (model, tree) = {
            let a = self.app.borrow();
            (a.model.clone(), a.tree.clone().unwrap())
        };
        let row = model.ids().iter().position(|&id| self.rel(&tree.path_buf(id)) == rel).unwrap();
        self.page.ui.invoke_row_clicked(row as i32);
        self.page.wait(200);
    }

    /// What a delete at these paths leads to, without the thread in between.
    pub fn catch_up(&self, rels: &[&str]) -> bool {
        let tree = self.app.borrow().tree.clone().unwrap();
        let paths: Vec<PathBuf> = rels.iter().map(|r| self.dir().join(r)).collect();
        let update = after_delete::look(&tree, &paths, &self.cache());
        let some = update.is_some();
        if let Some(u) = update {
            after_delete::show(&self.page.ui, &self.app, u);
        }
        self.page.wait(500);
        some
    }

    pub fn selected(&self, list: i32) -> Vec<String> {
        lists::selection(list).iter().map(|i| self.rel(&i.path)).collect()
    }

    fn rows(&self) -> Vec<(String, bool)> {
        let a = self.app.borrow();
        let tree = a.tree.as_ref().unwrap();
        (0..a.model.row_count()).filter_map(|i| a.model.entry(i)).map(|r| (self.rel(&tree.path_buf(r.id)), r.expanded)).collect()
    }

    /// The page shows the same as a new scan would.
    fn assert_like_a_new_scan(&self) {
        let new = scan(&self.dir(), &Progress::default()).unwrap().result.tree;
        let a = self.app.borrow();
        let tree = a.tree.as_ref().unwrap();
        let all = |t: &lostbyte_core::tree::Tree| {
            let mut v: Vec<_> = (0..t.len() as NodeId).map(|i| (t.path(i), t.node(i).size, t.node(i).files)).collect();
            v.sort();
            v
        };
        assert_eq!(all(tree), all(&new));
        assert_eq!(a.breakdown, new.extension_breakdown());
        assert!(a.labels.fits(tree));
        let total = lostbyte_core::format::bytes(new.node(new.root()).size);
        assert!(self.page.ui.get_volume_text().starts_with(total.as_str()), "{}", self.page.ui.get_volume_text());
        let biggest: Vec<String> = a.biggest.iter().map(|&id| tree.path(id)).collect();
        let expected: Vec<String> =
            crate::finder::biggest_files(&new, crate::finder::BIGGEST, false).iter().map(|&id| new.path(id)).collect();
        assert_eq!(biggest, expected);
        assert_eq!(self.page.ui.get_biggest().row_count(), expected.len());
        assert_eq!(self.page.ui.get_rows().row_count(), a.model.ids().len());
    }
}

#[test]
fn a_deleted_file_leaves_and_the_page_keeps_its_place() {
    let s = Scanned::listed();
    s.toggle("two");
    s.toggle("one");
    // Far down in "one".
    for _ in 0..3 {
        s.page.wheel_down(ON_TREE);
    }
    s.page.click_in(TREE, ON_TREE);
    let picked = s.selected(TREE);
    let [at] = picked.as_slice() else { panic!("{picked:?}") };
    let number: usize = at.strip_prefix("one/one ").and_then(|n| n.strip_suffix(".bin")).unwrap_or_else(|| panic!("{at}")).parse().unwrap();
    assert!(number > 3, "scrolled down to {at}");
    fs::remove_file(s.dir().join(at)).unwrap();
    assert!(s.catch_up(&[at]));
    s.assert_like_a_new_scan();
    let next = format!("one/one {:02}.bin", number + 1);
    assert_eq!(s.selected(TREE), std::slice::from_ref(&next), "the next file is selected");
    assert_eq!(s.page.ui.get_pick().name, next[4..]);
    s.page.click_in(TREE, ON_TREE);
    assert_eq!(s.selected(TREE), [next], "and is where the deleted one was");
    let open: Vec<String> = s.rows().into_iter().filter(|r| r.1).map(|r| r.0).collect();
    assert_eq!(open, ["", "one", "two"], "open folders stay open");
}

#[test]
fn the_list_has_the_keyboard_again_after_the_dialog() {
    let s = Scanned::listed();
    s.toggle("one");
    s.page.click_in(TREE, ON_TREE);
    let state = s.page.ui.global::<crate::TempFilesState>();
    let press = |k: Key| {
        s.page.hold(k);
        s.page.let_go(k);
        s.page.wait(200);
    };
    press(Key::Home);
    let top = s.selected(TREE);
    state.set_confirm_open(true);
    s.page.wait(500);
    press(Key::DownArrow);
    assert_eq!(s.selected(TREE), top, "the dialog has the keyboard");
    state.set_confirm_open(false);
    s.page.wait(500);
    press(Key::DownArrow);
    assert_ne!(s.selected(TREE), top);
}

#[test]
fn the_arrow_keys_go_on_from_a_search_result() {
    let s = Scanned::listed();
    s.page.ui.invoke_open_search();
    s.page.ui.invoke_search_edited("one 05".into());
    s.page.wait(500);
    for k in [Key::Return, Key::DownArrow] {
        s.page.hold(k);
        s.page.let_go(k);
        s.page.wait(500);
    }
    assert_eq!(s.selected(TREE), ["one/one 06.bin"]);
}

#[test]
fn several_files_and_a_folder() {
    let s = Scanned::listed();
    s.toggle("three");
    s.toggle("one");
    let id = |rel: &str| {
        let a = s.app.borrow();
        let tree = a.tree.clone().unwrap();
        u64::from((0..tree.len() as NodeId).find(|&i| s.rel(&tree.path_buf(i)) == rel).unwrap())
    };
    // The last files of a folder: the one before them is next.
    let gone = ["one/one 37.bin", "one/one 38.bin", "one/one 39.bin"];
    lists::select_only(TREE, id(gone[0]));
    s.page.ui.global::<crate::ListSel>().invoke_key(TREE, "down".into(), false, true);
    s.page.ui.global::<crate::ListSel>().invoke_key(TREE, "down".into(), false, true);
    assert_eq!(s.selected(TREE), gone);
    lists::select_only(BIGGEST, id("one/one 00.bin"));
    for g in gone.iter().chain(&["one/one 00.bin"]) {
        fs::remove_file(s.dir().join(g)).unwrap();
    }
    assert!(s.catch_up(&[gone[0], gone[1], gone[2], "one/one 00.bin"]));
    s.assert_like_a_new_scan();
    assert_eq!(s.selected(TREE), ["one/one 36.bin"]);
    assert_eq!(s.selected(BIGGEST), ["one/one 36.bin"], "the lists and the map share the selection");
    // With the biggest files on show it is the next one of them.
    s.page.ui.set_list_tab(1);
    lists::select_only(TREE, id("one/one 01.bin"));
    lists::select_only(BIGGEST, id("one/one 01.bin"));
    fs::remove_file(s.dir().join("one/one 01.bin")).unwrap();
    assert!(s.catch_up(&["one/one 01.bin"]));
    assert_eq!((s.selected(TREE), s.selected(BIGGEST)), (vec!["one/one 02.bin".into()], vec!["one/one 02.bin".into()]));
    s.page.ui.set_list_tab(0);

    // The treemap shows a folder that goes away: it goes up to the one around it.
    crate::map::view::show_folder(&s.page.ui, &s.app, id("three/deep") as NodeId, crate::Zoom::None);
    assert_eq!(s.focus(), "three/deep");
    fs::remove_dir_all(s.dir().join("three")).unwrap();
    assert!(s.catch_up(&["three"]));
    s.assert_like_a_new_scan();
    assert_eq!(s.focus(), "");
    assert!(s.rows().iter().all(|r| !r.0.starts_with("three")));
}

/// The menu's items are places in the old scan: chosen after the update, they would be other files.
#[test]
fn an_open_menu_goes_with_the_scan_it_was_opened_on() {
    let s = Scanned::listed();
    s.toggle("one");
    for (list, gone) in [(TREE, "one/one 05.bin"), (BIGGEST, "one/one 06.bin")] {
        s.page.ui.global::<crate::ListSel>().invoke_menu(list, 20, 600.0, 600.0);
        s.page.wait(200);
        assert!(lists::menu_is_open());
        fs::remove_file(s.dir().join(gone)).unwrap();
        assert!(s.catch_up(&[gone]));
        assert!(!lists::menu_is_open());
        // The popup is off the screen too: it would swallow this click.
        lists::clear(TREE);
        s.page.click_in(TREE, ON_TREE);
        assert_eq!(s.selected(TREE).len(), 1);
    }
}

#[test]
fn what_could_not_be_deleted_stays() {
    let s = Scanned::open();
    s.toggle("one");
    lists::select_only(TREE, u64::from(s.app.borrow().model.ids()[1]));
    assert_eq!(s.selected(TREE), ["one"]);
    // Nothing went.
    assert!(!s.catch_up(&["one"]));
    assert_eq!(s.selected(TREE), ["one"]);
    // Only part of it went.
    for i in 0..39 {
        fs::remove_file(s.dir().join(format!("one/one {i:02}.bin"))).unwrap();
    }
    assert!(s.catch_up(&["one"]));
    s.assert_like_a_new_scan();
    assert_eq!(s.selected(TREE), ["one"], "still there, still selected");
    assert!(s.rows().contains(&("one/one 39.bin".into(), false)));
}

#[test]
fn the_preview_goes_through_the_files_of_the_folder() {
    let s = Scanned::open();
    s.toggle("three");
    s.toggle("one");
    crate::preview::connect(&s.page.ui);
    let p = s.page.ui.global::<crate::PreviewState>();
    let key = |rel: &str| {
        let a = s.app.borrow();
        let tree = a.tree.clone().unwrap();
        a.model.ids().into_iter().find(|&id| s.rel(&tree.path_buf(id)) == rel).map(u64::from).unwrap()
    };
    lists::select_only(TREE, key("one/one 01.bin"));
    lists::preview(TREE);
    assert_eq!((p.get_name().as_str(), p.get_counter().as_str()), ("one 01.bin", "2 of 40"));
    p.invoke_step(1);
    assert_eq!(p.get_name(), "one 02.bin");
    p.invoke_close();
    lists::select_only(TREE, key("three/other.log"));
    lists::preview(TREE);
    assert_eq!((p.get_name().as_str(), p.get_counter().as_str()), ("other.log", ""), "folders next to it are left out");
}

fn menu_ids(s: &Scanned) -> Vec<String> {
    s.page.ui.global::<crate::ListSel>().get_menu_items().iter().map(|e| e.id.to_string()).collect()
}

#[test]
fn a_right_click_opens_the_menu_of_a_file_and_a_double_click_the_preview() {
    let s = Scanned::listed();
    s.toggle("three");
    let sel = s.page.ui.global::<crate::ListSel>();
    crate::preview::connect(&s.page.ui);
    let row = |rel: &str| s.rows().iter().position(|r| r.0 == rel).unwrap() as i32;
    let file = row("three/other.log");
    sel.invoke_clicked(TREE, file, false, false);
    s.page.wait(600);
    assert!(!lists::menu_is_open(), "a click only selects: the buttons are below the map");
    assert_eq!(s.selected(TREE), ["three/other.log"]);
    sel.invoke_menu(TREE, file, 500.0, 100.0);
    s.page.wait(200);
    assert!(lists::menu_is_open());
    let ids = menu_ids(&s);
    for id in ["preview", "open", "explorer", "copy", "name", "properties", "pack", "recycle", "erase"] {
        assert!(ids.iter().any(|i| i == id), "{id} in {ids:?}");
    }
    assert!(!ids.iter().any(|i| i == "shrink-list"), "a log cannot be shrunk");
    // A press beside the menu closes it and still reaches the list.
    lists::pointer_pressed(520.0, 120.0);
    assert!(lists::menu_is_open(), "a press on the menu");
    lists::pointer_pressed(300.0, 120.0);
    assert!(!lists::menu_is_open());

    sel.invoke_clicked(TREE, file, false, false);
    sel.invoke_clicked(TREE, file, false, false);
    sel.invoke_activated(TREE, file);
    s.page.wait(600);
    assert!(!lists::menu_is_open());
    assert!(s.page.ui.global::<crate::PreviewState>().get_open());
    s.page.ui.global::<crate::PreviewState>().invoke_close();

    sel.invoke_clicked(TREE, row("two"), false, false);
    s.page.wait(600);
    assert!(s.rows().contains(&("two".into(), true)), "a folder opens");
}

#[test]
fn the_list_keys_go_on_working_while_the_menu_is_open() {
    let s = Scanned::listed();
    s.toggle("one");
    for (key, least) in [(Key::DownArrow, 1), (Key::PageDown, 3)] {
        let from = s.page.click_in(TREE, ON_TREE);
        let ids = s.app.borrow().model.ids();
        let row = |key: u64| ids.iter().position(|&id| u64::from(id) == key).unwrap();
        s.page.ui.global::<crate::ListSel>().invoke_menu(TREE, row(from) as i32, 500.0, 300.0);
        s.page.wait(200);
        assert!(lists::menu_is_open());
        s.page.hold(key);
        s.page.let_go(key);
        s.page.wait(300);
        assert!(!lists::menu_is_open(), "{least}");
        assert!(row(lists::selection(TREE)[0].key) >= row(from) + least, "{least}");
    }
}

#[test]
fn typed_commands_ask_before_they_delete() {
    let s = Scanned::open();
    let ui = &s.page.ui;
    crate::temp_files_view::connect(ui);
    ui.global::<crate::Prefs>().set_confirm_before_delete(false);
    let ask = ui.global::<crate::TempFilesState>();
    let enter = |text: &str| {
        // Enter comes before the search has caught up with the last letters.
        ui.invoke_search_edited("two".into());
        ui.invoke_search_edited(text.into());
        ui.invoke_search_accepted(text.into());
        s.page.wait(200);
    };
    enter("delete one*.bin");
    assert!(ask.get_confirm_open(), "asks even when questions are off");
    assert_eq!(ask.get_confirm_title(), "Move 40 items to the Recycle Bin?");
    ask.invoke_confirm_cancel();
    enter("erase two 07.bin");
    assert_eq!(ask.get_confirm_title(), "Delete “two 07.bin” permanently?");
    assert!(ask.get_confirm_always());
    ask.invoke_confirm_cancel();
    ui.invoke_search_edited("erase two*.bin".into());
    s.page.wait(100);
    ui.invoke_search_chosen(1);
    s.page.wait(100);
    assert!(ask.get_confirm_title().starts_with("Delete “two 01.bin”"), "a click is for that file only: {}", ask.get_confirm_title());
    ask.invoke_confirm_cancel();
    enter("erase *");
    assert!(!ask.get_confirm_open());
    enter("two 07");
    assert_eq!(s.selected(TREE), ["two/two 07.bin"], "a search still finds");
    assert!(!ask.get_confirm_open());
    for i in 0..40 {
        assert!(s.dir().join("one").join(format!("one {i:02}.bin")).exists());
    }
}

#[test]
fn a_file_named_like_a_command_is_found_not_acted_on() {
    let s = Scanned::with(&["erase notes.txt", "notes.txt"]);
    let ui = &s.page.ui;
    crate::temp_files_view::connect(ui);
    for text in ["erase notes", "erase notes.txt"] {
        ui.invoke_search_edited(text.into());
        ui.invoke_search_accepted(text.into());
        s.page.wait(300);
        assert!(!ui.global::<crate::TempFilesState>().get_confirm_open(), "{text}");
        assert_eq!(s.selected(TREE), ["erase notes.txt"]);
    }
}

#[test]
fn shift_delete_is_for_good_and_asks() {
    let s = Scanned::open();
    s.toggle("three");
    crate::temp_files_view::connect(&s.page.ui);
    s.page.ui.global::<crate::Prefs>().set_confirm_before_delete(false);
    let ask = s.page.ui.global::<crate::TempFilesState>();
    let row = s.rows().iter().position(|r| r.0 == "three/other.log").unwrap() as i32;
    let sel = s.page.ui.global::<crate::ListSel>();
    sel.invoke_clicked(TREE, row, false, false);
    sel.invoke_key(TREE, "delete".into(), false, true);
    s.page.wait(600);
    assert_eq!(ask.get_confirm_title(), "Delete “other.log” permanently?");
    assert!(!lists::menu_is_open(), "the menu does not cover the question");
    ask.invoke_confirm_cancel();
    assert!(s.dir().join("three").join("other.log").exists());
}

#[test]
fn the_action_bar_is_about_what_is_selected_after_a_ctrl_click_takes_one_out() {
    let s = Scanned::open();
    s.toggle("three");
    s.toggle("one");
    crate::temp_files_view::connect(&s.page.ui);
    let rows = s.rows();
    let row = |rel: &str| rows.iter().position(|r| r.0 == rel).unwrap() as i32;
    let sel = s.page.ui.global::<crate::ListSel>();
    sel.invoke_clicked(TREE, row("one/one 01.bin"), false, false);
    sel.invoke_clicked(TREE, row("one/one 03.bin"), true, false);
    sel.invoke_clicked(TREE, row("one/one 03.bin"), true, false);
    s.page.wait(100);
    assert_eq!(s.selected(TREE), ["one/one 01.bin"]);
    assert_eq!(s.page.ui.get_pick().name, "one 01.bin");
    s.page.wait(500);
    let picked = s.app.borrow().model.selected().unwrap();
    assert_eq!(s.app.borrow().tree.as_ref().unwrap().name(picked), "one 01.bin", "the bar's buttons act on this");
    sel.invoke_clicked(TREE, row("one/one 01.bin"), true, false);
    s.page.wait(100);
    assert_eq!(s.page.ui.get_pick().count, 0, "nothing is selected any more");
}

#[test]
fn space_on_a_folder_does_not_preview_a_file_next_to_it() {
    let s = Scanned::open();
    s.toggle("three");
    crate::preview::connect(&s.page.ui);
    let rows = s.rows();
    let row = rows.iter().position(|r| r.0 == "three/deep").unwrap() as i32;
    let sel = s.page.ui.global::<crate::ListSel>();
    sel.invoke_clicked(TREE, row, false, false);
    sel.invoke_key(TREE, "space".into(), false, false);
    let p = s.page.ui.global::<crate::PreviewState>();
    assert!(!p.get_open(), "shows {}", p.get_name());
}

#[test]
fn the_search_does_not_open_over_the_preview_or_a_question() {
    let s = Scanned::open();
    s.toggle("three");
    let ui = &s.page.ui;
    crate::preview::connect(ui);
    crate::temp_files_view::connect(ui);
    // The search belongs to the Analyze page and switches to it.
    let opens = || {
        ui.set_page(3);
        ui.invoke_open_search();
        ui.get_page() == 0
    };
    ui.global::<crate::PreviewState>().set_open(true);
    s.page.wait(50);
    assert!(!opens(), "over the preview");
    ui.global::<crate::PreviewState>().set_open(false);
    ui.global::<crate::TempFilesState>().set_confirm_open(true);
    s.page.wait(50);
    assert!(!opens(), "over a question");
    ui.global::<crate::TempFilesState>().set_confirm_open(false);
    s.page.wait(50);
    assert!(opens());
}
