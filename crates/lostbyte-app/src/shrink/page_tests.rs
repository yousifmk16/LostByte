//! The Shrink page over a plan of real (temporary) files.

use std::fs;

use lostbyte_shrink::video::{Quality, VideoKind};
use slint::ComponentHandle;

use super::*;
use crate::list_scroll_tests::Page;

struct Shown {
    page: Page,
    dir: tempfile::TempDir,
}

const VIDEOS: [&str; 3] = ["VID_1.mp4", "clip.mp4", "game.DVR.mp4"];

/// Three videos and a photo, dropped on the page.
fn shown() -> Shown {
    let page = Page::empty();
    let dir = tempfile::tempdir().unwrap();
    for (i, name) in VIDEOS.iter().enumerate() {
        fs::File::create(dir.path().join(name)).unwrap().set_len((300 - i as u64) << 20).unwrap();
    }
    fs::File::create(dir.path().join("photo.jpg")).unwrap().set_len(5 << 20).unwrap();
    lists::connect(&page.ui);
    connect(&page.ui);
    let s = Shown { page, dir };
    with_ctl(|c| {
        c.dropped = VIDEOS.iter().chain(&["photo.jpg"]).map(|n| s.path(n)).collect();
        c.expanded = Some(Kind::Video.index());
        c.land(s.plan(c), Capabilities::default(), None);
    });
    refresh(&s.page.ui);
    s
}

impl Shown {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Worked out before anything was deleted.
    fn plan(&self, c: &Ctl) -> Vec<Group> {
        plan::estimate_fast(&self.found(), &Capabilities::default(), &options::Options::default(), c.video(), true)
    }

    fn found(&self) -> plan::Collected {
        let mut found = plan::Collected::default();
        for (kind, names) in [(Kind::Video, &VIDEOS[..]), (Kind::Jpeg, &["photo.jpg"][..])] {
            found.groups[kind.index()].extend(names.iter().zip([300u64, 299, 298]).map(|(n, mb)| plan::Found {
                path: self.path(n),
                rel: (*n).into(),
                size: mb << 20,
                origin: None,
                done: false,
            }));
        }
        found
    }

    fn state(&self) -> ShrinkState<'_> {
        self.page.ui.global::<ShrinkState>()
    }

    fn names(&self) -> Vec<String> {
        with_ctl(|c| c.groups.iter().flat_map(|g| &g.items).map(|i| i.rel.clone()).collect())
    }

    fn settings(&self, row: usize) -> VideoSettings {
        with_ctl(|c| shown_items(c)[row].settings(c.video()))
    }
}

#[test]
fn one_videos_settings_change_only_that_video() {
    let s = shown();
    let kinds: Vec<_> = s.state().get_files().iter().map(|f| f.kind.to_string()).collect();
    assert_eq!(kinds, ["Phone", "General", "Game"]);
    assert_eq!(s.state().get_own().title, "", "nothing is selected");

    s.state().invoke_file_settings(1);
    let own = s.state().get_own();
    assert_eq!((own.title.as_str(), own.kind, own.quality, own.custom), ("clip.mp4", 6, 0, false));
    s.state().invoke_own_kind_chosen(3);
    s.state().invoke_own_quality_chosen(1);
    s.state().invoke_own_lower_fps_chosen(1);
    let tuning = s.settings(1).tuning;
    assert_eq!((tuning.kind, tuning.quality, tuning.lower_fps), (VideoKind::Film, Quality::Smaller, true));
    assert_eq!(s.settings(0).tuning, Tuning { kind: VideoKind::Phone, ..Tuning::default() });
    let files: Vec<_> = s.state().get_files().iter().map(|f| f.custom).collect();
    assert_eq!(files, [false, true, false]);

    s.state().invoke_own_reset();
    assert_eq!(s.settings(1).tuning, Tuning::default());
}

#[test]
fn own_settings_survive_the_better_estimate() {
    let s = shown();
    s.state().invoke_file_settings(1);
    s.state().invoke_own_quality_chosen(2);
    with_ctl(|c| {
        let mut again = s.plan(c);
        merge_selection_state(&c.groups, &mut again);
        c.land(again, Capabilities::default(), None);
    });
    assert!(matches!(s.settings(1).tuning.quality, Quality::Fixed(_)));
}

