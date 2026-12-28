//! Shrink page: builds the shrink plan from the scan tree and runs it on the engine's queue
//! (`lostbyte_shrink::queue`). Talks to ui/shrink.slint through the `ShrinkState` global. The
//! logic lives in `shrink/plan.rs` (what to shrink, estimates), `shrink/jobs.rs` (plan to queue
//! jobs, journal path, recycler) and `shrink/space.rs` (free space for the bar).

#[path = "shrink/jobs.rs"]
mod jobs;
#[path = "shrink/options.rs"]
pub(crate) mod options;
#[path = "shrink/modes.rs"]
pub(crate) mod modes;
#[path = "shrink/list.rs"]
mod list;
#[path = "shrink/own.rs"]
mod own;
#[cfg(test)]
#[path = "shrink/e2e.rs"]
mod e2e;
#[path = "shrink/plan.rs"]
pub(crate) mod plan;
pub(crate) use plan::Kind;
#[path = "shrink/space.rs"]
pub(crate) mod space;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lostbyte_core::classify::Labels;
use lostbyte_core::deleted::is_gone;
use lostbyte_core::format;
use lostbyte_core::tree::Tree;
use lostbyte_shrink::queue::{
    CpuLimit, JobId, JobState, Queue, QueueEvent, QueueHandle, SavedRun, Stage, StartError, discard_saved_run, load_saved_run,
};
use lostbyte_shrink::video::{Preset, Tuning, auto};
use slint::{Color, ComponentHandle, FilterModel, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};

use self::options::VideoSettings;
use self::plan::{Capabilities, Group};
use crate::filetype::Bucket;
use crate::analyze_lists::norm_path;
use crate::{AppWindow, lists, RunFile, RunGroup, ShrinkFile, ShrinkGroup, ShrinkState, VideoCodecCard};

pub use self::jobs::{journal_path, recycler};

/// Files listed under an opened group before "Show all".
const FEW_FILES: usize = 10;
/// Initial files shown for explicitly dropped/picked folders so all videos are visible at once.
const DROPPED_FEW_FILES: usize = 24;
/// Upper bound for "Show all" (the list is a plain layout, not virtualized).
const MAX_FILES: usize = 300;

/// Files shown in the "Current file" card; more running at once are counted under it.
const CURRENT_SHOWN: usize = 4;

/// Filters of the progress view's file list.
const RUN_FILTERS: [&str; 4] = ["All", "Running", "Done", "Issues"];

/// The "Stop on its own" choices of the progress view.
const AUTO_STOP: [&str; 4] = ["Never", "Files", "Time", "Hours"];

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Finished,
    Cancelled,
    /// Stopped with files left: they are saved and can be resumed.
    Stopped,
}

/// "Stop on its own" settings; kept across runs so the last choice comes back.
#[derive(Debug, Clone, PartialEq)]
struct AutoStop {
    /// Index into `AUTO_STOP`.
    mode: usize,
    files: u32,
    hours: u32,
    /// What was typed for "At a time", and the parsed clock time.
    at_text: String,
    at: Option<(u32, u32)>,
}

impl Default for AutoStop {
    fn default() -> Self {
        AutoStop { mode: 0, files: 3, hours: 2, at_text: "23:00".into(), at: Some((23, 0)) }
    }
}

/// The saved run waiting to be resumed, as the page shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedSummary {
    files_total: usize,
    files_left: usize,
    files_done: usize,
    bytes_saved: u64,
    /// When its last session ended (unix seconds).
    stopped: Option<u64>,
    sessions: usize,
}

impl SavedSummary {
    fn of(run: &SavedRun) -> SavedSummary {
        SavedSummary {
            files_total: run.files_total(),
            files_left: run.files_left(),
            files_done: run.files_done(),
            bytes_saved: run.bytes_saved(),
            stopped: run.sessions.last().and_then(|s| s.stopped),
            sessions: run.sessions.len(),
        }
    }
}

/// Where one queue job stands, as far as the page has heard.
#[derive(Debug, Clone, PartialEq)]
enum JobView {
    Pending,
    Running(Live),
    Done { saved: u64, note: Option<String> },
    Skipped(String),
    Failed(String),
    Cancelled,
    /// Stopped part-way; still to do when the run is resumed.
    Stopped,
}

impl JobView {
    fn is_final(&self) -> bool {
        !matches!(self, JobView::Pending | JobView::Running(_) | JobView::Stopped)
    }
}

/// A running job: its stage, and for a video encode the fraction, speed and time left.
#[derive(Debug, Clone, PartialEq)]
struct Live {
    since: Instant,
    stage: Stage,
    fraction: Option<f32>,
    speed: Option<f32>,
    eta: Option<Duration>,
}

impl Live {
    fn new(stage: Stage) -> Live {
        Live { since: Instant::now(), stage, fraction: None, speed: None, eta: None }
    }
}

type RunFiles = FilterModel<Rc<VecModel<RunFile>>, Box<dyn Fn(&RunFile) -> bool>>;

/// The run in progress, or the last one until its summary is closed.
struct Run {
    /// Tells this run's events from a later run's.
    serial: u64,
    handle: QueueHandle,
    /// The plan's jobs; queue job id = index.
    jobs: Vec<plan::Job>,
    ids: HashMap<PathBuf, JobId>,
    views: Vec<JobView>,
    /// Running jobs, oldest start first.
    running: Vec<JobId>,
    total_bytes: u64,
    finished: usize,
    finished_bytes: u64,
    shrunk: usize,
    freed: u64,
    skipped: usize,
    failed: usize,
    cancelled: usize,
    /// One row per job (index = job id) for the progress view's list, updated in place.
    rows: Rc<VecModel<RunFile>>,
    /// `rows` through the list's filter.
    shown: Rc<RunFiles>,
    filter: Rc<std::cell::Cell<i32>>,
    /// Time spent running, pauses excluded; refreshed by the tick and frozen at the end.
    elapsed: Duration,
    /// Redraws the clocks and busy files once a second while the run goes.
    tick: Option<Timer>,
    paused: bool,
    cancelling: bool,
    /// Time left from the queue's throughput, refreshed about once a second.
    eta: Option<Duration>,
    eta_at: Instant,
    /// Set once the queue has finished.
    ended: Option<End>,
    stopping: bool,
    /// Video segments kept, per job, for encodes that run in segments.
    segments: Vec<Option<(usize, usize)>>,
    /// Stop at this moment (unix seconds): "At a time" or "After hours".
    deadline: Option<u64>,
}

/// UI-thread state of the page.
#[derive(Default)]
struct Ctl {
    ui: Option<Weak<AppWindow>>,
    /// Bumped for every new tree, so a late estimate for an old tree is dropped.
    generation: u64,
    root: Option<PathBuf>,
    groups: Vec<Group>,
    caps: Capabilities,
    expanded: Option<usize>,
    show_all: bool,
    /// Expert mode and CPU limit of the estimates.
    estimated_with: (bool, u8),
    /// Where something was deleted: a plan being worked out may still list it.
    deleted: Vec<PathBuf>,
    /// Current 6-mode video index: 0=AV1 Fast, 1=AV1 Slow, 2=H.265 Fast, 3=H.265 Slow, 4=H.264 Fast, 5=H.264 Slow.
    video_mode: usize,
    tree: Option<Arc<Tree>>,
    /// Deep scan labels of `tree`: Windows is left out, programs keep their media untouched.
    labels: Option<Arc<Labels>>,
    free: Option<(u64, u64)>,
    run: Option<Run>,
    runs: u64,
    /// Set when an option changed what the plan holds; the plan is rebuilt after the update.
    replan: bool,
    /// Why the last Start was refused (not enough space...); cleared by any plan change.
    start_error: String,
    scan_watch: Option<Timer>,
    /// A stopped run waiting to be resumed.
    saved: Option<SavedSummary>,
    /// Discard was clicked once; the next click drops the saved run.
    discard_armed: bool,
    auto: AutoStop,
    /// Dropped or picked files/folders currently shown instead of the scanned drive tree.
    dropped: Vec<PathBuf>,
    /// Burst buffer for multi-file OS drops before flushing into `add_dropped_paths`.
    drop_batch: Vec<PathBuf>,
    drop_timer: Option<Timer>,
    /// Whether OS files are currently being dragged over the Shrink page.
    drop_hover: bool,
    /// Feedback shown when dropped items have no shrinkable files or a run is active.
    drop_note: String,
    /// True when another LostByte instance currently holds `run.lock`.
    external_locked: bool,
    /// One-shot flag set when relaunched by the updater with `--auto-resume`.
    auto_resume: bool,
    /// The window was closed during a run: quit once the run has stopped.
    quit_after_run: bool,
}

thread_local! {
    static CTL: RefCell<Ctl> = RefCell::new(Ctl::default());
}

fn with_ctl<R>(f: impl FnOnce(&mut Ctl) -> R) -> R {
    CTL.with(|c| f(&mut c.borrow_mut()))
}

