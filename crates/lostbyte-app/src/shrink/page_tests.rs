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
        let o = options::Options::default();
        let mut found = plan::Collected::default();
        for (kind, names) in [(Kind::Video, &VIDEOS[..]), (Kind::Jpeg, &["photo.jpg"][..])] {
            found.groups[kind.index()].extend(names.iter().zip([300u64, 299, 298]).map(|(n, mb)| plan::Found {
                path: self.path(n),
                rel: (*n).into(),
                size: mb << 20,
                origin: None,
            }));
        }
        plan::estimate_fast(&found, &Capabilities::default(), &o, c.video(), true)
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
    on_settings_changed(&s.page.ui, &prefs);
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
    preview.invoke_delete_file();
    assert!(ask.get_confirm_open());
    ask.invoke_confirm_cancel();
    for (gone, open) in [("clip.mp4", true), ("VID_1.mp4", false)] {
        fs::remove_file(s.path(gone)).unwrap();
        crate::preview::on_deleted(&[s.path(gone)], None);
        assert_eq!(preview.get_open(), open);
    }
}