#[test]
fn dropping_more_files_keeps_what_was_chosen() {
    let s = shown();
    with_ctl(|c| c.groups[Kind::Video.index()].items.retain(|i| i.rel != "game.DVR.mp4"));
    s.state().invoke_file_settings(1);
    s.state().invoke_own_quality_chosen(2);
    with_ctl(|c| {
        let first = &mut c.groups[Kind::Video.index()].items[0];
        first.selected = false;
        first.user_override = Some(false);
        c.groups[Kind::Jpeg.index()].selected = false;
        // The instant plan, then the better one.
        for _ in 0..2 {
            let (more, mode) = (s.plan(c), c.video_mode);
            c.replace(more, Capabilities::default(), None, mode);
        }
        let find = |name: &str| c.groups.iter().flat_map(|g| &g.items).find(|i| i.rel == name).unwrap();
        assert!(matches!(find("clip.mp4").own().quality, Some(Quality::Fixed(_))));
        assert_eq!(find("game.DVR.mp4").own(), plan::OwnSettings::default());
        assert!(!find("VID_1.mp4").selected);
        assert!(!c.groups[Kind::Jpeg.index()].selected);
    });
}

#[test]
fn a_deleted_file_leaves_the_plan_and_never_comes_back() {
    let s = shown();
    let old = with_ctl(|c| s.plan(c));
    let gone = [s.path("photo.jpg"), s.path("clip.mp4")];
    fs::remove_file(&gone[0]).unwrap();
    on_deleted(&gone, Some("clip.mp4 is in use"));
    assert_eq!(s.names(), ["VID_1.mp4", "clip.mp4", "game.DVR.mp4"], "what is still there stays");
    assert_eq!(s.state().get_drop_note(), "clip.mp4 is in use");
    with_ctl(|c| c.land(old, Capabilities::default(), None));
    assert!(!s.names().contains(&"photo.jpg".to_string()), "a plan worked out before the delete lists it");
    assert_eq!(with_ctl(|c| c.dropped.len()), 3);
}

#[test]
fn a_video_shrunk_before_starts_unticked_when_files_are_added() {
    let s = shown();
    // Ticked by hand, then shrunk; the next plan finds it on the list again.
    s.state().invoke_file_toggled(1);
    s.state().invoke_file_toggled(1);
    let plan = |c: &Ctl| {
        let mut found = s.found();
        found.mark_already_shrunk(&HashMap::from([(norm_path(&s.path("clip.mp4")), 299 << 20), (norm_path(&s.path("photo.jpg")), 300 << 20)]));
        plan::estimate_fast(&found, &Capabilities::default(), &options::Options::default(), c.video(), true)
    };
    with_ctl(|c| c.replace(plan(c), Capabilities::default(), None, c.video_mode));
    refresh(&s.page.ui);
    let ticked = || with_ctl(|c| c.groups.iter().flat_map(|g| &g.items).filter(|i| i.selected).map(|i| i.rel.clone()).collect::<Vec<_>>());
    assert_eq!(ticked(), ["VID_1.mp4", "game.DVR.mp4"]);
    let at = s.state().get_files().iter().position(|f| f.name == "clip.mp4").unwrap();
    let row = s.state().get_files().row_data(at).unwrap();
    assert!(row.warning.starts_with("Already shrunk by LostByte"), "{}", row.warning);
    // It can still be asked for, and stays so when the plan is worked out again.
    s.state().invoke_file_toggled(at as i32);
    with_ctl(|c| c.replace(plan(c), Capabilities::default(), None, c.video_mode));
    assert_eq!(ticked().len(), 3);
}

#[test]
fn deleting_all_that_was_dropped_clears_the_page() {
    let s = shown();
    fs::remove_dir_all(s.dir.path()).unwrap();
    on_deleted(&[s.dir.path().to_path_buf()], None);
    assert!(s.names().is_empty());
    assert!(!s.state().get_has_dropped());
    assert_eq!(s.state().get_phase(), 0);
}