/// Connects the Shrink page's callbacks. Called once at startup.
pub fn connect(ui: &AppWindow) {
    let prefs = crate::settings::current();
    with_ctl(|c| {
        c.ui = Some(ui.as_weak());
        c.estimated_with = (prefs.shrink_expert, prefs.cpu_percent);
    });
    list::register();
    let s = ui.global::<ShrinkState>();
    own::connect(&s);
    s.set_phase(0);

    s.on_group_toggled(|i| {
        update(|c| {
            c.start_error.clear();
            if let Some(g) = c.groups.get_mut(i as usize) {
                g.selected = !g.selected;
            }
        })
    });
    s.on_preset_chosen(|i, p| {
        update(|c| {
            c.start_error.clear();
            c.choose_preset(i as usize, p.max(0) as usize)
        })
    });
    s.on_video_mode_chosen(|m| {
        let mode = (m.max(0) as usize).min(options::VIDEO_MODE_COUNT - 1);
        update(|c| {
            c.start_error.clear();
            if plan::video_mode_available(mode, &c.caps) {
                c.choose_video_mode(mode);
            }
        });
    });
    s.on_expert_crf_edited(|v| {
        let crf = v.clamp(18, 40) as u32;
        update(|c| {
            c.start_error.clear();
            options::change(|o| o.expert_crf = crf);
            c.reestimate_videos();
        });
    });
    s.on_expert_speed_edited(|v| {
        let speed = v.clamp(1, 10) as u32;
        update(|c| {
            c.start_error.clear();
            options::change(|o| o.expert_speed = speed);
        });
    });
    s.on_expert_audio_chosen(|v| {
        let idx = (v.max(0) as usize).min(options::AUDIO_BITRATES_KBPS.len() - 1);
        update(|c| {
            c.start_error.clear();
            options::change(|o| o.expert_audio = idx);
            c.reestimate_videos();
        });
    });
    s.on_expand_toggled(|i| {
        update(|c| {
            let i = i as usize;
            c.expanded = if c.expanded == Some(i) { None } else { Some(i) };
            c.show_all = false;
        })
    });
    s.on_file_toggled(|j| {
        update(|c| {
            c.start_error.clear();
            let Some(item) = c
                .expanded
                .and_then(|g| c.groups.get_mut(g))
                .and_then(|g| g.items.get_mut(j as usize))
            else {
                return;
            };
            // While running, unticking a file that is still queued drops it from the queue.
            if let Some(run) = c.run.as_ref().filter(|r| r.ended.is_none())
                && let Some(&id) = run.ids.get(&item.path)
            {
                if item.selected && run.handle.cancel_job(id) {
                    item.selected = false;
                }
                return;
            }
            item.selected = !item.selected;
            item.user_override = Some(item.selected);
        })
    });
    s.on_more_files_clicked(|| update(|c| c.show_all = !c.show_all));
    s.on_option_chosen(|which, value| {
        let v = value.max(0) as usize;
        match which {
            0 => change_option(|o| o.min_saving = v),
            1 => change_option(|o| o.vmaf = v),
            2 => change_option(|o| o.video_smaller = v == 1),
            _ => {}
        }
    });
    s.set_min_saving_choices(strings(&options::MIN_SAVING_PILLS));
    s.set_vmaf_choices(strings(&options::VMAF_PILLS));
    s.set_audio_choices(strings(&options::AUDIO_BITRATE_PILLS));
    s.set_exclude_text(options::folders_text(&options::current().exclude).into());
    with_ctl(|c| c.video_mode = options::current().video_mode);
    s.on_tight_toggled(|| change_option(|o| o.tight_disk = !o.tight_disk));
    s.on_lower_fps_toggled(|| change_option(|o| o.lower_fps = !o.lower_fps));
    s.on_file_delete(|row| lists::act_on(lists::SHRINK, row, "recycle"));
    s.on_file_settings(|row| lists::act_on(lists::SHRINK, row, ""));
    s.on_exclude_edited(|text| change_option(|o| o.exclude = options::parse_folders(&text)));
    s.on_start(start_run);
    s.on_pause(|| {
        update(|c| {
            if let Some(run) = c.run.as_mut().filter(|r| r.ended.is_none()) {
                if run.paused {
                    run.handle.resume();
                } else {
                    run.handle.pause();
                }
                run.paused = !run.paused;
            }
        })
    });
    // The CPU slider in the run strip: applies to the running queue at once (0 = paused).
    s.on_cpu_edited(|v| {
        let changed = with_ctl(|c| match c.run.as_ref().filter(|r| r.ended.is_none()) {
            Some(run) => {
                run.handle.cpu().set(v.clamp(0, 100) as u8);
                true
            }
            None => false,
        });
        if changed {
            with_ui(|ui| with_ctl(|c| render_run(&ui, c)));
        }
    });
    s.on_cancel(|| {
        update(|c| {
            if let Some(run) = c.run.as_mut().filter(|r| r.ended.is_none()) {
                run.handle.cancel();
                run.cancelling = true;
            }
        })
    });
    s.on_stop(|| {
        update(|c| {
            if let Some(run) = c.run.as_mut().filter(|r| r.ended.is_none()) {
                run.handle.stop();
                run.stopping = true;
            }
        })
    });
    s.on_resume_saved(resume_saved);
    s.on_recheck_external(|| {
        let locked = lostbyte_shrink::queue::is_run_locked(&journal_path());
        let saved = if locked { None } else { check_saved_run() };
        with_ui(|ui| {
            set_external_locked(&ui, locked);
            if !locked {
                show_saved(&ui, saved, false);
            }
        });
    });
    s.on_discard_saved(|| {
        update(|c| {
            if c.running() {
                return;
            }
            if !c.discard_armed {
                c.discard_armed = true;
                return;
            }
            c.discard_armed = false;
            match discard_saved_run(&journal_path()) {
                Ok(()) => c.saved = None,
                Err(e) => c.start_error = format!("Could not discard the stopped run: {e}"),
            }
        })
    });
    s.set_auto_choices(strings(&AUTO_STOP));
    s.on_auto_mode_chosen(|m| {
        update(|c| {
            c.auto.mode = (m.max(0) as usize).min(AUTO_STOP.len() - 1);
            apply_auto_stop(c, true);
        })
    });
    s.on_auto_files_edited(|n| {
        update(|c| {
            c.auto.files = n.clamp(1, 9999) as u32;
            apply_auto_stop(c, true);
        })
    });
    s.on_auto_hours_edited(|n| {
        update(|c| {
            c.auto.hours = n.clamp(1, 240) as u32;
            apply_auto_stop(c, true);
        })
    });
    s.on_auto_time_edited(|text| {
        update(|c| {
            c.auto.at_text = text.to_string();
            c.auto.at = crate::clock::parse_clock(&text);
            apply_auto_stop(c, true);
        })
    });
    s.on_skip_file(|id| {
        update(|c| {
            if let Some(run) = c.run.as_ref().filter(|r| r.ended.is_none()) {
                run.handle.cancel_job(id.max(0) as JobId);
            }
        })
    });
    s.on_run_filter_chosen(|f| {
        update(|c| {
            if let Some(run) = &c.run {
                run.set_filter(f.clamp(0, RUN_FILTERS.len() as i32 - 1));
            }
        })
    });
    s.on_dismiss(|| {
        update(|c| {
            if c.run.as_ref().is_some_and(|r| r.ended.is_some()) {
                c.run = None;
            }
        })
    });
    s.on_resume_stopped(|| {
        let ended = with_ctl(|c| c.run.as_ref().and_then(|r| r.ended));
        if ended == Some(End::Stopped) {
            with_ctl(|c| c.run = None);
            resume_saved();
        }
    });
    let weak = ui.as_weak();
    s.on_go_analyze(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_page(0);
        }
    });
    let weak = ui.as_weak();
    s.on_go_settings(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_page(4);
        }
    });
    let weak = ui.as_weak();
    s.on_pick_files(move || {
        if let Some(ui) = weak.upgrade() {
            let start = picker_start(&ui);
            crate::folder_picker::pick_files(&ui, &start, |ui, paths| {
                if !paths.is_empty() {
                    add_dropped_paths(ui, paths);
                }
            });
        }
    });
    let weak = ui.as_weak();
    s.on_pick_folder(move || {
        if let Some(ui) = weak.upgrade() {
            let start = picker_start(&ui);
            crate::folder_picker::pick(&ui, &start, |ui, folder| {
                if let Some(f) = folder {
                    add_dropped_paths(ui, vec![PathBuf::from(f)]);
                }
            });
        }
    });
    let weak = ui.as_weak();
    s.on_clear_dropped(move || {
        if let Some(ui) = weak.upgrade() {
            clear_dropped(&ui);
        }
    });

    // Test hook for screenshots: open the Shrink (1) or History (3) page right away.
    match std::env::var("LOSTBYTE_PAGE").as_deref() {
        Ok("1") => ui.set_page(1),
        Ok("3") => ui.set_page(3),
        _ => {}
    }
    prewarm_capabilities();
    refresh(ui);
}

/// Forgets the dropped files and goes back to the plan of the scan, if there is one.
fn clear_dropped(ui: &AppWindow) {
    let (tree, labels) = with_ctl(|c| {
        c.dropped.clear();
        c.drop_batch.clear();
        c.drop_note.clear();
        c.start_error.clear();
        (c.tree.clone(), c.labels.clone())
    });
    if tree.is_some() {
        on_tree(ui, tree, labels);
    } else {
        with_ctl(|c| {
            c.generation += 1;
            c.groups.clear();
            c.expanded = None;
            c.show_all = false;
            c.root = None;
        });
        ui.global::<ShrinkState>().set_phase(0);
        refresh(ui);
    }
}

/// A scan finished (or was cleared with `None`): rebuild the plan from the new tree.
pub fn on_tree(ui: &AppWindow, tree: Option<Arc<Tree>>, labels: Option<Arc<Labels>>) {
    let generation = with_ctl(|c| {
        c.generation += 1;
        c.dropped.clear();
        c.drop_batch.clear();
        c.drop_note.clear();
        c.groups.clear();
        c.expanded = None;
        c.show_all = false;
        c.root = None;
        c.tree = tree.clone();
        c.labels = labels.clone();
        c.generation
    });
    let s = ui.global::<ShrinkState>();
    let Some(tree) = tree.filter(|t| !t.is_empty()) else {
        // A scan is starting (or gave nothing). Fall back to the empty state if no tree comes.
        s.set_phase(if ui.get_scanning() { 1 } else { 0 });
        s.set_phase_text("The plan appears here when the scan finishes.".into());
        watch_scan(ui, generation);
        refresh(ui);
        return;
    };

    let root = PathBuf::from(tree.name(tree.root()).as_ref());
    let opts = options::current();
    with_ctl(|c| c.root = Some(root.clone()));
    s.set_drive(root.display().to_string().into());
    s.set_phase(2);
    s.set_phase_text("Preparing shrink plan…".into());
    refresh(ui);

    std::thread::Builder::new()
        .name("shrink-plan".into())
        .spawn(move || {
            let labels = labels.filter(|l| l.fits(&tree)).unwrap_or_else(|| {
                Arc::new(lostbyte_core::classify::label_tree(
                    &tree,
                    &lostbyte_core::classify::Context {
                        places: lostbyte_core::classify::Places::this_pc(),
                        installed: Vec::new(),
                    },
                ))
            });
            let mut collected = plan::collect(&tree, &labels, &opts);
            if let Ok(entries) = lostbyte_shrink::queue::open_journal(&journal_path()).and_then(|j| j.entries()) {
                collected.drop_already_shrunk(&plan::shrunk_sizes(&entries));
            }
            show_plans(collected, &opts, space::free_and_total(&root), generation, false);
        })
        .expect("spawn shrink-plan thread");
}

/// Shows an instant plan of `collected`, then the better one, unless a newer plan than
/// `generation` was asked for. Runs on the planning thread. `explicit`: dropped files.
fn show_plans(collected: plan::Collected, opts: &options::Options, free: Option<(u64, u64)>, generation: u64, explicit: bool) {
    let video = opts.video(crate::settings::current().shrink_expert);
    let with_mode = |available: bool| VideoSettings { mode: if available { video.mode } else { options::DEFAULT_VIDEO_MODE }, ..video };

    // Phase 1: a zero-I/O plan (< 30 ms), with the capabilities if they are known already.
    let cached = capabilities_cached().cloned();
    let first = with_mode(cached.as_ref().is_none_or(|caps| plan::video_mode_available(video.mode, caps)));
    let caps = cached.unwrap_or_default();
    let groups = plan::estimate_fast(&collected, &caps, opts, first, explicit);
    show_plan(generation, move |c| {
        c.replace(groups, caps, free, first.mode);
        c.expanded = first_to_expand(c, explicit);
    });

    // Phase 2: resolve capabilities (disk-cached / parallel GPU probe) and refine estimates in parallel.
    let caps = capabilities().clone();
    let better = with_mode(plan::video_mode_available(video.mode, &caps));
    let groups = plan::estimate(collected, &caps, opts, better, explicit);
    show_plan(generation, move |c| {
        c.replace(groups, caps, free, better.mode);
        c.expanded = c.expanded.or_else(|| first_to_expand(c, explicit));
    });
    if !explicit {
        let _ = slint::invoke_from_event_loop(move || {
            if with_ctl(|c| c.generation == generation) {
                autostart_for_demo();
            }
        });
    }
}

/// Changes the page to a new plan with `f`, on the UI thread.
fn show_plan(generation: u64, f: impl FnOnce(&mut Ctl) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        let fresh = with_ctl(|c| {
            let fresh = c.generation == generation;
            if fresh {
                f(c);
            }
            fresh
        });
        if fresh {
            with_ui(|ui| {
                ui.global::<ShrinkState>().set_phase(3);
                refresh(&ui);
            });
            crate::trim_memory();
        }
    });
}

/// The group a new plan opens: the videos, or for dropped files the first with any.
fn first_to_expand(c: &Ctl, explicit: bool) -> Option<usize> {
    c.groups.iter().take(if explicit { usize::MAX } else { 1 }).position(|g| !g.items.is_empty())
}

/// Carries group toggles, ticks the user changed and videos' own settings over to a plan that
/// takes the place of `old`: better estimates, or more files dropped in. The rest takes the new
/// plan's defaults. Files dropped over a scan's plan keep only their settings: dropping a file
/// asks for it, ticked or not before.
fn merge_selection_state(old: &[Group], refined: &mut [Group]) {
    if old.is_empty() {
        return;
    }
    for (old_g, new_g) in old.iter().zip(refined.iter_mut()) {
        let same_files = old_g.explicit == new_g.explicit;
        if same_files {
            new_g.selected = old_g.selected;
        }
        if old_g.items.is_empty() || new_g.items.is_empty() {
            continue;
        }
        let changed: HashMap<&Path, &plan::Item> = old_g
            .items
            .iter()
            .filter(|i| i.user_override.is_some() || i.own() != plan::OwnSettings::default())
            .map(|i| (i.path.as_path(), i))
            .collect();
        if changed.is_empty() {
            continue;
        }
        for item in &mut new_g.items {
            let Some(old) = changed.get(item.path.as_path()) else { continue };
            // A tick from before the file was shrunk does not ask to shrink it again.
            if same_files && old.done == item.done {
                item.selected = old.user_override.unwrap_or(item.selected);
                item.user_override = old.user_override;
            }
            if let Some(v) = item.video.as_mut() {
                v.own = old.own();
            }
        }
    }
}

static CAPS: OnceLock<Capabilities> = OnceLock::new();

