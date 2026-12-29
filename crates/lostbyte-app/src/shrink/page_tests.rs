//! The shrink pop-up over a plan of real (temporary) files, and the line of runs.

use std::fs;
use std::sync::Mutex;

use lostbyte_shrink::video::{Quality, VideoKind};
use slint::ComponentHandle;

use super::*;
use crate::list_scroll_tests::Page;

/// What every test's queues told, by the run's number: there is no event loop to bring it.
pub(super) static EVENTS: Mutex<Vec<(u64, QueueEvent)>> = Mutex::new(Vec::new());

struct Shown {
    page: Page,
    dir: tempfile::TempDir,
}

const VIDEOS: [&str; 3] = ["VID_1.mp4", "clip.mp4", "game.DVR.mp4"];

/// Three videos and a photo, dropped on the window. On disk they are tiny, for the plan big.
fn shown() -> Shown {
    plan_of(true)
}

/// The same files as a scan finds them.
fn scanned() -> Shown {
    plan_of(false)
}

fn plan_of(dropped: bool) -> Shown {
    let page = Page::empty();
    let dir = tempfile::tempdir().unwrap();
    jobs::TEST_JOURNAL.set(Some(dir.path().join("log").join("journal.jsonl")));
    for (i, name) in VIDEOS.iter().enumerate() {
        fs::File::create(dir.path().join(name)).unwrap().set_len(300 - i as u64).unwrap();
    }
    fs::File::create(dir.path().join("photo.jpg")).unwrap().set_len(5).unwrap();
    lists::connect(&page.ui);
    connect(&page.ui);
    let s = Shown { page, dir };
    with_ctl(|c| {
        if dropped {
            c.enter_files();
            c.dropped = VIDEOS.iter().chain(&["photo.jpg"]).map(|n| s.path(n)).collect();
        }
        c.phase = 3;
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
fn deleting_all_that_was_dropped_closes_the_pop_up() {
    let s = shown();
    s.state().set_ask(true);
    fs::remove_dir_all(s.dir.path()).unwrap();
    on_deleted(&[s.dir.path().to_path_buf()], None);
    assert!(!s.state().get_ask());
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
fn why_nothing_was_deleted_shows_in_the_pop_up() {
    let s = shown();
    crate::preview::connect(&s.page.ui);
    s.state().set_ask(true);
    crate::preview::note("Another operation is still running.");
    s.page.wait(100);
    assert_eq!(s.state().get_drop_note(), "Another operation is still running.");
    assert_eq!(s.names().len(), 4, "the list stays");
}

#[test]
fn the_status_line_says_why_when_the_last_file_is_gone() {
    let s = shown();
    fs::remove_dir_all(s.dir.path()).unwrap();
    on_deleted(&[s.dir.path().to_path_buf()], Some("clip.mp4 is no longer there."));
    assert_eq!(s.state().get_phase(), 0);
    assert_eq!(s.page.ui.get_status(), "clip.mp4 is no longer there.");
    assert_eq!(s.state().get_drop_note(), "");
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
fn the_preview_opens_the_pop_up_for_its_file() {
    let s = scanned();
    crate::preview::connect(&s.page.ui);
    let p = s.page.ui.global::<crate::PreviewState>();
    let photo = s.path("new.jpg");
    fs::File::create(&photo).unwrap().set_len(6 << 20).unwrap();
    fs::write(s.path("notes.txt"), "x").unwrap();
    crate::preview::open(vec![photo.clone(), s.path("notes.txt"), s.path("clip.mp4")], 0);
    assert_eq!(p.get_shrink_state(), 1);
    p.invoke_step(1);
    assert_eq!(p.get_shrink_state(), 0, "a text file cannot be shrunk");
    assert!(ask_for(vec![s.path("notes.txt")]).is_err());
    p.invoke_step(-1);
    p.invoke_shrink_file();
    assert!(!p.get_open() && s.state().get_ask());
    assert_eq!(with_ctl(|c| c.dropped.clone()), std::slice::from_ref(&photo));
    assert_eq!(ask_for(vec![photo.clone()]), Ok(1));
    assert_eq!(with_ctl(|c| c.dropped.len()), 1, "once");
    // One that waits is not taken again.
    with_ctl(|c| c.queued.insert(norm_path(&s.path("clip.mp4"))));
    crate::preview::open(vec![s.path("clip.mp4")], 0);
    assert_eq!(p.get_shrink_state(), 2);
    assert!(ask_for(vec![s.path("clip.mp4")]).is_err());
}

#[test]
fn the_clean_up_list_ticks_what_the_pop_up_shrinks() {
    let s = scanned();
    // Photos need no other program; the videos of this plan do.
    let names = |sheet: &crate::cleanup::Sheet| sheet.rows.iter().map(|r| (r.name.clone(), r.ticked)).collect::<Vec<_>>();
    with_ctl(|c| c.groups.iter_mut().for_each(|g| g.unavailable = None));
    let sheet = super::sheet(10);
    let gives: Vec<u64> = sheet.rows.iter().map(|r| r.size - r.after).collect();
    assert!(gives.len() == 4 && gives.is_sorted_by(|a, b| a >= b), "{gives:?}");
    assert_eq!(sheet.gives, with_ctl(|c| totals(c).saving), "the same as the pop-up");
    assert!(sheet.can_act);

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
    let s = scanned();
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
    let s = scanned();
    let ui = &s.page.ui;
    ui.show().unwrap();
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
}

/// PNG pictures that shrink, as a scan finds them.
fn pictures(names: &[&str]) -> Shown {
    let s = scanned();
    for n in names {
        fs::write(s.path(n), jobs::tests::stored_png(200, 200)).unwrap();
    }
    let mut found = plan::Collected::default();
    found.groups[Kind::Png.index()].extend(names.iter().map(|n| plan::Found {
        path: s.path(n),
        rel: (*n).into(),
        size: fs::metadata(s.path(n)).unwrap().len(),
        origin: None,
        done: false,
    }));
    with_ctl(|c| {
        let groups = plan::estimate_fast(&found, &Capabilities::default(), &options::Options::default(), c.video(), true);
        c.land(groups, Capabilities::default(), None);
    });
    refresh(&s.page.ui);
    s
}

impl Shown {
    /// Brings the queue's news until `done`.
    fn until(&self, what: &str, done: impl Fn(&Ctl) -> bool) {
        for _ in 0..2000 {
            let serial = with_ctl(|c| c.run.as_ref().map(|r| r.serial));
            let news: Vec<_> = EVENTS.lock().unwrap().extract_if(.., |e| Some(e.0) == serial).collect();
            news.into_iter().for_each(|(serial, e)| on_event(serial, e));
            self.page.wait(20);
            if with_ctl(|c| done(c)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what}: {:?}", with_ctl(|c| (c.line_note.clone(), c.start_error.clone(), c.line.len(), c.run.as_ref().map(|r| (r.finished, r.ended)))));
    }

    /// Shrinks these files alone, through the pop-up.
    fn shrink(&self, names: &[&str]) {
        tick_all(false);
        names.iter().for_each(|n| tick_file(&self.path(n)));
        ask(&self.page.ui);
        assert!(self.state().get_can_start(), "{}", self.state().get_start_text());
        start_run();
        assert_eq!(self.state().get_start_error(), "");
        assert!(!self.state().get_ask());
    }

    fn on_disk(&self) -> Vec<Vec<String>> {
        let names = |r: &SavedRun| line::left(r).map(file_name).collect();
        line::load(&journal_path(), &[]).unwrap().iter().map(names).collect()
    }
}

#[test]
fn a_second_shrink_waits_for_the_first_and_follows_it() {
    let s = pictures(&["a.png", "b.png", "c.png"]);
    let size = fs::metadata(s.path("b.png")).unwrap().len();
    s.shrink(&["a.png"]);
    // Held, so that the others surely come while it goes.
    hold();
    s.shrink(&["b.png"]);
    let row = super::sheet(10).rows.into_iter().find(|r| r.path == s.path("b.png")).unwrap();
    assert!(!row.available && !row.ticked && row.note == WAITS, "{}", row.note);
    tick_file(&s.path("b.png"));
    tick_all(true);
    assert_eq!(super::sheet(10).ticked, 1, "only what does not wait");
    s.shrink(&["c.png"]);
    assert_eq!(s.on_disk(), [["b.png"], ["c.png"]]);
    assert_eq!(s.state().get_line().row_count(), 2);
    assert!(is_queued(&s.path("B.PNG")));

    s.state().invoke_line_remove(0);
    assert_eq!(s.on_disk(), [["c.png"]]);
    assert!(!is_queued(&s.path("b.png")), "it can be asked for again");
    with_ctl(|c| c.run.as_ref().unwrap().handle.resume());
    s.until("the next one follows", |c| c.line.is_empty() && !c.running());
    let now = |n: &str| fs::metadata(s.path(n)).unwrap().len();
    assert!(now("a.png") < size && now("c.png") < size);
    assert_eq!(now("b.png"), size, "taken out of the line");
    assert!(s.on_disk().is_empty() && with_ctl(|c| c.queued.is_empty()));
    assert_eq!(super::pieces().len(), 1, "only the one that is left");
}

#[test]
fn after_a_cancelled_or_stopped_run_the_line_waits_for_a_word() {
    let s = pictures(&["a.png", "b.png"]);
    let size = fs::metadata(s.path("b.png")).unwrap().len();
    s.shrink(&["a.png"]);
    hold();
    s.shrink(&["b.png"]);
    s.state().invoke_cancel();
    s.until("ends", |c| !c.running());
    assert_eq!(with_ctl(|c| c.line.len()), 1);
    assert_eq!(s.state().get_wait_title(), "A shrink waits");
    assert_eq!(fs::metadata(s.path("b.png")).unwrap().len(), size);
    s.state().invoke_start_now();
    s.until("goes on", |c| c.line.is_empty() && !c.running());
    assert!(fs::metadata(s.path("b.png")).unwrap().len() < size);
    assert_eq!(s.state().get_wait_title(), "");
}

/// Another LostByte window may change the line on disk at any time.
#[test]
fn taking_a_run_out_keeps_what_another_window_added() {
    let s = pictures(&["a.png", "b.png", "c.png", "d.png"]);
    s.shrink(&["a.png"]);
    hold();
    s.shrink(&["b.png"]);
    s.shrink(&["c.png"]);
    // The other window put a run in front and one behind.
    let mut line = line::load(&journal_path(), &[]).unwrap();
    let mut other = line[0].clone();
    other.id += 1000;
    other.jobs[0].path = s.path("d.png");
    line.insert(0, other.clone());
    other.id += 1000;
    line.push(other);
    line::save(&journal_path(), &line).unwrap();
    // The first row on show here is still b.png.
    s.state().invoke_line_remove(0);
    assert_eq!(s.on_disk(), [["d.png"], ["c.png"], ["d.png"]]);
    assert_eq!(s.state().get_line().row_count(), 3, "all of it is on show now");
    // One that the other window took out already: nothing else goes in its place.
    let line = line::load(&journal_path(), &[]).unwrap();
    line::save(&journal_path(), &line[1..]).unwrap();
    s.state().invoke_line_remove(0);
    assert_eq!(s.on_disk(), [["c.png"], ["d.png"]]);
    // A line that cannot be read is left as it is.
    let file = line::path(&journal_path());
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    s.state().invoke_line_remove(0);
    assert!(s.state().get_line_note().starts_with("Could not read"), "{}", s.state().get_line_note());
    assert_eq!(with_ctl(|c| c.line.len()), 2);
    fs::remove_dir(&file).unwrap();
    s.state().invoke_cancel();
    s.until("ends", |c| !c.running());
}

#[test]
fn tight_disk_mode_says_that_originals_do_not_come_back() {
    let s = pictures(&["a.png", "b.png"]);
    let png = [(s.path("a.png"), 1000)];
    let video = [(s.path("clip.mp4"), 1000)];
    tick_all(false);
    tick_file(&s.path("a.png"));
    ask(&s.page.ui);
    assert!(!s.state().get_deletes() && !deletes_originals(&png, modes::Mode::Both));
    s.state().invoke_tight_toggled();
    assert!(s.state().get_deletes(), "the pop-up says so");
    // A video always loses some quality, so its original goes to the Recycle Bin.
    assert!(deletes_originals(&png, modes::Mode::Compress) && !deletes_originals(&video, modes::Mode::Both));
    tick_file(&s.path("a.png"));
    assert!(!s.state().get_deletes(), "nothing is ticked");
    s.state().invoke_close_ask();

    s.shrink(&["a.png"]);
    s.until("done", |c| !c.running());
    let note = s.state().get_current_note();
    assert!(note.contains("cannot be undone") && !note.contains("Undo any"), "{note}");
    let log = journal_path();
    let entries = lostbyte_shrink::queue::open_journal(&log).unwrap().entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert!(lostbyte_shrink::queue::undo(&log, entries[0].id, &*recycler()).is_err(), "and it is true");

    s.state().invoke_tight_toggled();
    s.shrink(&["b.png"]);
    s.until("done", |c| !c.running());
    assert!(s.state().get_current_note().ends_with("Undo any of them on History."), "{}", s.state().get_current_note());
}

/// Holds the run that goes. One that is over already leaves nothing to test, so that is an error.
fn hold() {
    with_ctl(|c| {
        let handle = &c.run.as_ref().expect("a run goes").handle;
        handle.pause();
        assert!(!handle.snapshot().finished, "the run was over before it could be held: give it more to do");
    });
}

/// Undoes every shrink in the change log, as History does.
fn undo_all() -> usize {
    let log = journal_path();
    let entries = lostbyte_shrink::queue::open_journal(&log).unwrap().entries().unwrap();
    entries.iter().for_each(|e| lostbyte_shrink::queue::undo(&log, e.id, &*recycler()).unwrap());
    entries.len()
}

#[test]
fn a_waiting_file_that_changes_or_goes_away_is_handled_as_it_is_then() {
    let s = pictures(&["a.png", "b.png", "c.png", "d.png"]);
    let before = fs::read(s.path("a.png")).unwrap();
    s.shrink(&["a.png"]);
    hold();
    s.shrink(&["b.png"]);
    s.shrink(&["c.png", "d.png"]);
    let newer = jobs::tests::stored_png(150, 150);
    fs::write(s.path("b.png"), &newer).unwrap();
    fs::remove_file(s.path("c.png")).unwrap();
    with_ctl(|c| c.run.as_ref().unwrap().handle.resume());
    s.until("all had their turn", |c| c.line.is_empty() && !c.running());
    let shrunk = fs::read(s.path("b.png")).unwrap();
    assert!(shrunk.len() < newer.len());
    assert!(!s.path("c.png").exists(), "a deleted file does not come back");
    assert!(fs::metadata(s.path("d.png")).unwrap().len() < before.len() as u64, "and does not stop the next one");
    assert_eq!(undo_all(), 3);
    assert_eq!(fs::read(s.path("a.png")).unwrap(), before);
    assert_eq!(fs::read(s.path("b.png")).unwrap(), newer, "the original kept is the newer one");
    assert_eq!(fs::read(s.path("d.png")).unwrap(), before);
}

#[test]
fn cancelling_loses_no_original() {
    let names = ["a.png", "b.png", "c.png", "d.png"];
    let s = pictures(&names);
    let before = fs::read(s.path("a.png")).unwrap();
    s.shrink(&names[..3]);
    hold();
    s.shrink(&names[3..]);
    s.state().invoke_cancel();
    s.until("ends", |c| !c.running());
    assert_eq!(s.on_disk(), [["d.png"]], "the line stays");
    assert_eq!(fs::read(s.path("d.png")).unwrap(), before);
    // Each of the others is done and can be undone, or was never touched.
    let done = names[..3].iter().filter(|n| fs::read(s.path(n)).unwrap() != before).count();
    assert_eq!(undo_all(), done);
    for n in names {
        assert_eq!(fs::read(s.path(n)).unwrap(), before, "{n}");
    }
    let files = fs::read_dir(s.dir.path()).unwrap().filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "png")).count();
    assert_eq!(files, names.len(), "nothing is left lying about");
}

#[test]
fn the_same_file_is_never_taken_twice() {
    let s = pictures(&["a.png", "b.png"]);
    let file = |n: &str| (s.path(n), 1000);
    s.shrink(&["a.png"]);
    hold();
    let again = |files: Vec<(PathBuf, u64)>| start_files(files, modes::Mode::Both);
    assert!(again(vec![file("a.png")]).is_err(), "it is being shrunk");
    assert_eq!(again(vec![file("b.png"), file("b.png"), file("B.PNG"), file("a.png")]), Ok((1, true)));
    assert_eq!(s.on_disk(), [["b.png"]]);
    assert!(again(vec![file("b.png")]).is_err(), "it waits already");
    with_ctl(|c| c.run.as_ref().unwrap().handle.resume());
    s.until("done", |c| c.line.is_empty() && !c.running());
    assert_eq!(undo_all(), 2, "one change for each file");
}

/// The right-click menu's way in, which starts at once.
#[test]
fn files_in_a_folder_that_is_left_out_are_not_taken() {
    let s = pictures(&["a.png", "b.png"]);
    let before = fs::read(s.path("a.png")).unwrap();
    let out = s.path("Left out");
    fs::create_dir(&out).unwrap();
    fs::rename(s.path("a.png"), out.join("a.png")).unwrap();
    options::change(|o| o.exclude = vec![out.clone()]);
    let file = |p: PathBuf| (p, 1000);
    assert!(start_files(vec![file(out.join("a.png"))], modes::Mode::Both).is_err());
    assert!(with_ctl(|c| !c.running() && c.line.is_empty()));
    assert_eq!(start_files(vec![file(out.join("a.png")), file(s.path("b.png"))], modes::Mode::Both).map(|r| r.0), Ok(1));
    s.until("done", |c| c.line.is_empty() && !c.running());
    options::change(|o| o.exclude.clear());
    assert_eq!(fs::read(out.join("a.png")).unwrap(), before);
    assert_eq!(undo_all(), 1);
}

#[test]
fn what_waits_is_there_after_a_restart_and_starts_at_its_time() {
    let s = pictures(&["a.png", "b.png", "c.png"]);
    let size = fs::metadata(s.path("a.png")).unwrap().len();
    s.shrink(&["b.png"]);
    hold();
    s.shrink(&["a.png"]);
    s.state().invoke_cancel();
    s.until("ends", |c| !c.running());
    // With a time set, pressing Shrink does not start anything either.
    s.state().invoke_start_later("23:00".into());
    s.shrink(&["c.png"]);
    assert_eq!((s.on_disk(), s.page.ui.get_page()), (vec![vec!["a.png".to_string()], vec!["c.png".into()]], 1));
    assert!(s.state().get_wait_title().starts_with("Starts at"), "{}", s.state().get_wait_title());
    s.page.wait(500);
    assert!(with_ctl(|c| !c.running()));

    // Another start of LostByte: only the disk knows.
    with_ctl(|c| {
        (c.line, c.start_at) = (Vec::new(), None);
        c.mark_queued();
    });
    show_waiting(&s.page.ui, check_waiting(), true);
    assert!(is_queued(&s.path("a.png")));
    assert_eq!(s.state().get_wait_title(), "2 shrinks wait", "it never starts by itself after a restart");

    s.state().invoke_start_later("half past".into());
    assert!(s.state().get_line_note().starts_with("Type a time"));
    s.state().invoke_start_later("23:00".into());
    assert!(s.state().get_start_at_text().starts_with("Starts at"));
    s.state().invoke_start_later_off();
    assert_eq!(s.state().get_start_at_text(), "");
    s.state().invoke_start_later("23:00".into());
    // The time comes; the clock is looked at once a minute.
    with_ctl(|c| c.start_at = Some(crate::clock::now()));
    s.page.wait(61_000);
    s.until("started", |c| c.line.is_empty() && !c.running());
    assert!(fs::metadata(s.path("a.png")).unwrap().len() < size);
    assert_eq!(s.state().get_start_at_text(), "");
}

#[test]
fn a_time_set_while_it_runs_stops_it_until_then() {
    let s = pictures(&["a.png", "b.png"]);
    s.shrink(&["a.png", "b.png"]);
    hold();
    s.state().invoke_start_later("23:00".into());
    s.until("stops", |c| !c.running());
    let left = with_ctl(|c| c.saved.as_ref().map_or(0, |v| v.files_left));
    if left == 0 {
        // Both were done before the pause: nothing is left to start.
        assert_eq!(s.state().get_start_at_text(), "");
        return;
    }
    assert!(s.state().get_wait_title().starts_with("Starts at"));
    with_ctl(|c| c.start_at = Some(crate::clock::now()));
    s.page.wait(61_000);
    s.until("goes on", |c| !c.waits() && !c.running());
}

#[test]
fn stop_after_files_counts_across_the_line() {
    let s = pictures(&["a.png", "b.png", "c.png"]);
    s.shrink(&["a.png"]);
    hold();
    s.shrink(&["b.png"]);
    s.shrink(&["c.png"]);
    let done = with_ctl(|c| c.run.as_ref().unwrap().handle.snapshot().finished);
    if done {
        return; // too fast to be asked
    }
    s.state().invoke_auto_files_edited(2);
    s.state().invoke_auto_mode_chosen(1);
    with_ctl(|c| c.run.as_ref().unwrap().handle.resume());
    s.until("two of them", |c| !c.running() && c.line.len() == 1);
    s.page.wait(200);
    assert!(with_ctl(|c| !c.running()), "the third one waits");
}

#[test]
fn dropped_files_leave_the_ticks_of_free_up_alone() {
    let s = scanned();
    let ticks = || super::sheet(10).rows.iter().map(|r| (r.name.clone(), r.ticked)).collect::<Vec<_>>();
    with_ctl(|c| c.groups.iter_mut().for_each(|g| g.unavailable = None));
    tick_file(&s.path("photo.jpg"));
    let before = ticks();
    let picture = s.path("new.png");
    fs::write(&picture, jobs::tests::stored_png(100, 100)).unwrap();
    on_drop_hover(&s.page.ui, true);
    assert!(s.state().get_drop_hover());
    on_file_dropped(&s.page.ui, picture.clone());
    s.page.wait(200);
    assert!(s.state().get_ask() && !s.state().get_drop_hover());
    assert_eq!(with_ctl(|c| c.dropped.clone()), std::slice::from_ref(&picture));
    assert_eq!(ticks(), before);
    // Ticking on Free up reaches the scan's plan, also now.
    tick_file(&s.path("photo.jpg"));
    assert_ne!(ticks(), before);
    tick_file(&s.path("photo.jpg"));
    s.state().invoke_close_ask();
    assert!(!s.state().get_ask() && !s.state().get_has_dropped());
    assert_eq!(ticks(), before);
    assert_eq!(s.names().len(), 4);
}

#[test]
fn one_click_is_enough_for_a_switch_and_to_close_the_question() {
    use slint::platform::{PointerEventButton, WindowEvent};
    let s = scanned();
    let ui = &s.page.ui;
    ui.show().unwrap();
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
    click(936.0, 605.0);
    assert_eq!(flips.get(), 1, "the first click counts");
    click(500.0, 120.0);
    assert!(s.state().get_ask(), "the card is no way out");
    click(100.0, 400.0);
    assert!(!s.state().get_ask(), "next to the card is");
}