#[test]
fn the_cpu_limit_changes_the_time_estimate() {
    let s = shown();
    let before = s.state().get_est_time();
    let mut prefs = crate::settings::current();
    prefs.cpu_percent = 10;
    crate::settings::set_current(prefs.clone());
    on_settings_changed(&s.page.ui, &prefs, false);
    assert_ne!(s.state().get_est_time(), before);
}

#[test]
fn deleting_asks_about_the_right_file_and_the_preview_moves_on() {
    let s = shown();
    crate::temp_files_view::connect(&s.page.ui);
    crate::preview::connect(&s.page.ui);
    let ask = s.page.ui.global::<crate::TempFilesState>();
    let preview = s.page.ui.global::<crate::PreviewState>();
    s.state().invoke_file_delete(1);
    assert!(ask.get_confirm_open());
    assert!(ask.get_confirm_detail().contains("clip.mp4"), "{}", ask.get_confirm_detail());
    ask.invoke_confirm_cancel();
    assert!(s.path("clip.mp4").exists());

    crate::preview::open(vec![s.path("clip.mp4"), s.path("VID_1.mp4")], 0);
    preview.invoke_delete_file(false);
    assert!(ask.get_confirm_open());
    let asked = ask.get_confirm_detail();
    preview.invoke_step(1);
    preview.invoke_delete_file(false);
    assert_eq!(ask.get_confirm_detail(), asked, "one question at a time");
    preview.invoke_step(-1);
    ask.invoke_confirm_cancel();
    for (gone, open) in [("clip.mp4", true), ("VID_1.mp4", false)] {
        remove_when_free(&s.path(gone));
        crate::preview::on_deleted(&[s.path(gone)], None);
        assert_eq!(preview.get_open(), open);
    }
}

#[test]
fn the_preview_drops_a_deleted_file_that_is_not_on_show() {
    let s = shown();
    crate::preview::connect(&s.page.ui);
    let preview = s.page.ui.global::<crate::PreviewState>();
    crate::preview::open(VIDEOS.map(|n| s.path(n)).to_vec(), 0);
    preview.invoke_step(1);
    remove_when_free(&s.path("VID_1.mp4"));
    crate::preview::on_deleted(&[s.path("VID_1.mp4")], None);
    assert_eq!((preview.get_name().as_str(), preview.get_counter().as_str()), ("clip.mp4", "1 of 2"));
    preview.invoke_step(-1);
    assert_eq!(preview.get_name(), "game.DVR.mp4");
}

#[test]
fn deleting_a_file_that_is_already_gone_takes_it_off_the_list() {
    let s = shown();
    crate::temp_files_view::connect(&s.page.ui);
    fs::remove_file(s.path("clip.mp4")).unwrap();
    s.state().invoke_file_delete(1);
    s.page.wait(100);
    assert!(!s.page.ui.global::<crate::TempFilesState>().get_confirm_open());
    assert_eq!(s.names(), ["VID_1.mp4", "game.DVR.mp4", "photo.jpg"]);
    assert_eq!(s.state().get_drop_note(), "clip.mp4 is no longer there.");
}

#[test]
fn why_nothing_was_deleted_shows_on_the_page() {
    let s = shown();
    crate::preview::connect(&s.page.ui);
    s.page.ui.set_page(1);
    crate::preview::note("Another operation is still running.");
    s.page.wait(100);
    assert_eq!(s.state().get_drop_note(), "Another operation is still running.");
    assert_eq!(s.names().len(), 4, "the list stays");
}

#[test]
fn the_page_says_why_when_the_last_file_is_gone() {
    let s = shown();
    fs::remove_dir_all(s.dir.path()).unwrap();
    on_deleted(&[s.dir.path().to_path_buf()], Some("clip.mp4 is no longer there."));
    assert_eq!(s.state().get_phase(), 0);
    assert_eq!(s.state().get_drop_note(), "clip.mp4 is no longer there.");
    with_ui(|ui| clear_dropped(&ui));
    assert_eq!(s.state().get_drop_note(), "", "Clear takes the note away");
}