/// FFmpeg and encoder detection runs once per app session (disk-cached + parallel GPU probes).
fn capabilities() -> &'static Capabilities {
    CAPS.get_or_init(Capabilities::detect)
}

/// Non-blocking check for already-detected capabilities.
fn capabilities_cached() -> Option<&'static Capabilities> {
    CAPS.get()
}

/// Warms encoder capabilities quietly in the background at app startup.
fn prewarm_capabilities() {
    if CAPS.get().is_some() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("shrink-caps".into())
        .spawn(|| {
            let _ = capabilities();
        });
}

/// While a scan runs, checks now and then whether it ended without a tree (failed or
/// cancelled), and shows the empty state then.
fn watch_scan(ui: &AppWindow, generation: u64) {
    let timer = Timer::default();
    let weak = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(ui) = weak.upgrade() else { return };
        let current = with_ctl(|c| c.generation == generation);
        let s = ui.global::<ShrinkState>();
        if !current {
            with_ctl(|c| c.scan_watch = None);
            return;
        }
        if ui.get_scanning() {
            s.set_phase(1);
        } else if s.get_phase() == 1 {
            s.set_phase(0);
        }
    });
    with_ctl(|c| c.scan_watch = Some(timer));
}

fn with_ui(f: impl FnOnce(AppWindow)) {
    if let Some(ui) = with_ctl(|c| c.ui.clone()).and_then(|w| w.upgrade()) {
        f(ui);
    }
}

fn picker_start(ui: &AppWindow) -> String {
    let from_ctl = with_ctl(|c| c.root.clone());
    if let Some(r) = from_ctl.filter(|p| p.is_dir()) {
        return r.display().to_string();
    }
    let p = ui.get_path().to_string();
    if std::path::Path::new(&p).is_dir() {
        p
    } else {
        String::new()
    }
}

/// Called from the window event hook when OS files are dragged over (or leave) the Shrink tab.
pub fn on_drop_hover(ui: &AppWindow, hovering: bool) {
    let changed = with_ctl(|c| {
        if c.running() && hovering {
            return None;
        }
        if c.drop_hover != hovering {
            c.drop_hover = hovering;
            Some(hovering)
        } else {
            None
        }
    });
    if let Some(val) = changed {
        ui.global::<ShrinkState>().set_drop_hover(val);
    }
}

/// Called from the window event hook for each dropped file/folder on the Shrink tab.
/// Debounces bursts of dropped files (60 ms) into a single plan build.
pub fn on_file_dropped(ui: &AppWindow, path: PathBuf) {
    let ui_weak = ui.as_weak();
    let busy = with_ctl(|c| {
        c.drop_hover = false;
        if c.running() {
            c.drop_note = "Wait for the current shrink run to finish before adding files.".into();
            return true;
        }
        c.drop_batch.push(path);
        let timer = Timer::default();
        timer.start(TimerMode::SingleShot, Duration::from_millis(60), move || {
            let paths = with_ctl(|c| std::mem::take(&mut c.drop_batch));
            if !paths.is_empty()
                && let Some(ui) = ui_weak.upgrade()
            {
                add_dropped_paths(&ui, paths);
            }
        });
        c.drop_timer = Some(timer);
        false
    });
    let s = ui.global::<ShrinkState>();
    s.set_drop_hover(false);
    if busy {
        s.set_drop_note("Wait for the current shrink run to finish before adding files.".into());
    }
}

fn drop_label(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        let p = &paths[0];
        if p.is_dir() {
            p.display().to_string()
        } else {
            file_name(p)
        }
    } else {
        format!("{} dropped items", format::count(paths.len() as u64))
    }
}

fn dedup_push(target: &mut Vec<PathBuf>, incoming: Vec<PathBuf>) {
    for p in incoming {
        let key = p.to_string_lossy();
        let exists = target.iter().any(|e| {
            if cfg!(windows) {
                e.to_string_lossy().eq_ignore_ascii_case(&key)
            } else {
                e == &p
            }
        });
        if !exists {
            target.push(p);
        }
    }
}

fn add_dropped_paths(ui: &AppWindow, incoming: Vec<PathBuf>) {
    if incoming.is_empty() {
        return;
    }
    let blocked = with_ctl(|c| {
        if c.running() {
            c.drop_note = "Wait for the current shrink run to finish before adding files.".into();
            return true;
        }
        c.start_error.clear();
        c.drop_note.clear();
        false
    });
    if blocked {
        refresh(ui);
        return;
    }
    let previous = with_ctl(|c| {
        let prev = c.dropped.clone();
        dedup_push(&mut c.dropped, incoming);
        prev
    });
    build_dropped_plan(ui, Some(previous));
}

/// Whether LostByte can shrink the file at `path`, by its name and place.
pub fn can_shrink(path: &Path) -> bool {
    modes::kind_of(path).is_some() && !lostbyte_shrink::is_protected_path(path)
}

/// Whether `path` was put on the page's list, itself or with its folder.
pub fn is_listed(path: &Path) -> bool {
    let wanted = norm_path(path);
    with_ctl(|c| c.dropped.iter().any(|d| wanted.starts_with(norm_path(d))))
}

/// Puts files on the page's list, like dropping them there. Returns how many are new on it, or
/// why nothing was added.
pub fn add_to_list(files: Vec<PathBuf>) -> Result<usize, String> {
    let mut fresh: Vec<PathBuf> = files.into_iter().filter(|p| can_shrink(p)).collect();
    if fresh.is_empty() {
        return Err("LostByte can shrink videos, JPEG and PNG pictures, and PDFs only.".into());
    }
    if with_ctl(|c| c.running()) {
        return Err("A shrink run is going. Add files when it ends.".into());
    }
    fresh.retain(|p| !is_listed(p));
    if fresh.is_empty() {
        return Ok(0);
    }
    // The list leaves some files out, such as those in excluded folders.
    let n = plan::collect_paths(&fresh, &options::current()).total_files();
    if n == 0 {
        return Err("The Shrink list leaves this out: it is in an excluded folder, or too small.".into());
    }
    with_ui(|ui| add_dropped_paths(&ui, fresh));
    Ok(n)
}

fn build_dropped_plan(ui: &AppWindow, revert_on_empty: Option<Vec<PathBuf>>) {
    let (generation, paths, label) = with_ctl(|c| {
        c.generation += 1;
        let paths = c.dropped.clone();
        let label = drop_label(&paths);
        c.root = plan::common_base(&paths);
        (c.generation, paths, label)
    });
    let opts = options::current();
    let s = ui.global::<ShrinkState>();
    s.set_drive(label.into());
    s.set_phase(2);
    s.set_phase_text("Scanning dropped files and folders…".into());
    refresh(ui);

    std::thread::Builder::new()
        .name("shrink-plan".into())
        .spawn(move || {
            let mut collected = plan::collect_paths(&paths, &opts);
            if let Ok(entries) = lostbyte_shrink::queue::open_journal(&journal_path()).and_then(|j| j.entries()) {
                collected.mark_already_shrunk(&plan::shrunk_sizes(&entries));
            }
            let total = collected.total_files();
            if total == 0 {
                let _ = slint::invoke_from_event_loop(move || {
                    let restored_empty = with_ctl(|c| {
                        if c.generation != generation {
                            return None;
                        }
                        if let Some(prev) = revert_on_empty {
                            c.dropped = prev;
                        }
                        c.drop_note = "No shrinkable videos, JPEG/PNG photos, or PDFs found in the dropped items.".into();
                        Some(c.groups.is_empty())
                    });
                    if let Some(is_empty) = restored_empty {
                        with_ui(|ui| {
                            ui.global::<ShrinkState>().set_phase(if is_empty { 0 } else { 3 });
                            refresh(&ui);
                        });
                    }
                });
                return;
            }
            let free = paths
                .first()
                .and_then(|p| if p.is_dir() { Some(p.as_path()) } else { p.parent() })
                .and_then(space::free_and_total);
            show_plans(collected, &opts, free, generation, true);
        })
        .expect("spawn shrink-plan thread");
}

/// Changes the state, then redraws the page (or rebuilds the plan when an option asks).
fn update(f: impl FnOnce(&mut Ctl)) {
    let replan = with_ctl(|c| {
        f(c);
        std::mem::take(&mut c.replan) && !c.running()
    });
    with_ui(|ui| {
        if replan {
            let has_dropped = with_ctl(|c| !c.dropped.is_empty());
            if has_dropped {
                build_dropped_plan(&ui, None);
            } else {
                let (tree, labels) = with_ctl(|c| (c.tree.clone(), c.labels.clone()));
                on_tree(&ui, tree, labels);
            }
        } else {
            refresh(&ui);
        }
    });
}

fn change_option(f: impl FnOnce(&mut options::Options)) {
    update(|c| {
        c.start_error.clear();
        let before = options::current();
        let after = options::change(f);
        if before.min_saving != after.min_saving {
            let video = c.video();
            plan::reapply_min_saving(&mut c.groups, after.min_saving(), video);
        }
        if (before.video_smaller, before.lower_fps) != (after.video_smaller, after.lower_fps) {
            c.reestimate_videos();
        }
        c.replan = before.exclude != after.exclude;
    })
}

/// A setting changed: expert mode and the CPU limit change the estimates. `recolored`: the
/// kinds of files have other colors now.
pub fn on_settings_changed(ui: &AppWindow, s: &crate::settings::Settings, recolored: bool) {
    let now = (s.shrink_expert, s.cpu_percent);
    let changed = with_ctl(|c| {
        let changed = c.estimated_with != now;
        c.estimated_with = now;
        if changed {
            c.reestimate_videos();
        }
        changed
    });
    if changed || recolored {
        refresh(ui);
    }
}

/// Something was deleted at `paths`: what is gone leaves the plan, which stays as it is
/// otherwise. `error`: why some of it could not be deleted.
pub fn on_deleted(paths: &[PathBuf], error: Option<&str>) {
    let mut none_left = false;
    update(|c| {
        c.deleted.extend_from_slice(paths);
        plan::remove_deleted(&mut c.groups, paths);
        c.drop_note = error.unwrap_or_default().into();
        let had_dropped = !c.dropped.is_empty();
        c.dropped.retain(|p| !(paths.iter().any(|d| p.starts_with(d)) && is_gone(p)));
        none_left = had_dropped && c.dropped.is_empty();
    });
    if none_left {
        with_ui(|ui| clear_dropped(&ui));
        // Clearing the list takes the note with it, but this one says why the list is empty.
        if let Some(e) = error {
            update(|c| c.drop_note = e.into());
        }
    }
}

/// The scan on show without what was deleted from it.
pub fn on_tree_changed(tree: Arc<Tree>, labels: Arc<Labels>) {
    with_ctl(|c| {
        c.tree = Some(tree);
        c.labels = Some(labels);
    });
}

/// Whether the run that is going still has to shrink `path`.
pub fn is_queued(path: &Path) -> bool {
    // The same file can be spelled in other letter case here than in the run.
    let wanted = norm_path(path);
    with_ctl(|c| {
        let run = c.run.as_ref().filter(|r| r.ended.is_none());
        run.is_some_and(|r| r.ids.iter().any(|(p, &id)| !r.views[id].is_final() && norm_path(p) == wanted))
    })
}

impl Ctl {
    /// The page's video settings, for the videos without their own.
    fn video(&self) -> VideoSettings {
        VideoSettings { mode: self.video_mode, ..options::current().video(crate::settings::current().shrink_expert) }
    }

    /// Shows a plan that was worked out, without what was deleted in the meantime.
    fn land(&mut self, mut groups: Vec<Group>, caps: Capabilities, free: Option<(u64, u64)>) {
        plan::remove_deleted(&mut groups, &self.deleted);
        self.groups = groups;
        self.caps = caps;
        self.free = free;
    }

    /// Shows a plan in place of the one on show, with what the user chose for its files.
    fn replace(&mut self, mut groups: Vec<Group>, caps: Capabilities, free: Option<(u64, u64)>, video_mode: usize) {
        merge_selection_state(&self.groups, &mut groups);
        self.land(groups, caps, free);
        self.video_mode = video_mode;
        self.reestimate_videos();
    }

    fn reestimate_videos(&mut self) {
        let video = self.video();
        if let Some(g) = self.groups.get_mut(Kind::Video.index()) {
            plan::reestimate_videos(g, video);
        }
    }