#[test]
fn icon_buttons_work_from_the_keyboard() {
    use slint::platform::Key;
    let s = shown();
    crate::preview::connect(&s.page.ui);
    let preview = s.page.ui.global::<crate::PreviewState>();
    s.page.ui.show().unwrap();
    crate::preview::open(VIDEOS.map(|n| s.path(n)).to_vec(), 0);
    s.page.wait(500);
    // From the preview itself, Tab goes to "Previous file" and then "Next file".
    for key in [Key::Tab, Key::Tab, Key::Return] {
        s.page.hold(key);
        s.page.let_go(key);
        s.page.wait(100);
    }
    assert!(preview.get_open());
    assert_eq!(preview.get_name(), "clip.mp4");
}

/// Deletes a file the preview may still be reading: with every test running at once, its FFmpeg
/// can take longer to start and end than the app waits.
fn remove_when_free(path: &std::path::Path) {
    crate::preview::release_file();
    for _ in 0..200 {
        if fs::remove_file(path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{} stays in use", path.display());
}

/// `seconds` of a tone too quiet to hear, as `name` in the folder of `s`; `None` without ffmpeg.
fn quiet_song(s: &Shown, name: &str, seconds: u32) -> Option<PathBuf> {
    let tools = crate::preview::video::tools()?;
    let path = s.path(name);
    let made = std::process::Command::new(&tools.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("sine=duration={seconds},volume=0.0001"))
        .arg(&path)
        .status();
    made.is_ok_and(|m| m.success()).then_some(path)
}

#[test]
fn an_audio_file_plays_as_soon_as_it_shows() {
    let s = shown();
    let (Some(first), Some(second)) = (quiet_song(&s, "one.wav", 30), quiet_song(&s, "two.flac", 1)) else {
        eprintln!("skipped: no ffmpeg");
        return;
    };
    crate::preview::connect(&s.page.ui);
    let p = s.page.ui.global::<crate::PreviewState>();
    let pass = |ms: u64| {
        std::thread::sleep(Duration::from_millis(ms));
        s.page.wait(ms);
        crate::preview::in_tests::run_delivered();
    };
    let until = |what: &str, f: &dyn Fn() -> bool| {
        for _ in 0..500 {
            if f() {
                return;
            }
            pass(20);
        }
        panic!("{what}: note {:?}, time {:?}", p.get_note(), p.get_time_text());
    };
    crate::preview::open(vec![first.clone(), second], 0);
    until("shows", &|| p.get_can_play());
    assert_eq!(p.get_kind(), 4);
    assert!(p.get_kind_text().starts_with("Audio · 0:30"), "{}", p.get_kind_text());
    let silent = || p.get_note().contains("Windows could not play sound");
    until("time goes on", &|| silent() || p.get_position() > 0.02);
    if silent() {
        eprintln!("skipped: no sound output");
        return;
    }
    assert!(p.get_playing(), "nobody pressed play");

    p.invoke_play_toggle();
    assert!(!p.get_playing());
    pass(200);
    let at = p.get_position();
    pass(300);
    assert_eq!(p.get_position(), at, "paused");
    p.invoke_play_toggle();
    p.invoke_scrub(0.5);
    p.invoke_seek(0.5);
    assert!(p.get_playing(), "goes on from the new place");
    until("time goes on after a seek", &|| p.get_position() > 0.52);

    p.invoke_step(1);
    until("the next file plays by itself", &|| p.get_can_play() && p.get_kind_text().starts_with("Audio · 0:01"));
    until("it ends", &|| !p.get_playing() && p.get_position() == 1.0);
    p.invoke_step(-1);
    until("back", &|| p.get_playing());
    crate::preview::release_file();
    fs::rename(&first, s.path("moved.wav")).expect("nothing holds the file open");
    p.invoke_close();
    assert!(!p.get_open());
}

#[test]
fn a_song_does_not_start_behind_the_question_about_deleting_it() {
    let s = shown();
    let Some(song) = quiet_song(&s, "one.wav", 30) else {
        eprintln!("skipped: no ffmpeg");
        return;
    };
    crate::temp_files_view::connect(&s.page.ui);
    crate::preview::connect(&s.page.ui);
    let p = s.page.ui.global::<crate::PreviewState>();
    let ask = s.page.ui.global::<crate::TempFilesState>();
    crate::preview::open(vec![song], 0);
    p.invoke_delete_file(false);
    assert!(ask.get_confirm_open());
    for _ in 0..500 {
        std::thread::sleep(Duration::from_millis(10));
        crate::preview::in_tests::run_delivered();
        if p.get_can_play() {
            break;
        }
    }
    assert!(p.get_can_play() && !p.get_playing());
    ask.invoke_confirm_cancel();
}

#[test]
fn the_preview_puts_a_file_on_the_shrink_list_once() {
    let s = shown();
    crate::preview::connect(&s.page.ui);
    let p = s.page.ui.global::<crate::PreviewState>();
    let photo = s.path("new.jpg");
    fs::File::create(&photo).unwrap().set_len(6 << 20).unwrap();
    fs::write(s.path("notes.txt"), "x").unwrap();
    crate::preview::open(vec![photo.clone(), s.path("notes.txt"), s.path("clip.mp4")], 0);
    assert_eq!(p.get_shrink_state(), 1);
    p.invoke_shrink_file();
    assert_eq!(p.get_shrink_state(), 2);
    assert!(p.get_note().starts_with("Added to the Shrink list"), "{}", p.get_note());
    assert_eq!(add_to_list(vec![photo.clone()]), Ok(0), "it is there already");
    assert_eq!(with_ctl(|c| c.dropped.iter().filter(|d| **d == photo).count()), 1);
    p.invoke_step(1);
    assert_eq!(p.get_shrink_state(), 0, "a text file cannot be shrunk");
    assert!(add_to_list(vec![s.path("notes.txt")]).is_err());
    p.invoke_step(1);
    assert_eq!(p.get_shrink_state(), 2);
}

#[test]
fn the_clean_up_list_ticks_what_the_page_shrinks() {
    let s = shown();
    // Photos need no other program; the videos of this plan do.
    let names = |sheet: &crate::cleanup::Sheet| sheet.rows.iter().map(|r| (r.name.clone(), r.ticked)).collect::<Vec<_>>();
    with_ctl(|c| c.groups.iter_mut().for_each(|g| g.unavailable = None));
    let sheet = super::sheet(10);
    let gives: Vec<u64> = sheet.rows.iter().map(|r| r.size - r.after).collect();
    assert!(gives.len() == 4 && gives.is_sorted_by(|a, b| a >= b), "{gives:?}");
    assert_eq!(sheet.gives, with_ctl(|c| totals(c).saving), "the same as the Shrink page");
    assert!(sheet.can_act && !sheet.run);

    super::tick_all(false);
    let sheet = super::sheet(10);
    assert_eq!((sheet.ticked, sheet.gives, sheet.all, sheet.can_act), (0, 0, 0, false));
    super::tick_file(&s.path("clip.mp4"));
    let sheet = super::sheet(10);
    assert_eq!(names(&sheet).into_iter().filter(|r| r.1).collect::<Vec<_>>(), [("clip.mp4".to_string(), true)]);
    super::tick_all(true);
    assert_eq!(super::sheet(10).all, 2);

    // A group that was off shows no ticks: the first tick turns on that file alone.
    with_ctl(|c| c.groups[Kind::Video.index()].selected = false);
    assert_eq!(names(&super::sheet(10)).iter().filter(|r| r.1).count(), 1, "the photo");
    super::tick_file(&s.path("VID_1.mp4"));
    assert_eq!(with_ctl(|c| c.groups[0].selected_items().map(|i| i.rel.clone()).collect::<Vec<_>>()), ["VID_1.mp4"]);

    let sheet = super::sheet(1);
    assert_eq!((sheet.rows.len(), sheet.more.0), (1, 3));
    with_ctl(|c| c.groups[0].unavailable = Some("Needs FFmpeg".into()));
    let sheet = super::sheet(10);
    assert_eq!((sheet.rows.len(), sheet.note.as_str()), (1, "Videos are left out. Needs FFmpeg."));
}

#[test]
fn a_file_the_run_left_alone_is_no_longer_promised() {
    let s = shown();
    let before: u64 = super::pieces().iter().map(|p| p.bytes).sum();
    let photo = s.path("photo.jpg");
    let saving = super::sheet(10).rows.iter().find(|r| r.path == photo).map(|r| r.size - r.after).unwrap();
    with_ctl(|c| plan::mark_tried(&mut c.groups, &photo, "Left as it was: no smaller version found".into()));
    let row = super::sheet(10).rows.into_iter().find(|r| r.path == photo).unwrap();
    assert!(!row.ticked && row.note == "Left as it was: no smaller version found", "{}", row.note);
    let counted: u64 = super::pieces().iter().filter(|p| p.ticked || p.suggested).map(|p| p.bytes).sum();
    assert_eq!(counted, before - saving);
    super::tick_all(true);
    assert!(!super::sheet(10).rows.iter().any(|r| r.path == photo && r.ticked), "not ticked by itself again");
    super::tick_file(&photo);
    assert!(super::sheet(10).rows.iter().any(|r| r.path == photo && r.ticked), "but by hand");
}

#[test]
fn clean_up_asks_how_to_shrink_and_the_second_press_starts() {
    let s = shown();
    let ui = &s.page.ui;
    ui.show().unwrap();
    ui.set_clean(true);
    crate::cleanup::connect(ui);
    let started = Rc::new(std::cell::Cell::new(0));
    let n = started.clone();
    s.state().on_start(move || n.set(n.get() + 1));
    let clean = ui.global::<crate::CleanState>();
    assert_eq!((clean.get_slab(), clean.get_can_act()), (crate::cleanup::SHRINK, true));

    // The first press only asks, and changes nothing.
    clean.invoke_act();
    s.page.wait(300);
    assert!(s.state().get_ask());
    assert_eq!(started.get(), 0);
    let press = |k: slint::platform::Key| {
        s.page.hold(k);
        s.page.let_go(k);
        s.page.wait(100);
    };
    press(slint::platform::Key::Escape);
    assert!(!s.state().get_ask());
    assert_eq!(started.get(), 0);

    // The keyboard is on Shrink: pressing again starts with what is chosen.
    clean.invoke_act();
    s.page.wait(300);
    press(slint::platform::Key::Return);
    assert_eq!(started.get(), 1);
    // A run that did not start leaves the question open, one that did closes it.
    after_launch(None);
    assert!(s.state().get_ask());
    after_launch(Some(false));
    assert!(!s.state().get_ask());
}

#[test]
fn one_click_is_enough_for_a_switch_and_to_close_the_question() {
    use slint::platform::{PointerEventButton, WindowEvent};
    let s = shown();
    let ui = &s.page.ui;
    ui.show().unwrap();
    ui.set_clean(true);
    crate::cleanup::connect(ui);
    s.state().set_ask(true);
    s.page.wait(300);
    let flips = Rc::new(std::cell::Cell::new(0));
    let n = flips.clone();
    s.state().on_lower_fps_toggled(move || n.set(n.get() + 1));
    let click = |x: f32, y: f32| {
        let (position, button) = (slint::LogicalPosition::new(x, y), PointerEventButton::Left);
        for e in [WindowEvent::PointerMoved { position }, WindowEvent::PointerPressed { position, button }, WindowEvent::PointerReleased { position, button }] {
            ui.window().dispatch_event(e);
        }
        s.page.wait(200);
    };
    // The keyboard is on Shrink, not on the switch.
    click(936.0, 545.0);
    assert_eq!(flips.get(), 1, "the first click counts");
    click(500.0, 120.0);
    assert!(s.state().get_ask(), "the card is no way out");
    click(100.0, 400.0);
    assert!(!s.state().get_ask(), "next to the card is");
}