    fn choose_video_mode(&mut self, mode: usize) {
        let mode = mode.min(options::VIDEO_MODE_COUNT - 1);
        self.video_mode = mode;
        options::change(|o| o.video_mode = mode);
        self.reestimate_videos();
    }

    fn choose_preset(&mut self, group: usize, preset: usize) {
        if group == Kind::Video.index() {
            if plan::video_mode_available(preset, &self.caps) {
                self.choose_video_mode(preset);
            }
        } else if group == Kind::Jpeg.index() {
            let before = options::current();
            let after = options::change(|o| {
                o.jpeg = preset.min(options::JPEG_CHOICES.len() - 1);
            });
            if after.jpeg != before.jpeg
                && let Some(g) = self.groups.get_mut(Kind::Jpeg.index())
            {
                plan::reestimate_photos(g, plan::jpeg_preset_ratio(after.jpeg));
            }
        } else if group == Kind::Png.index() {
            let before = options::current();
            let after = options::change(|o| {
                o.png = preset.min(options::PNG_CHOICES.len() - 1);
            });
            if after.png != before.png
                && let Some(g) = self.groups.get_mut(Kind::Png.index())
            {
                plan::reestimate_photos(g, plan::png_preset_ratio(after.png));
            }
        }
    }

    fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.ended.is_none())
    }
}

/// Demo hook: `LOSTBYTE_SHRINK_AUTOSTART=1` starts the first plan right away, so the progress
/// view can be captured without clicking. Only with a test journal (`LOSTBYTE_JOURNAL`).
fn autostart_for_demo() {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let wanted = std::env::var_os("LOSTBYTE_SHRINK_AUTOSTART").is_some_and(|v| v == "1")
        && std::env::var_os("LOSTBYTE_JOURNAL").is_some_and(|v| !v.is_empty());
    if wanted && !DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        start_run();
    }
}

fn start_run() {
    let started = with_ctl(|c| {
        if c.running() {
            return None;
        }
        if c.saved.is_some() {
            c.start_error = "A stopped shrink run is waiting above. Resume or discard it before starting a new run.".into();
            return None;
        }
        let jobs = plan::queue(&c.groups, c.video());
        if jobs.is_empty() {
            return None;
        }
        start_jobs(c, jobs)
    });
    after_launch(started);
}

/// Starts a new run of `jobs` with the page's options. Returns what [`launch`] does.
fn start_jobs(c: &mut Ctl, jobs: Vec<plan::Job>) -> Option<bool> {
    let opts = options::current();
    let prefs = crate::settings::current();
    // Each run starts at the Settings default; the strip's slider changes it live.
    let cpu = CpuLimit::new(prefs.cpu_percent);
    let settings = jobs::run_settings(&opts, c.video_mode, prefs.shrink_expert, c.root.as_deref(), &jobs);
    let handle = Queue::start(jobs::planned(&jobs, &opts), jobs::options(&opts, cpu, Some(settings)));
    launch(c, jobs, handle)
}

/// Files picked in a right-click menu, with what to do to them, sent to the same queue as a
/// run of the page (free-space check, change log, undo). Files of a kind the mode does not
/// cover are left out. Returns how many files were queued, or why nothing started.
pub fn start_files(files: Vec<(PathBuf, u64)>, mode: modes::Mode) -> Result<usize, String> {
    let result = with_ctl(|c| {
        if c.running() {
            return Err("A shrink run is going. Add these files when it ends.".to_string());
        }
        if c.saved.is_some() {
            return Err("A stopped shrink run is waiting on the Shrink tab. Resume or discard it first.".to_string());
        }
        let page = c.video();
        let jobs: Vec<plan::Job> = files
            .into_iter()
            .filter(|(p, _)| !lostbyte_shrink::is_protected_path(p))
            .filter_map(|(path, size)| {
                let kind = modes::kind_of(&path).filter(|&k| mode.applies(k))?;
                let ratio = modes::fallback_ratio(kind, mode, plan::video_preset(page.mode));
                let after = ((size as f64) * ratio).round() as u64;
                let rel = c
                    .root
                    .as_deref()
                    .and_then(|r| path.strip_prefix(r).ok())
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                let video = (kind == Kind::Video).then(|| {
                    let tuning = Tuning { kind: auto::kind_of(&path, None), ..page.tuning };
                    VideoSettings { tuning, ..page }
                });
                Some(plan::Job { kind, rel, path, size, after, mode: Some(mode), video })
            })
            .collect();
        if jobs.is_empty() {
            return Err(format!("None of these files can be shrunk with {}.", mode.label()));
        }
        let n = jobs.len();
        match start_jobs(c, jobs) {
            Some(ended) => Ok((n, Some(ended))),
            None => Err(std::mem::take(&mut c.start_error)),
        }
    });
    let (n, ended) = result?;
    after_launch(ended);
    Ok(n)
}

/// The video preset chosen on the page, for the menu's estimates.
pub fn video_preset() -> lostbyte_shrink::video::Preset {
    with_ctl(|c| plan::video_preset(c.video_mode))
}

/// Resumes the stopped run kept next to the change log as a new session.
fn resume_saved() {
    let started = with_ctl(|c| {
        if c.running() {
            return None;
        }
        c.discard_armed = false;
        let mut run = match load_saved_run(&journal_path()) {
            Ok(Some(run)) => run,
            Ok(None) => {
                c.saved = None;
                return None;
            }
            Err(e) => {
                c.start_error = format!("Could not read the stopped run: {e}");
                return None;
            }
        };
        jobs::drop_unknown_jobs(&mut run);
        let (opts, _, expert_on, root) = jobs::settings_of(&run.settings, &options::current());
        let page_jobs = jobs::saved_jobs(&run, root.as_deref(), opts.video(expert_on));
        let cpu_pct = crate::settings::current().cpu_percent;
        let planned = jobs::planned(&page_jobs, &opts);
        let cpu = CpuLimit::new(cpu_pct);
        let handle = Queue::resume(run, planned, jobs::options(&opts, cpu, None));
        let out = launch(c, page_jobs, handle);
        if out.is_some() {
            c.saved = None;
        }
        out
    });
    after_launch(started);
}

fn after_launch(started: Option<bool>) {
    with_ui(|ui| {
        // Clean up's question is answered; what refused to start says why in it.
        if started.is_some() {
            ui.global::<ShrinkState>().set_ask(false);
        }
        refresh(&ui);
        if started == Some(true) {
            crate::history_view::refresh(&ui);
        }
    });
}

/// Shows a run the queue has just started (or refused): `Some(true)` if it already ended.
fn launch(
    c: &mut Ctl,
    jobs: Vec<plan::Job>,
    handle: Result<QueueHandle, StartError>,
) -> Option<bool> {
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            c.start_error = start_error_text(&e);
            return None;
        }
    };
    c.start_error.clear();
    c.runs += 1;
    let serial = c.runs;
    // Subscribe first, then copy the state, so nothing between the two is lost. Events
    // that repeat what the snapshot already shows are ignored by `Run::apply`.
    let events = handle.subscribe();
    let snapshot = handle.snapshot();
    let mut run = Run {
        serial,
        ids: jobs.iter().enumerate().map(|(i, j)| (j.path.clone(), i)).collect(),
        views: vec![JobView::Pending; jobs.len()],
        rows: Rc::new(VecModel::default()),
        shown: Rc::new(FilterModel::new(Rc::new(VecModel::default()), Box::new(|_: &RunFile| true))),
        filter: Rc::new(std::cell::Cell::new(0)),
        elapsed: Duration::ZERO,
        tick: None,
        running: Vec::new(),
        total_bytes: jobs.iter().map(|j| j.size).sum(),
        segments: snapshot.jobs.iter().map(|j| j.segments).collect(),
        jobs,
        handle,
        finished: 0,
        finished_bytes: 0,
        shrunk: 0,
        freed: 0,
        skipped: 0,
        failed: 0,
        cancelled: 0,
        paused: snapshot.paused,
        cancelling: snapshot.cancelling,
        stopping: snapshot.stopping,
        eta: None,
        eta_at: Instant::now(),
        ended: None,
        deadline: None,
    };
    run.build_rows();
    for job in snapshot.jobs {
        match job.state {
            JobState::Pending => {}
            JobState::Running { stage, fraction, speed, eta } => {
                run.started(job.id);
                if let Some(JobView::Running(live)) = run.views.get_mut(job.id) {
                    *live = Live { stage, fraction, speed, eta, ..Live::new(stage) };
                }
                run.refresh_row(job.id);
            }
            state => run.finish(job.id, &state, &mut c.groups),
        }
    }
    run.elapsed = snapshot.totals.elapsed;
    if snapshot.finished {
        // Everything ended before we listened (tiny queue): show the summary now.
        run.ended = Some(if run.cancelling {
            End::Cancelled
        } else if run.stopping && run.views.iter().any(|v| matches!(v, JobView::Pending | JobView::Stopped)) {
            End::Stopped
        } else {
            End::Finished
        });
        run.running.clear();
        c.run = Some(run);
        return Some(true);
    }
    run.tick = Some(start_tick(serial));
    c.run = Some(run);
    // "Stop on its own" is set per session: a resumed run does not stop again by itself.
    c.auto.mode = 0;
    apply_auto_stop(c, false);
    // The queue's events arrive on a channel; forward them to the UI thread.
    let forward = std::thread::Builder::new().name("shrink-events".into()).spawn(move || {
        for e in events.iter() {
            let _ = slint::invoke_from_event_loop(move || on_event(serial, e));
        }
    });
    if let Err(e) = forward {
        if let Some(run) = &c.run {
            run.handle.cancel();
        }
        c.run = None;
        c.start_error = format!("Could not follow the queue: {e}");
        return None;
    }
    Some(false)
}

/// Hands the "Stop on its own" choice to the running queue: a file count goes to the
/// queue itself, a clock time or a number of hours becomes a deadline the tick checks.
/// `changed`: the user just changed it (hours count from now then).
fn apply_auto_stop(c: &mut Ctl, changed: bool) {
    let auto = c.auto.clone();
    let Some(run) = c.run.as_mut().filter(|r| r.ended.is_none()) else { return };
    let now = crate::clock::now();
    run.handle.stop_after((auto.mode == 1).then_some(auto.files as usize));
    run.deadline = match auto.mode {
        2 => auto.at.map(|(h, m)| crate::clock::next_at(now, h, m)),
        3 if changed || run.deadline.is_none() => Some(now + u64::from(auto.hours) * 3600),
        3 => run.deadline,
        _ => None,
    };
}

/// The message under the Start button when the queue refuses to start.
fn start_error_text(e: &StartError) -> String {
    match e {
        StartError::NotEnoughSpace {
            path,
            needed,
            available,
        } => format!(
            "Not enough free space to start: {} needs {} free while it is shrunk, and there is {}. Free some space or leave the biggest files out.",
            file_name(path),
            format::bytes(*needed),
            format::bytes(*available)
        ),
        StartError::Journal(err) => {
            format!("Could not open the change log, so nothing was changed: {err}")
        }
        StartError::Thread(err) => format!("Could not start shrinking: {err}"),
        StartError::SavedRun(err) => format!("Could not keep the run on disk, so nothing was changed: {err}"),
        StartError::AlreadyRunning => {
            "Another LostByte instance is currently shrinking files. Wait for it to finish or click 'Stop and save' there first.".into()
        }
    }
}

/// Redraws the progress view once a second while run `serial` goes (clocks, busy files).
fn start_tick(serial: u64) -> Timer {
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let live = with_ctl(|c| match c.run.as_mut().filter(|r| r.serial == serial && r.ended.is_none()) {
            Some(run) => {
                if run.deadline.is_some_and(|d| crate::clock::now() >= d) && !run.stopping {
                    run.deadline = None;
                    run.handle.stop();
                    run.stopping = true;
                }
                run.elapsed = run.handle.totals().elapsed;
                for id in run.running.clone() {
                    run.refresh_row(id);
                }
                true
            }
            None => false,
        });
        if live {
            with_ui(|ui| with_ctl(|c| render_run(&ui, c)));
        }
    });
    timer
}

impl Run {
    /// Fills `rows` with every job as waiting and sets up the filtered view of it.
    fn build_rows(&mut self) {
        let rows: Vec<RunFile> = (0..self.jobs.len()).map(|id| self.row(id)).collect();
        self.rows = Rc::new(VecModel::from(rows));
        let filter = Rc::clone(&self.filter);
        self.shown = Rc::new(FilterModel::new(
            Rc::clone(&self.rows),
            Box::new(move |r: &RunFile| filter_keeps(filter.get(), r.state)),
        ));
    }

    fn set_filter(&self, f: i32) {
        if self.filter.get() != f {
            self.filter.set(f);
            self.shown.reset();
        }
    }

    /// The list row for job `id` as it stands.
    fn row(&self, id: JobId) -> RunFile {
        let job = &self.jobs[id];
        let (folder, name) = split_rel(&job.rel);
        let view = &self.views[id];
        let mut r = RunFile {
            id: id as i32,
            name: name.into(),
            folder: folder.into(),
            size: format::bytes(job.size).into(),
            swatch: swatch(job.kind),
            ..RunFile::default()
        };
        match view {
            JobView::Pending => {
                r.state = 0;
                r.tag = "Waiting".into();
                r.detail = format!("{} · about {} saved", capitalize(jobs::step_label(job.kind, job.preset())), format::bytes(job.size.saturating_sub(job.after))).into();
                r.can_skip = self.ended.is_none();
                if self.ended == Some(End::Stopped) {
                    r.tag = "For later".into();
                    r.detail = "Not started · goes on when you resume".into();
                }
            }
            JobView::Running(live) => {
                r.state = 1;
                let (tag, detail) = live_text(job.kind, job.preset(), live);
                r.tag = tag.into();
                r.detail = detail.into();
                if let Some(f) = live.fraction.filter(|_| live.stage == Stage::Shrinking) {
                    r.has_percent = true;
                    r.percent = f.clamp(0.0, 1.0);
                }
                if let Some(speed) = live.speed.filter(|_| live.stage == Stage::Shrinking) {
                    r.speed = format!("{} real time", speed_text(speed)).into();
                }
                // Only a video encode can be stopped part-way; other files finish quickly.
                r.can_skip = job.kind == Kind::Video && live.stage == Stage::Shrinking;
            }
            JobView::Done { saved, note } => {
                r.state = 2;
                r.tag = format!("Saved {}", format::bytes(*saved)).into();
                r.detail = match note {
                    Some(n) => n.clone(),
                    None => format!("{} → {}", format::bytes(job.size), format::bytes(job.size.saturating_sub(*saved))),
                }
                .into();
            }
            JobView::Skipped(reason) => {
                r.state = 3;
                r.tag = "Skipped".into();
                r.detail = capitalize(reason).into();
            }
            JobView::Failed(error) => {
                r.state = 4;
                r.tag = "Failed".into();
                r.detail = capitalize(error).into();
            }
            JobView::Cancelled => {
                r.state = 5;
                r.tag = "Left out".into();
                r.detail = "Not changed".into();
            }
            JobView::Stopped => {
                r.state = 0;
                r.tag = "Stopped".into();
                r.detail = match self.segments.get(id).copied().flatten() {
                    Some((k, t)) if k > 0 => format!("{} · goes on from there when you resume", kept_text(k, t)),
                    _ => "Not changed yet · goes on when you resume".to_string(),
                }
                .into();
            }
        }
        if let Some(text) = self.segments.get(id).copied().flatten().map(|(k, t)| kept_text(k, t))
            && !matches!(view, JobView::Done { .. })
        {
            r.kept = text.into();
        }
        if let Some((k, t)) = self.segments.get(id).copied().flatten()
            && matches!(view, JobView::Running(_))
        {
            r.seg_kept = k as i32;
            r.seg_total = t as i32;
        }
        r
    }

    /// "In this run": one line per kind of file, with how far it got and what it saved.
    fn groups(&self) -> Vec<RunGroup> {
        Kind::ALL
            .iter()
            .filter_map(|&kind| {
                let ids: Vec<usize> = (0..self.jobs.len()).filter(|&i| self.jobs[i].kind == kind).collect();
                if ids.is_empty() {
                    return None;
                }
                let done = ids.iter().filter(|&&i| self.views[i].is_final()).count();
                let saved: u64 = ids
                    .iter()
                    .map(|&i| match &self.views[i] {
                        JobView::Done { saved, .. } => *saved,
                        _ => 0,
                    })
                    .sum();
                let title = match kind {
                    Kind::Video => "Videos",
                    Kind::Jpeg => "JPEG photos",
                    Kind::Png => "PNG images",
                    Kind::Pdf => "PDFs",
                };
                Some(RunGroup {
                    title: title.into(),
                    detail: format!("{} of {} done", format::count(done as u64), format::count(ids.len() as u64)).into(),
                    saved: format::bytes(saved).into(),
                    swatch: swatch(kind),
                })
            })
            .collect()
    }

    fn refresh_row(&self, id: JobId) {
        if id < self.rows.row_count() {
            self.rows.set_row_data(id, self.row(id));
        }
    }

    fn started(&mut self, id: JobId) {
        if let Some(v @ JobView::Pending) = self.views.get_mut(id) {
            *v = JobView::Running(Live::new(Stage::Shrinking));
            self.running.push(id);
            self.refresh_row(id);
        }
    }

    fn stage(&mut self, id: JobId, stage: Stage) {
        if let Some(JobView::Running(live)) = self.views.get_mut(id) {
            *live = Live { since: live.since, ..Live::new(stage) };
            self.refresh_row(id);
        }
    }

    fn progress(&mut self, id: JobId, fraction: f32, speed: Option<f32>, eta: Option<Duration>) {
        if let Some(JobView::Running(live)) = self.views.get_mut(id)
            && live.stage == Stage::Shrinking
        {
            live.fraction = Some(fraction.clamp(0.0, 1.0));
            live.speed = speed;
            live.eta = eta;
            self.refresh_row(id);
        }
    }

    /// Records a final state once (the snapshot and the events may both report it).
    fn finish(&mut self, id: JobId, state: &JobState, groups: &mut [Group]) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.is_final() {
            return;
        }
        let job = &self.jobs[id];
        *view = match state {
            JobState::Done { saved, note, .. } => {
                self.shrunk += 1;
                self.freed += saved;
                plan::remove_path(groups, &job.path);
                JobView::Done { saved: *saved, note: note.clone() }
            }
            JobState::Skipped { reason } => {
                self.skipped += 1;
                let reason = reason.trim_start_matches("skipped: ");
                plan::mark_tried(groups, &job.path, format!("Left as it was: {reason}"));
                JobView::Skipped(reason.to_string())
            }
            JobState::Failed { error } => {
                self.failed += 1;
                let error = error.trim_start_matches("failed: ");
                plan::mark_tried(groups, &job.path, format!("Could not shrink it: {error}"));
                JobView::Failed(error.to_string())
            }
            JobState::Cancelled => {
                self.cancelled += 1;
                JobView::Cancelled
            }
            JobState::Stopped => JobView::Stopped,
            JobState::Pending | JobState::Running { .. } => return,
        };
        self.running.retain(|&r| r != id);
        if !matches!(self.views[id], JobView::Stopped) {
            self.finished += 1;
            self.finished_bytes += job.size;
        }
        self.refresh_row(id);
    }

    fn segments(&mut self, id: JobId, kept: usize, total: usize) {
        if let Some(s) = self.segments.get_mut(id) {
            *s = (total > 0).then_some((kept, total));
            self.refresh_row(id);
        }
    }
}

/// Whether list filter `f` (0 all, 1 running, 2 done, 3 issues) shows a row in `state`.
fn filter_keeps(f: i32, state: i32) -> bool {
    match f {
        1 => state == 1,
        2 => state == 2,
        3 => state >= 3,
        _ => true,
    }
}

/// The tag and detail of a running file: a percent with speed and time left for a video
/// encode, otherwise the stage and how long it has been at it (no made-up percent).
fn live_text(kind: Kind, preset: Preset, live: &Live) -> (String, String) {
    let secs = live.since.elapsed().as_secs_f64();
    match live.stage {
        Stage::Shrinking => match live.fraction {
            Some(f) => {
                let mut detail = vec![capitalize(jobs::step_label(kind, preset))];
                if let Some(speed) = live.speed {
                    detail.push(format!("{} speed", speed_text(speed)));
                }
                match live.eta {
                    // The encoder flushes its last frames after the position reaches the end.
                    _ if f >= 0.99 => detail.push("finishing".into()),
                    Some(eta) if eta >= Duration::from_secs(1) => detail.push(format!("{} left", clock_text(eta.as_secs_f64()))),
                    _ => {}
                }
                (format!("{}%", (f * 100.0).floor()), detail.join(" · "))
            }
            None => {
                let tag = match kind {
                    Kind::Video => "Starting",
                    Kind::Pdf => "Repacking",
                    Kind::Jpeg | Kind::Png => "Optimizing",
                };
                let what = if kind == Kind::Video { "starting the encode".to_string() } else { jobs::step_label(kind, preset).to_string() };
                (tag.into(), format!("{} · {}", capitalize(&what), clock_text(secs)))
            }
        },
        Stage::Verifying => (
            "Verifying".into(),
            format!("{} · {}", if kind == Kind::Video { "Checking the new video plays and matches" } else { "Checking the smaller copy" }, clock_text(secs)),
        ),
        Stage::SwappingIn => ("Swapping in".into(), format!("Putting the smaller copy in place · {}", clock_text(secs))),
    }
}

/// "2.3×", and more digits for a crawl, which would read "0.0×".
fn speed_text(speed: f32) -> String {
    match speed {
        s if s < 0.01 => "under 0.01×".into(),
        s if s < 0.1 => format!("{s:.2}×"),
        s => format!("{s:.1}×"),
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// A stopwatch reading: "12 s", "4 min 10 s", "1 h 5 min".
fn clock_text(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

fn on_event(serial: u64, e: QueueEvent) {
    let mut finished = false;
    update(|c| {
        let Ctl {
            run,
            groups,
            root,
            free,
            saved,
            ..
        } = c;
        let Some(run) = run.as_mut().filter(|r| r.serial == serial) else {
            return;
        };
        match e {
            QueueEvent::JobStarted { id } => run.started(id),
            QueueEvent::JobStage { id, stage } => run.stage(id, stage),
            QueueEvent::JobProgress { id, fraction, speed, eta } => run.progress(id, fraction, speed, eta),
            QueueEvent::JobFinished { id, state } => run.finish(id, &state, groups),
            QueueEvent::Paused => run.paused = true,
            QueueEvent::Resumed => run.paused = false,
            QueueEvent::Cancelling => run.cancelling = true,
            QueueEvent::Stopping => run.stopping = true,
            QueueEvent::JobSegments { id, kept, total } => run.segments(id, kept, total),
            QueueEvent::QueueFinished { totals, stopped } => {
                run.ended = Some(if stopped {
                    End::Stopped
                } else if run.cancelling {
                    End::Cancelled
                } else {
                    End::Finished
                });
                run.deadline = None;
                run.elapsed = totals.elapsed;
                run.tick = None;
                run.running.clear();
                run.paused = false;
                if let Some(root) = root.as_ref() {
                    *free = space::free_and_total(root).or(*free);
                }
                if stopped {
                    *saved = load_saved_run(&journal_path()).ok().flatten().map(|r| SavedSummary::of(&r));
                }
                finished = true;
            }
        }
        if run.ended.is_none() && run.eta_at.elapsed() >= Duration::from_secs(1) {
            run.eta = run.handle.totals().eta;
            run.eta_at = Instant::now();
        }
    });
    if finished {
        with_ui(|ui| {
            crate::history_view::refresh(&ui);
            crate::updater::on_shrink_run_finished(&ui);
            // The originals went to the Recycle Bin.
            crate::temp_files_view::measure_bin();
        });
        if with_ctl(|c| c.quit_after_run) {
            let _ = slint::quit_event_loop();
        }
    }
}

// ---------------------------------------------------------------------------------------
// Rendering the state into ShrinkState

fn refresh(ui: &AppWindow) {
    CTL.with(|c| render(ui, &c.borrow()));
    crate::gain::changed();
}

/// The files of the plan, for the total of what can be freed.
pub fn pieces() -> Vec<crate::gain::Piece> {
    with_ctl(|c| {
        listed(c)
            .map(|(g, i)| crate::gain::piece(&i.path, i.saving(), g.selected && i.selected, i.suggested()))
            .collect()
    })
}

/// What the Clean up mode lists and ticks: files that shrink, in groups that can run here.
fn listed(c: &Ctl) -> impl Iterator<Item = (&Group, &plan::Item)> {
    let groups = c.groups.iter().filter(|g| g.unavailable.is_none());
    groups.flat_map(|g| g.items.iter().filter(move |i| i.saving() > 0 && g.takes(i)).map(move |i| (g, i)))
}

/// The plan for the Clean up mode, the `limit` files with the most to give listed.
pub fn sheet(limit: usize) -> crate::cleanup::Sheet {
    with_ctl(|c| {
        let (running, saved) = (c.running(), c.saved.is_some());
        let mut all: Vec<(&Group, &plan::Item)> = listed(c).collect();
        all.sort_by(|(_, a), (_, b)| b.saving().cmp(&a.saving()).then_with(|| a.path.cmp(&b.path)));
        let more = all.iter().skip(limit).fold((0, 0), |(n, sum), (_, i)| (n + 1, sum + i.saving()));
        let mut sheet = crate::cleanup::Sheet {
            more,
            all: crate::cleanup::all_of(all.iter().map(|(g, i)| (g.selected && i.selected, i.suggested()))),
            run: running || saved,
            ..Default::default()
        };
        for job in plan::queue(&c.groups, c.video()) {
            let gives = job.size.saturating_sub(job.after);
            sheet.ticked += 1;
            sheet.gives += gives;
            crate::cleanup::add_to_drive(&mut sheet.drives, &job.path, gives);
        }
        sheet.can_act = sheet.run || (sheet.ticked > 0 && !c.external_locked);
        sheet.note = if running {
            String::new() // the strip says it
        } else if saved {
            "A stopped shrink run waits. Resume or discard it first.".into()
        } else if c.external_locked {
            "Another LostByte window is shrinking files. Wait until it is done.".into()
        } else if !c.start_error.is_empty() {
            c.start_error.clone()
        } else {
            // Files that could shrink if a tool were there.
            let out = |g: &Group| Some(format!("{} are left out. {}.", many(g.kind), g.unavailable.as_deref().filter(|_| !g.items.is_empty())?.trim_end_matches('.')));
            c.groups.iter().filter_map(out).collect::<Vec<_>>().join(" ")
        };
        sheet.rows = all
            .iter()
            .take(limit)
            .map(|(g, i)| crate::cleanup::Row {
                path: i.path.clone(),
                name: split_rel(&i.rel).1.to_string(),
                size: i.size,
                after: i.after,
                files: 1,
                ticked: g.selected && i.selected,
                available: !sheet.run && !c.external_locked,
                note: i.tried.iter().cloned().chain(i.done.then(|| "Already shrunk by LostByte".into())).chain(i.warnings().iter().cloned()).collect::<Vec<_>>().join(" · "),
                warn: i.warn_kind == 1,
                swatch: Some(swatch(g.kind)),
                ..Default::default()
            })
            .collect();
        sheet
    })
}

fn many(kind: Kind) -> &'static str {
    match kind {
        Kind::Video => "Videos",
        Kind::Jpeg => "Photos",
        Kind::Png => "PNG pictures",
        Kind::Pdf => "PDFs",
    }
}

/// Ticks a file of the plan, or unticks it.
pub fn tick_file(path: &Path) {
    update(|c| {
        c.start_error.clear();
        if c.running() {
            return;
        }
        for g in &mut c.groups {
            let Some(at) = g.items.iter().position(|i| i.path == path) else { continue };
            if !g.selected {
                // The whole group was off: only this file goes on.
                g.selected = true;
                for i in &mut g.items {
                    i.selected = false;
                    i.user_override = Some(false);
                }
            }
            let item = &mut g.items[at];
            item.selected = !item.selected;
            item.user_override = Some(item.selected);
        }
    });
}

/// Ticks everything LostByte suggests, or unticks everything.
pub fn tick_all(on: bool) {
    update(|c| {
        c.start_error.clear();
        if c.running() {
            return;
        }
        for g in c.groups.iter_mut().filter(|g| g.unavailable.is_none()) {
            let was = std::mem::replace(&mut g.selected, true);
            for i in &mut g.items {
                i.selected = on && ((was && i.selected) || i.suggested());
                i.user_override = Some(i.selected);
            }
        }
    });
}

/// Swatch colors of the file types, the same as on the map.
fn swatch(kind: Kind) -> Color {
    let [r, g, b] = match kind {
        Kind::Video => Bucket::Video,
        Kind::Jpeg | Kind::Png => Bucket::Image,
        Kind::Pdf => Bucket::Document,
    }
    .rgb();
    Color::from_rgb_u8(r, g, b)
}

fn strings(items: &[&str]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|s| SharedString::from(*s))
            .collect::<Vec<_>>(),
    ))
}

/// Totals of what the Start button would run.
#[derive(Default)]
struct Totals {
    files: u64,
    saving: u64,
    seconds: f64,
}

/// How long files take with the page's settings and today's CPU limit.
fn pace(c: &Ctl) -> plan::Pace {
    plan::Pace {
        preset: Preset::KeepQuality,
        expert_speed: None,
        gpu_av1: c.caps.hw_av1,
        processors: CpuLimit::new(crate::settings::current().cpu_percent).processors(),
        cores: CpuLimit::new(100).cores(),
    }
    .with(c.video())
}

/// Rough seconds for the ticked videos of `g` on a page set to `page`.
fn video_seconds(c: &Ctl, g: &Group, page: VideoSettings) -> f64 {
    let pace = pace(c);
    g.selected_items().map(|i| pace.with(i.settings(page)).seconds(Kind::Video, i.size)).sum()
}

fn totals(c: &Ctl) -> Totals {
    let mut t = Totals::default();
    let pace = pace(c);
    for job in plan::queue(&c.groups, c.video()) {
        t.files += 1;
        t.saving += job.size.saturating_sub(job.after);
        t.seconds += job.video.map_or(pace, |v| pace.with(v)).seconds(job.kind, job.size);
    }
    t
}

fn short_duration(seconds: f64) -> String {
    let mins = (seconds / 60.0).round() as u64;
    if mins < 1 {
        "<1m".into()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        let (h, m) = (mins / 60, mins % 60);
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    }
}

fn video_codec_cards(c: &Ctl, g: Option<&Group>) -> Vec<VideoCodecCard> {
    let page = |mode| VideoSettings { mode, ..c.video() };
    let specs: [(&str, &str, usize, usize, bool, &str); 3] = [
        (
            "AV1",
            "Smallest files · modern players",
            0,
            1,
            c.caps.video_unavailable.is_none(),
            "Needs FFmpeg",
        ),
        (
            "H.265",
            "Balanced · wide 4K/HDR",
            2,
            3,
            c.caps.video_unavailable.is_none() && c.caps.hw_hevc,
            "Needs GPU HEVC",
        ),
        (
            "H.264",
            "Plays everywhere · older TVs",
            4,
            5,
            c.caps.video_unavailable.is_none() && c.caps.hw_video,
            "Needs GPU H.264",
        ),
    ];
    specs
        .into_iter()
        .map(|(codec, tagline, fast_mode, slow_mode, available, note)| {
            let (save_bytes, fast_secs, slow_secs) = match g {
                Some(group) if !group.items.is_empty() && available => {
                    let chosen_mode = if c.video_mode == fast_mode { fast_mode } else { slow_mode };
                    let chosen = page(chosen_mode);
                    let saving = group
                        .selected_items()
                        .map(|i| i.size.saturating_sub(plan::video_after(i.size, i.probe(), i.settings(chosen))))
                        .sum::<u64>();
                    (saving, video_seconds(c, group, page(fast_mode)), video_seconds(c, group, page(slow_mode)))
                }
                _ => (0, 0.0, 0.0),
            };
            VideoCodecCard {
                codec: codec.into(),
                tagline: tagline.into(),
                save: if available && save_bytes > 0 {
                    format!("−{}", format::bytes(save_bytes)).into()
                } else {
                    "—".into()
                },
                fast_label: if fast_secs > 0.0 {
                    if fast_mode == 0 && c.caps.hw_av1 {
                        format!("Fast · GPU · {}", short_duration(fast_secs)).into()
                    } else {
                        format!("Fast · {}", short_duration(fast_secs)).into()
                    }
                } else {
                    "Fast".into()
                },
                slow_label: if slow_secs > 0.0 {
                    format!("Slow · {}", short_duration(slow_secs)).into()
                } else {
                    "Slow".into()
                },
                fast_mode: fast_mode as i32,
                slow_mode: slow_mode as i32,
                available,
                note: if available { String::new() } else { note.to_string() }.into(),
            }
        })
        .collect()
}

fn render(ui: &AppWindow, c: &Ctl) {
    let s = ui.global::<ShrinkState>();
    let t = totals(c);
    s.set_badge(if let Some(run) = c.run.as_ref().filter(|r| r.ended.is_none()) {
        format!("{}/{}", run.finished, run.jobs.len()).into()
    } else if c.saved.is_some() {
        "Resume".into()
    } else if t.saving > 0 {
        format::bytes(t.saving).into()
    } else {
        SharedString::default()
    });
    let (resume, resume_detail) = match c.saved.as_ref().filter(|_| c.run.is_none()) {
        Some(sv) => resume_texts(sv, crate::clock::now()),
        None => (String::new(), String::new()),
    };
    s.set_resume_text(resume.into());
    s.set_resume_detail(resume_detail.into());
    s.set_discard_text(if c.discard_armed { "Click again to discard" } else { "Discard" }.into());

    // ---- Groups ----
    let media_rows: Vec<ShrinkGroup> = c
        .groups
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, g)| group_row(c, i, g))
        .collect();
    s.set_media_groups(ModelRc::new(VecModel::from(media_rows)));

    // ---- Video Hero Deck ----
    let vg = c.groups.first();
    s.set_video_mode(c.video_mode as i32);
    s.set_video_cards(ModelRc::new(VecModel::from(video_codec_cards(c, vg))));
    if let Some(vg) = vg {
        let n = vg.items.len() as u64;
        let size = vg.size();
        let sel_size: u64 = vg.selected_items().map(|i| i.size).sum();
        let sel_after: u64 = vg.selected_items().map(|i| i.after).sum();
        let saving = sel_size.saturating_sub(sel_after);
        let secs = video_seconds(c, vg, c.video());
        let codec = common_codec(vg).map(|k| format!(", mostly {k}")).unwrap_or_default();
        let selected_n = vg.selected_items().count() as u64;
        let unchecked_n = n.saturating_sub(selected_n);
        let warned = if unchecked_n > 0 {
            format!(" · {} selected · {} unchecked", format::count(selected_n), format::count(unchecked_n))
        } else {
            String::new()
        };
        s.set_video_count_text(if n == 0 {
            "No videos to shrink".into()
        } else {
            format!("{} {}{codec} · {}{warned}", format::count(n), plural(n, "video", "videos"), format::bytes(size)).into()
        });
        s.set_video_save(if n == 0 || saving == 0 {
            "—".into()
        } else {
            format!("−{}", format::bytes(saving)).into()
        });
        s.set_video_time(if n == 0 || sel_size == 0 {
            "".into()
        } else {
            format!("~{}", short_duration(secs)).into()
        });
        s.set_video_checked(vg.selected && n > 0);
        s.set_video_swatch(swatch(Kind::Video));
        s.set_video_available(vg.unavailable.is_none() && n > 0);
        s.set_video_expandable(n > 0);
        s.set_video_expanded(c.expanded == Some(0) && n > 0);
        s.set_video_note(vg.unavailable.clone().unwrap_or_default().into());
    } else {
        s.set_video_count_text("No videos to shrink".into());
        s.set_video_save("—".into());
        s.set_video_time("".into());
        s.set_video_checked(false);
        s.set_video_available(false);
        s.set_video_expandable(false);
        s.set_video_expanded(false);
        s.set_video_note("".into());
    }
    let media_saving: u64 = c
        .groups
        .iter()
        .skip(1)
        .filter(|g| g.runnable())
        .map(|g| g.selected_items().map(|i| i.size.saturating_sub(i.after)).sum::<u64>())
        .sum();
    s.set_media_combined_save(if media_saving > 0 {
        format!("−{} combined", format::bytes(media_saving)).into()
    } else {
        "".into()
    });
    s.set_total_saving(if t.saving > 0 {
        format!("−{}", format::bytes(t.saving)).into()
    } else {
        "—".into()
    });
    s.set_selected_summary(if t.files == 0 {
        "No files selected".into()
    } else {
        format!("{} {} selected", format::count(t.files), plural(t.files, "file", "files")).into()
    });

    // ---- Files of the opened group ----
    let (files, more) = match c.expanded.and_then(|i| c.groups.get(i)) {
        Some(g) => file_rows(c, g),
        None => (Vec::new(), String::new()),
    };
    s.set_files(ModelRc::new(VecModel::from(files)));
    s.set_more_files(more.into());
    own::show(ui, c);

    // ---- Plan panel ----
    let (free_now, total) = c.free.unwrap_or((0, 0));
    if c.free.is_some() {
        s.set_free_now(format::bytes(free_now).into());
        s.set_free_after(format!("about {}", format::bytes(free_now + t.saving)).into());
        let total = total.max(1) as f32;
        s.set_free_share(free_now as f32 / total);
        s.set_freed_share(t.saving as f32 / total);
    } else {
        s.set_free_now("?".into());
        s.set_free_after(format!("+{}", format::bytes(t.saving)).into());
        s.set_free_share(0.0);
        s.set_freed_share(0.0);
    }
    let o = options::current();
    s.set_min_saving_index(o.min_saving as i32);
    s.set_vmaf_index(o.vmaf as i32);
    s.set_video_quality(i32::from(o.video_smaller));
    s.set_lower_fps(o.lower_fps);
    s.set_tight_disk(o.tight_disk);
    s.set_expert_crf(o.expert_crf as i32);
    s.set_expert_speed(o.expert_speed as i32);
    s.set_expert_audio(o.expert_audio as i32);
    s.set_options_locked(c.running());
    s.set_est_time(if t.files == 0 {
        "—".into()
    } else {
        duration_text(t.seconds).into()
    });
    let running = c.running();
    s.set_start_text(
        if running {
            "Shrinking…".to_string()
        } else if t.files == 0 {
            "Nothing selected".to_string()
        } else if t.saving > 0 {
            format!(
                "Shrink {} {} · save {}",
                format::count(t.files),
                plural(t.files, "file", "files"),
                format::bytes(t.saving)
            )
        } else {
            format!(
                "Shrink {} {}",
                format::count(t.files),
                plural(t.files, "file", "files")
            )
        }
        .into(),
    );
    s.set_external_run_active(c.external_locked);
    s.set_can_start(!running && !c.external_locked && t.files > 0);
    s.set_auto_mode(c.auto.mode as i32);
    s.set_auto_files(c.auto.files as i32);
    s.set_auto_hours(c.auto.hours as i32);
    s.set_auto_time(c.auto.at_text.as_str().into());
    s.set_hint(
        if o.tight_disk {
            "Tight-disk mode · Lossless originals deleted immediately"
        } else {
            "Originals verified & safely recycled · Undo anytime"
        }
        .into(),
    );
    s.set_start_error(c.start_error.as_str().into());
    s.set_drop_hover(c.drop_hover);
    s.set_drop_note(c.drop_note.as_str().into());
    s.set_has_dropped(!c.dropped.is_empty());
    s.set_clear_dropped_text(if c.tree.is_some() { "Back to scan" } else { "Clear" }.into());

    render_run(ui, c);
}

fn group_row(c: &Ctl, i: usize, g: &Group) -> ShrinkGroup {
    let opts = options::current();
    let n = g.items.len() as u64;
    let size = g.size();
    let after = g.after();
    let sel_size: u64 = g.selected_items().map(|i| i.size).sum();
    let sel_after: u64 = g.selected_items().map(|i| i.after).sum();
    let (title, tag, tag_kind, presets, preset_index, detail) = match g.kind {
        Kind::Video => {
            let codec = common_codec(g)
                .map(|c| format!(", mostly {c}"))
                .unwrap_or_default();
            (
                "Videos",
                "Direct codec modes",
                0,
                strings(&[]),
                c.video_mode as i32,
                format!(
                    "{} {}{codec} · {}",
                    format::count(n),
                    plural(n, "video", "videos"),
                    format::bytes(size)
                ),
            )
        }
        Kind::Jpeg => (
            "JPEG Photos",
            if opts.jpeg_lossy() { "Visually lossless" } else { "Lossless" },
            if opts.jpeg_lossy() { 0 } else { 1 },
            strings(&options::JPEG_PILLS),
            opts.jpeg as i32,
            format!(
                "{} {} · {}",
                format::count(n),
                plural(n, "photo", "photos"),
                format::bytes(size)
            ),
        ),
        Kind::Png => (
            "PNG Images",
            "Lossless",
            1,
            strings(&options::PNG_PILLS),
            opts.png as i32,
            format!(
                "{} {} · Lossless · {}",
                format::count(n),
                plural(n, "file", "files"),
                format::bytes(size)
            ),
        ),
        Kind::Pdf => (
            "PDF Documents",
            "Lossless",
            1,
            strings(&[]),
            0,
            format!(
                "{} {} · Lossless repack · {}",
                format::count(n),
                plural(n, "PDF", "PDFs"),
                format::bytes(size)
            ),
        ),
    };
    let detail = match (n, g.already_small) {
        (0, 0) => "Nothing to shrink here".to_string(),
        (0, k) => format!("{} already compact", format::count(k as u64)),
        (_, 0) => detail,
        (_, k) => format!("{detail} · {} already compact", format::count(k as u64)),
    };
    let live = g.runnable() && n > 0;
    let saving = sel_size.saturating_sub(sel_after);
    ShrinkGroup {
        title: title.into(),
        tag_kind,
        tag: tag.into(),
        detail: detail.into(),
        note: g.unavailable.clone().unwrap_or_default().into(),
        presets,
        preset_index,
        save: if n == 0 {
            "—".into()
        } else {
            format!(
                "−{}",
                format::bytes(if live { saving } else { size - after })
            )
            .into()
        },
        swatch: swatch(g.kind),
        checked: g.selected && n > 0,
        available: g.unavailable.is_none() && n > 0,
        expandable: n > 0,
        expanded: c.expanded == Some(i) && n > 0,
    }
}

fn plural(n: u64, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// Most common video codec among the probed files, for "mostly H.264".
fn common_codec(g: &Group) -> Option<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for info in g.items.iter().filter_map(|i| i.probe()) {
        if let Some(v) = info.video() {
            *counts.entry(v.codec.as_str()).or_default() += 1;
        }
    }
    let (codec, _) = counts
        .into_iter()
        .max_by_key(|(c, n)| (*n, std::cmp::Reverse(*c)))?;
    Some(codec_label(codec))
}

fn codec_label(codec: &str) -> String {
    match codec {
        "h264" => "H.264".into(),
        "hevc" => "H.265".into(),
        "av1" => "AV1".into(),
        "vp9" => "VP9".into(),
        "mpeg4" => "MPEG-4".into(),
        "mpeg2video" => "MPEG-2".into(),
        other => other.to_ascii_uppercase(),
    }
}

/// The most files the opened group shows before "Show all".
fn few_files(c: &Ctl) -> usize {
    if c.dropped.is_empty() { FEW_FILES } else { DROPPED_FEW_FILES }
}

/// The files the opened group shows, top to bottom.
fn shown_items(c: &Ctl) -> &[plan::Item] {
    let limit = if c.show_all { MAX_FILES } else { few_files(c) };
    c.expanded.and_then(|g| c.groups.get(g)).map_or(&[], |g| &g.items[..g.items.len().min(limit)])
}

fn file_rows(c: &Ctl, g: &Group) -> (Vec<ShrinkFile>, String) {
    let few = few_files(c);
    let items = shown_items(c);
    let keys: Vec<u64> = items.iter().map(|i| lists::path_key(&i.path)).collect();
    lists::retain(lists::SHRINK, &keys);
    let page = c.video();
    let rows = items
        .iter()
        .map(|i| {
            let (folder, name) = split_rel(&i.rel);
            ShrinkFile {
                name: name.into(),
                folder: folder.into(),
                meta: video_meta(i).into(),
                size: format::bytes(i.size).into(),
                after: format!("~{}", format::bytes(i.after)).into(),
                saving: if i.saving() > 0 {
                    format!("−{}", format::bytes(i.saving())).into()
                } else {
                    "~0 B".into()
                },
                warning: i.done.then_some("Already shrunk by LostByte").into_iter().chain(i.warnings().iter().map(String::as_str)).collect::<Vec<_>>().join(" · ").into(),
                warn_kind: if i.done && i.warn_kind == 0 { 2 } else { i32::from(i.warn_kind) },
                checked: i.selected,
                selected: lists::is_selected(lists::SHRINK, lists::path_key(&i.path)),
                kind: if g.kind == Kind::Video { i.settings(page).tuning.kind.label() } else { "" }.into(),
                custom: i.own() != plan::OwnSettings::default(),
            }
        })
        .collect();
    let n = g.items.len();
    let noun = match g.kind {
        Kind::Video => "videos",
        Kind::Jpeg => "photos",
        _ => "files",
    };
    let more = if n <= few {
        String::new()
    } else if c.show_all {
        "Show fewer".into()
    } else if n > MAX_FILES {
        format!(
            "Show the biggest {} of {} {noun}",
            format::count(MAX_FILES as u64),
            format::count(n as u64)
        )
    } else {
        format!("Show all {} {noun}", format::count(n as u64))
    };
    (rows, more)
}

fn split_rel(rel: &str) -> (&str, &str) {
    match rel.rfind(['\\', '/']) {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => ("", rel),
    }
}

fn video_meta(i: &plan::Item) -> String {
    if let Some(info) = i.probe()
        && let Some(v) = info.video()
    {
        let h = v.width.min(v.height);
        let res = match h {
            h if h >= 2000 => "4K".to_string(),
            h if h >= 1400 => "1440p".to_string(),
            0 => String::new(),
            h => format!("{h}p"),
        };
        let mut s = format!("{res} {}", codec_label(&v.codec))
            .trim()
            .to_string();
        if info.duration >= 60.0 {
            s.push_str(&format!(" · {} min", (info.duration / 60.0).round()));
        } else if info.duration > 0.0 {
            s.push_str(&format!(" · {} s", info.duration.round()));
        }
        s
    } else {
        String::new()
    }
}

/// "about 2 d 4 h", "about 3 h 40 min", "about 12 min", "under a minute".
fn duration_text(seconds: f64) -> String {
    let mins = (seconds / 60.0).round() as u64;
    if mins < 1 {
        "under a minute".into()
    } else if mins < 60 {
        format!("about {mins} min")
    } else if mins < 24 * 60 {
        let (h, m) = (mins / 60, mins % 60);
        if m == 0 {
            format!("about {h} h")
        } else {
            format!("about {h} h {m} min")
        }
    } else {
        let total_h = (mins + 30) / 60;
        let (d, h) = (total_h / 24, total_h % 24);
        if h == 0 {
            format!("about {d} d")
        } else {
            format!("about {d} d {h} h")
        }
    }
}

fn render_run(ui: &AppWindow, c: &Ctl) {
    let s = ui.global::<ShrinkState>();
    let Some(run) = &c.run else {
        s.set_show_strip(false);
        s.set_running(false);
        s.set_current(ModelRc::default());
        s.set_run_files(ModelRc::default());
        s.set_run_issues(SharedString::default());
        s.set_chip_text(SharedString::default());
        s.set_run_groups(ModelRc::default());
        return;
    };
    let total = run.jobs.len();
    let running = run.ended.is_none();
    let cpu = run.handle.cpu().percent();
    s.set_show_strip(true);
    s.set_running(running);
    s.set_paused(run.paused);
    s.set_cpu_percent(i32::from(cpu));
    s.set_stopping(run.stopping && running);
    s.set_can_resume(run.ended == Some(End::Stopped));
    s.set_auto_status(auto_status(run, &c.auto).into());
    // ---- Whole run ----
    // Finished files count whole; a video encode counts by its reported fraction, and a
    // file past its shrink step (verifying, swapping in) as all but done.
    let in_flight: f64 = run
        .running
        .iter()
        .map(|&id| match &run.views[id] {
            JobView::Running(l) if l.stage != Stage::Shrinking => run.jobs[id].size as f64,
            JobView::Running(l) => run.jobs[id].size as f64 * f64::from(l.fraction.unwrap_or(0.0)),
            _ => 0.0,
        })
        .sum();
    let overall = if run.total_bytes > 0 {
        (run.finished_bytes as f64 + in_flight) / run.total_bytes as f64
    } else {
        1.0
    };
    s.set_run_progress(if run.ended.is_some() { 1.0 } else { overall.clamp(0.0, 1.0) as f32 });
    s.set_run_done(format!("{} of {}", format::count(run.finished as u64), format::count(total as u64)).into());
    s.set_chip_text(
        if running {
            format!("Shrinking {} / {}", format::count(run.finished as u64), format::count(total as u64))
        } else {
            String::new()
        }
        .into(),
    );
    s.set_run_title(
        match run.ended {
            Some(End::Cancelled) => "Run cancelled".to_string(),
            Some(End::Finished) => format!("Done: {} saved", format::bytes(run.freed)),
            Some(End::Stopped) => "Stopped for now".to_string(),
            None if run.paused || cpu == 0 => "Paused".to_string(),
            None => format!("Shrinking {} {}", format::count(total as u64), plural(total as u64, "file", "files")),
        }
        .into(),
    );
    s.set_run_groups(ModelRc::new(VecModel::from(run.groups())));
    s.set_run_freed(format::bytes(run.freed).into());
    s.set_run_elapsed(clock_text(run.elapsed.as_secs_f64()).into());
    let left = run.views.iter().filter(|v| !v.is_final()).count();
    s.set_run_left(
        match run.ended {
            Some(End::Stopped) => format!("{} {}", format::count(left as u64), plural(left as u64, "file", "files")),
            Some(_) => "none".to_string(),
            None if run.paused || cpu == 0 => "paused".to_string(),
            None => run.eta.map_or_else(|| "working it out…".to_string(), |e| duration_text(e.as_secs_f64())),
        }
        .into(),
    );
    let mut issues = Vec::new();
    if run.skipped > 0 {
        issues.push(format!("{} skipped", format::count(run.skipped as u64)));
    }
    if run.failed > 0 {
        issues.push(format!("{} failed", format::count(run.failed as u64)));
    }
    if run.cancelled > 0 {
        issues.push(format!("{} left out", format::count(run.cancelled as u64)));
    }
    s.set_run_issues(issues.join(" · ").into());

    // ---- Current file(s) ----
    let current: Vec<RunFile> = run.running.iter().take(CURRENT_SHOWN).map(|&id| run.row(id)).collect();
    let more = run.running.len().saturating_sub(CURRENT_SHOWN);
    let note = match run.ended {
        Some(End::Stopped) => format!(
            "Stopped: {} of {} files done, {} saved. {} kept for later: resume now, or any time, even after a restart.",
            format::count(run.finished as u64),
            format::count(total as u64),
            format::bytes(run.freed),
            if left == 1 { "The last file is".to_string() } else { format!("The other {} files are", format::count(left as u64)) },
        ),
        Some(end) => format!(
            "{}: {} {} shrunk, {} saved{}.",
            if end == End::Cancelled { "Cancelled" } else { "Finished" },
            format::count(run.shrunk as u64),
            plural(run.shrunk as u64, "file", "files"),
            format::bytes(run.freed),
            if run.shrunk > 0 { ". Undo any of them on History" } else { "" }
        ),
        None if c.quit_after_run => "Saving the run, then LostByte closes. Close again to quit right now.".into(),
        None if run.stopping && run.running.is_empty() => "Stopping…".into(),
        None if run.stopping => "Stopping: a video encode stops at once and keeps its finished segments; photos and other quick files finish first.".into(),
        None if more > 0 => format!("+ {} more {} at once", format::count(more as u64), plural(more as u64, "file", "files")),
        None if run.running.is_empty() && run.cancelling => "Stopping…".into(),
        None if run.running.is_empty() && (run.paused || cpu == 0) => "Paused. Nothing is being changed right now.".into(),
        None if run.running.is_empty() => "Starting the next file…".into(),
        None if run.paused => "Pausing after the current file.".into(),
        None => String::new(),
    };
    s.set_current(ModelRc::new(VecModel::from(current)));
    s.set_current_note(note.into());

    // ---- Every file ----
    let counts = [
        total,
        run.running.len(),
        run.shrunk,
        run.skipped + run.failed + run.cancelled,
    ];
    s.set_run_filter_choices(ModelRc::new(VecModel::from(
        RUN_FILTERS
            .iter()
            .zip(counts)
            .map(|(l, n)| SharedString::from(format!("{l} {}", format::count(n as u64))))
            .collect::<Vec<_>>(),
    )));
    s.set_run_filter(run.filter.get());
    s.set_run_list_empty(
        match run.filter.get() {
            1 => "Nothing is running right now.",
            2 => "No file is smaller yet.",
            3 => "No problems: nothing was skipped or failed.",
            _ => "",
        }
        .into(),
    );
    s.set_run_files(ModelRc::from(Rc::clone(&run.shown)));
}

/// "12 of 40 segments kept"
fn kept_text(kept: usize, total: usize) -> String {
    format!("{} of {} {} kept", format::count(kept as u64), format::count(total as u64), plural(total as u64, "segment", "segments"))
}

/// The resume offer: "Resume shrink run (28 of 40 files left)" and a line about it.
fn resume_texts(sv: &SavedSummary, now: u64) -> (String, String) {
    let title = format!(
        "Resume shrink run ({} of {} {} left)",
        format::count(sv.files_left as u64),
        format::count(sv.files_total as u64),
        plural(sv.files_total as u64, "file", "files")
    );
    let mut parts = Vec::new();
    if let Some(t) = sv.stopped {
        parts.push(format!("Stopped {}", crate::clock::when_text(t, now)));
    }
    parts.push(format!("{} done, {} saved so far", format::count(sv.files_done as u64), format::bytes(sv.bytes_saved)));
    if sv.sessions > 1 {
        parts.push(format!("{} sessions", sv.sessions));
    }
    (title, parts.join(" · ") + ". Finished files stay finished; a long video picks up from its last kept segment.")
}

/// What "Stop on its own" will do, for the line next to it.
fn auto_status(run: &Run, auto: &AutoStop) -> String {
    if run.ended.is_some() {
        return String::new();
    }
    let now = crate::clock::now();
    let at = |d: u64| format!("Stops at {} (in {})", crate::clock::time_text(d), clock_text(d.saturating_sub(now) as f64));
    match auto.mode {
        1 => match run.handle.stop_after_left() {
            Some(0) | None => "Stopping…".into(),
            Some(1) => "Stops after this file".into(),
            Some(n) => format!("Stops after {} more files", format::count(n as u64)),
        },
        2 if auto.at.is_none() => "Type a time like 23:00 or 11 pm".into(),
        2 | 3 => run.deadline.map(at).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Reads the stopped run kept next to the change log (off the UI thread: it may settle a
/// session the app never ended against the journal). Call after startup recovery.
pub fn check_saved_run() -> Option<SavedSummary> {
    load_saved_run(&journal_path()).ok().flatten().map(|r| SavedSummary::of(&r))
}

/// Returns `true` when this instance is actively running a shrink queue.
pub fn is_running() -> bool {
    with_ctl(|c| c.running())
}

/// Gracefully stops the active shrink run so the updater can install and relaunch with `--auto-resume`.
/// Returns `true` if a running queue was asked to stop.
pub fn stop_for_update() -> bool {
    let asked = with_ctl(|c| {
        if let Some(run) = c.run.as_mut().filter(|r| r.ended.is_none()) {
            run.handle.stop();
            run.stopping = true;
            true
        } else {
            false
        }
    });
    if asked {
        with_ui(|ui| refresh(&ui));
    }
    asked
}

/// The window is being closed. During a run the first close stops and saves the run, and the
/// app quits when that is done; a second close quits at once. Returns whether to quit now.
pub fn close_requested(ui: &AppWindow) -> bool {
    let wait = with_ctl(|c| {
        let wait = c.running() && !c.quit_after_run;
        c.quit_after_run |= wait;
        wait
    });
    if wait {
        ui.set_page(1);
        // Already cancelling: nothing more to ask for, the run is ending.
        stop_for_update();
    }
    !wait
}

/// Configures one-shot automatic resume of a saved run on startup (`--auto-resume`).
pub fn set_auto_resume(enabled: bool) {
    with_ctl(|c| c.auto_resume = enabled);
}

/// Updates whether another LostByte instance currently holds `run.lock`.
pub fn set_external_locked(ui: &AppWindow, locked: bool) {
    with_ctl(|c| c.external_locked = locked);
    refresh(ui);
}

/// Shows the result of [`check_saved_run`]: the resume offer on the Shrink page. At startup
/// the app opens on Shrink then, unless it was asked for another page.
pub fn show_saved(ui: &AppWindow, saved: Option<SavedSummary>, at_startup: bool) {
    let offer = saved.is_some();
    let should_auto_resume = with_ctl(|c| {
        if !c.running() {
            c.saved = saved;
        }
        let go = at_startup && c.auto_resume && offer && !c.external_locked && !c.running();
        if at_startup {
            c.auto_resume = false;
        }
        go
    });
    if offer && at_startup && ui.get_page() == 0 && std::env::var_os("LOSTBYTE_PAGE").is_none() {
        ui.set_page(1);
    }
    if should_auto_resume {
        ui.set_page(1);
        resume_saved();
    } else {
        refresh(ui);
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

#[cfg(test)]
#[path = "shrink/page_tests.rs"]
mod page_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_rows_put_the_name_before_the_folder() {
        assert_eq!(
            split_rel(r"Users\Me\Videos\clip.mp4"),
            (r"Users\Me\Videos", "clip.mp4")
        );
        assert_eq!(split_rel("clip.mp4"), ("", "clip.mp4"));
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_text(20.0), "under a minute");
        assert_eq!(duration_text(12.0 * 60.0), "about 12 min");
        assert_eq!(
            duration_text(3.0 * 3600.0 + 40.0 * 60.0),
            "about 3 h 40 min"
        );
        assert_eq!(duration_text(7200.0), "about 2 h");
        assert_eq!(duration_text(48.0 * 3600.0), "about 2 d");
        assert_eq!(duration_text(52.0 * 3600.0 + 10.0 * 60.0), "about 2 d 4 h");
    }

    #[test]
    fn run_clock_and_filters() {
        assert_eq!(clock_text(12.4), "12 s");
        assert_eq!(clock_text(250.0), "4 min 10 s");
        assert_eq!(clock_text(3900.0), "1 h 5 min");
        let keep = |f| (0..6).filter(|&s| filter_keeps(f, s)).collect::<Vec<_>>();
        assert_eq!(keep(0), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(keep(1), vec![1]);
        assert_eq!(keep(2), vec![2]);
        assert_eq!(keep(3), vec![3, 4, 5]);
    }

    #[test]
    fn files_without_a_percent_show_their_stage() {
        let live = |stage, fraction| Live { fraction, ..Live::new(stage) };
        let (tag, detail) = live_text(Kind::Jpeg, Preset::default(), &live(Stage::Shrinking, None));
        assert_eq!(tag, "Optimizing");
        assert!(detail.starts_with("Optimizing JPEG · "), "{detail}");
        assert_eq!(live_text(Kind::Pdf, Preset::default(), &live(Stage::Verifying, None)).0, "Verifying");
        assert_eq!(live_text(Kind::Png, Preset::default(), &live(Stage::SwappingIn, None)).0, "Swapping in");
        let mut v = live(Stage::Shrinking, Some(0.425));
        v.speed = Some(2.34);
        v.eta = Some(Duration::from_secs(95));
        let (tag, detail) = live_text(Kind::Video, Preset::default(), &v);
        assert_eq!(tag, "42%");
        assert!(detail.ends_with("2.3× speed · 1 min 35 s left"), "{detail}");
        assert_eq!((speed_text(0.044), speed_text(0.0004)), ("0.04×".into(), "under 0.01×".into()));
        v.fraction = Some(0.995);
        assert!(live_text(Kind::Video, Preset::default(), &v).1.ends_with("· finishing"));
    }

    #[test]
    fn codec_labels() {
        assert_eq!(codec_label("h264"), "H.264");
        assert_eq!(codec_label("prores"), "PRORES");
    }
}
