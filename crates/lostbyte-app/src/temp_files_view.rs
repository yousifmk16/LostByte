//! Temporary files, build folders and the Recycle Bin on the Free up page: measured on a
//! thread and emptied on a worker thread. The question before something is deleted and the
//! progress strip also serve Explore. Talks to ui/temp_files.slint through the
//! `TempFilesState` global; the lists are in `cleanup.rs`.
//! Locations and the delete rules live in `temp_files/temp.rs`, long operations in
//! `temp_files/worker.rs`.

#[path = "temp_files/worker.rs"]
mod worker;
#[path = "temp_files/builds.rs"]
mod builds;
#[path = "temp_files/pack.rs"]
mod pack;
#[path = "temp_files/temp.rs"]
pub(crate) mod temp;

pub(crate) use worker::open_folder;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use lostbyte_core::format;
use rayon::prelude::*;
use slint::{ComponentHandle, SharedString, Timer, TimerMode, Weak};

use self::temp::{Place, Stats};
use self::worker::{Control, Done, Op};
use crate::cleanup::{Row, Sheet};
use crate::recycle_bin::{self, Bin};
use crate::{AppWindow, Prefs, TempFilesState};

/// An item the Analyze page asked to move to the Recycle Bin.
#[derive(Debug, Clone)]
struct TrashItem {
    path: PathBuf,
    size: u64,
    modified: i64,
    is_dir: bool,
}

impl TrashItem {
    fn name(&self) -> String {
        self.path.file_name().map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }
}

/// What a clean-up covers. The Free up page does one part at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Temp,
    Builds,
}

/// Waiting for the person to confirm.
#[derive(Debug)]
enum Pending {
    Trash(TrashItem, Option<Warning>),
    /// Several items picked together in a list.
    TrashMany(Vec<TrashItem>, Option<Warning>),
    /// Items to delete for good.
    Erase(Vec<TrashItem>, Option<Warning>),
    /// What is ticked in one part.
    CleanTemp(Scope),
    /// Run a program's own uninstaller (name, command line).
    Uninstall(String, String),
    /// Empty the Recycle Bin; `originals`: shrunk files whose original went there.
    EmptyBin { bin: Bin, originals: usize },
}

/// What the confirmation dialog must say before an item that something needs is deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// Shown in red above the buttons.
    pub text: String,
    /// Part of Windows: the dialog is always shown and the button stays off until the user
    /// ticks `ack`.
    pub danger: bool,
    pub ack: String,
}

impl Pending {
    /// Whether the dialog must be shown even with "Ask before moving files to the Recycle Bin"
    /// off: for everything but normal files that go to the bin.
    fn forced(&self) -> bool {
        match self {
            Pending::Trash(_, w) | Pending::TrashMany(_, w) => w.as_ref().is_some_and(|w| w.danger),
            Pending::Erase(..) | Pending::CleanTemp(_) | Pending::Uninstall(..) | Pending::EmptyBin { .. } => true,
        }
    }

    /// Whether it cannot be undone.
    fn is_final(&self) -> bool {
        matches!(self, Pending::Erase(..) | Pending::CleanTemp(_) | Pending::EmptyBin { .. })
    }
}

/// A location with temporary files.
struct TempRow {
    place: Place,
    path: Option<PathBuf>,
    ticked: bool,
    /// `None` until measured; `Err` when the folder could not be read.
    stats: Option<Result<Stats, String>>,
    /// The files a clean-up leaves alone because they changed recently.
    kept: Arc<Vec<(PathBuf, u64)>>,
}

impl TempRow {
    /// Needs administrator rights LostByte does not have.
    fn blocked(&self, elevated: bool) -> bool {
        self.place.needs_admin() && !elevated
    }

    /// Ticked and ready to clean.
    fn will_clean(&self, elevated: bool) -> bool {
        self.ticked && !self.blocked(elevated) && self.path.is_some() && matches!(self.stats, Some(Ok(_)))
    }

    fn removable(&self) -> u64 {
        match &self.stats {
            Some(Ok(s)) => s.removable_bytes(),
            _ => 0,
        }
    }
}

/// A build folder of the last scan.
struct BuildRow {
    found: builds::Found,
    ticked: bool,
}

/// Where the list of build folders stands.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum BuildsFrom {
    #[default]
    NoScan,
    Looking,
    Scan,
}

/// The operation in progress.
struct OpRun {
    op: Op,
    control: Arc<Control>,
    started: Instant,
}

impl OpRun {
    /// Long enough to show; a quick delete leaves the page as it is.
    fn lasting(&self) -> bool {
        self.started.elapsed() >= Duration::from_millis(600)
    }
}

/// UI-thread state of the page.
#[derive(Default)]
struct Ctl {
    ui: Option<Weak<AppWindow>>,
    op: Option<OpRun>,
    pending: Option<Pending>,
    notice: Option<(String, bool)>,
    poll: Option<Timer>,
    /// The locations (shader caches only where they exist), whether LostByte runs as
    /// administrator, and whether a measurement is running.
    temp: Vec<TempRow>,
    elevated: bool,
    temp_measuring: bool,
    temp_generation: u64,
    builds: Vec<BuildRow>,
    builds_from: BuildsFrom,
    builds_generation: u64,
    /// What is in the Recycle Bin; `None` until Windows has said it.
    bin: Option<Bin>,
    bin_generation: u64,
    /// Screenshot hook: keep the dialog even with that setting off, and open it
    /// once after the first measurement (`auto_open`).
    auto_confirm: bool,
    auto_open: bool,
    /// The next question is shown even with "Ask before moving files to the Recycle Bin" off.
    ask_anyway: bool,
}

thread_local! {
    static CTL: RefCell<Ctl> = RefCell::new(Ctl::default());
}

fn with_ctl<R>(f: impl FnOnce(&mut Ctl) -> R) -> R {
    CTL.with(|c| f(&mut c.borrow_mut()))
}

fn with_ui(f: impl FnOnce(AppWindow)) {
    if let Some(ui) = with_ctl(|c| c.ui.clone()).and_then(|w| w.upgrade()) {
        f(ui);
    }
}

/// Changes the state, then redraws the page.
fn update(f: impl FnOnce(&mut Ctl)) {
    with_ctl(f);
    let mut ask = true;
    with_ui(|ui| ask = ui.global::<Prefs>().get_confirm_before_delete());
    ask |= with_ctl(|c| std::mem::take(&mut c.ask_anyway));
    if with_ctl(|c| skip_dialog(c.pending.as_ref().is_some_and(|p| !p.forced()), ask, c.auto_confirm)) {
        accept();
        return;
    }
    with_ui(|ui| refresh(&ui));
}

/// With "Ask before moving files to the Recycle Bin" off, a pending change runs without the dialog
/// (the screenshot hook still shows it).
fn skip_dialog(pending: bool, ask: bool, screenshot_hook: bool) -> bool {
    pending && !ask && !screenshot_hook
}

/// Connects the page's callbacks. Called once at startup.
pub fn connect(ui: &AppWindow) {
    with_ctl(|c| {
        c.ui = Some(ui.as_weak());
        c.elevated = lostbyte_core::elevation::is_elevated();
        c.temp = Place::ALL
            .iter()
            .map(|&place| TempRow {
                place,
                path: temp::path_of(place),
                ticked: place.ticked_by_default(),
                stats: None,
                kept: Arc::default(),
            })
            .filter(|r| !r.place.is_shader_cache() || r.path.is_some())
            .collect();
    });
    let s = ui.global::<TempFilesState>();
    s.on_temp_refresh(|| {
        measure_temp();
        measure_bin();
    });
    s.on_bin_empty(request_empty_bin);
    s.on_temp_restart_admin(|| {
        with_ui(|ui| {
            let path = ui.get_path().trim().to_string();
            let args = if path.is_empty() {
                "--temp-files".to_string()
            } else {
                format!("{} --temp-files", crate::scan_task::quote_windows_arg(&path))
            };
            match lostbyte_core::elevation::relaunch_elevated(&args) {
                Ok(()) => {
                    let _ = slint::quit_event_loop();
                }
                Err(e) => update(|c| c.notice = Some((format!("Could not restart as administrator: {e}"), true))),
            }
        })
    });
    s.on_dismiss_notice(dismiss_notice);
    s.on_op_cancel(|| {
        with_ctl(|c| {
            if let Some(op) = &c.op {
                op.control.cancel.store(true, Ordering::Relaxed);
            }
        })
    });
    s.on_confirm_cancel(|| update(|c| c.pending = None));
    s.on_confirm_accept(accept);

    // Screenshot hook: the question about the temporary files, once they are measured.
    with_ctl(|c| {
        c.auto_confirm = std::env::var("LOSTBYTE_TEMP_CONFIRM").as_deref() == Ok("1");
        c.auto_open = c.auto_confirm;
    });
    refresh(ui);
}

/// The message has been read, or no longer belongs to what is on show.
pub fn dismiss_notice() {
    if with_ctl(|c| c.notice.is_some()) {
        update(|c| c.notice = None);
    }
}

/// Opens Free up at the temporary files and measures them (the `--temp-files` argument after a
/// restart as administrator).
pub fn open_temp(ui: &AppWindow) {
    ui.set_page(0);
    ui.set_explore(false);
    crate::cleanup::show_part(ui, crate::cleanup::TEMP);
    measure_temp();
}

/// Measures what the total needs and is not known yet.
pub fn measure_for_total() {
    if with_ctl(|c| !c.temp_measuring && c.temp.iter().all(|r| r.stats.is_none())) {
        measure_temp();
    }
    measure_bin();
}

/// A test's own Recycle Bin, without this PC's temporary files.
#[cfg(test)]
pub fn set_builds(found: &[(PathBuf, u64)]) {
    let row = |(path, size): &(PathBuf, u64)| BuildRow {
        found: builds::Found { kind: builds::Kind::Cargo, path: path.clone(), size: *size, files: 1 },
        ticked: false,
    };
    update(|c| c.builds = found.iter().map(row).collect());
}

#[cfg(test)]
pub fn set_only_bin(bin: Bin) {
    update(|c| {
        c.temp.clear();
        c.bin_generation += 1;
        c.bin = Some(bin);
    });
}

/// Asks Windows on a thread what is in the Recycle Bin.
pub fn measure_bin() {
    if !crate::gain::wanted() {
        return;
    }
    let generation = with_ctl(|c| {
        c.bin_generation += 1;
        c.bin_generation
    });
    let spawned = std::thread::Builder::new().name("bin-measure".into()).spawn(move || {
        let bin = recycle_bin::measure();
        let _ = slint::invoke_from_event_loop(move || {
            if with_ctl(|c| c.bin_generation == generation) {
                with_ctl(|c| c.bin = bin);
                with_ui(|ui| refresh_places(&ui));
            }
        });
    });
    if spawned.is_err() {
        with_ctl(|c| c.bin = None);
    }
}

/// Asks before emptying the Recycle Bin. The question is always shown.
pub fn request_empty_bin() {
    let Some(bin) = with_ctl(|c| c.bin).filter(|b| b.items > 0) else { return };
    let originals = lostbyte_shrink::queue::open_journal(&crate::shrink_view::journal_path())
        .and_then(|j| j.entries())
        .map_or(0, |all| all.iter().filter(|e| e.state == lostbyte_shrink::journal::SwapState::OriginalRecycled).count());
    ask(Pending::EmptyBin { bin, originals });
}

/// For the total of what can be freed: the temporary files, the build folders, the bytes in
/// the Recycle Bin, and whether something is still being measured.
pub fn pieces() -> (Vec<crate::gain::Piece>, Vec<crate::gain::Piece>, u64, bool) {
    with_ctl(|c| {
        let temp = c
            .temp
            .iter()
            .filter(|r| !r.blocked(c.elevated))
            .filter_map(|r| Some(crate::gain::piece(r.path.as_deref()?, r.removable(), r.will_clean(c.elevated), r.place.suggested())))
            .collect();
        let builds = c.builds.iter().map(|b| crate::gain::piece(&b.found.path, b.found.size, b.ticked, true)).collect();
        let measuring = c.temp_measuring || c.builds_from == BuildsFrom::Looking;
        (temp, builds, c.bin.map_or(0, |b| b.bytes), measuring)
    })
}

/// Files in the temp folders that a clean-up leaves alone.
pub fn kept() -> Vec<Arc<Vec<(PathBuf, u64)>>> {
    with_ctl(|c| c.temp.iter().filter(|r| !r.kept.is_empty()).map(|r| r.kept.clone()).collect())
}

/// Asks before deleting what is ticked in `scope`.
pub fn request_clean(scope: Scope) {
    if with_ctl(|c| c.anything_ticked(scope) && (scope == Scope::Builds || !c.temp_measuring)) {
        ask(Pending::CleanTemp(scope));
    }
}

/// The build folders for the Free up page, largest first.
pub fn builds_sheet() -> Sheet {
    with_ctl(|c| {
        let mut rows: Vec<Row> = c
            .builds
            .iter()
            .map(|b| Row {
                path: b.found.path.clone(),
                name: build_name(&b.found),
                size: b.found.size,
                files: u64::from(b.found.files),
                ticked: b.ticked,
                available: !c.busy(),
                note: b.found.kind.note().into(),
                ..Default::default()
            })
            .collect();
        rows.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        sheet_of(rows, |_| true, c.busy(), c.builds_from == BuildsFrom::Looking)
    })
}

/// The locations with temporary files for the Free up page, in a fixed order.
pub fn temp_sheet() -> Sheet {
    with_ctl(|c| {
        let rows: Vec<Row> = c
            .temp
            .iter()
            .enumerate()
            .filter_map(|(index, r)| {
                let blocked = r.blocked(c.elevated);
                let error = r.stats.as_ref().and_then(|s| s.as_ref().err());
                Some(Row {
                    path: r.path.clone()?,
                    index,
                    name: r.place.label().into(),
                    size: r.removable(),
                    files: r.stats.as_ref().and_then(|s| s.as_ref().ok()).map_or(0, |s| s.files.saturating_sub(s.recent_files)),
                    ticked: r.ticked && !blocked && error.is_none(),
                    available: !blocked && error.is_none() && !c.busy(),
                    note: match &r.stats {
                        Some(Err(e)) => format!("Could not read it: {e}"),
                        Some(Ok(s)) if s.recent_bytes > 0 => {
                            format!("{} from the last 24 hours stays. {}", format::bytes(s.recent_bytes), r.place.note())
                        }
                        _ => r.place.note().to_string(),
                    },
                    warn: error.is_some() || !r.place.suggested(),
                    needs_admin: blocked,
                    measuring: !blocked && r.stats.is_none(),
                    ..Default::default()
                })
            })
            .collect();
        sheet_of(rows, |r| c.temp[r.index].place.suggested() && r.available, c.busy() || c.temp_measuring, false)
    })
}

fn sheet_of(rows: Vec<Row>, suggested: impl Fn(&Row) -> bool, wait: bool, looking: bool) -> Sheet {
    let mut sheet = Sheet { looking, all: crate::cleanup::all_of(rows.iter().map(|r| (r.ticked, suggested(r)))), ..Default::default() };
    for r in rows.iter().filter(|r| r.ticked) {
        sheet.ticked += 1;
        sheet.gives += r.size;
        crate::cleanup::add_to_drive(&mut sheet.drives, &r.path, r.size);
    }
    sheet.can_act = sheet.gives > 0 && !wait;
    sheet.rows = rows;
    sheet
}

/// Ticks a build folder, or unticks it.
pub fn tick_build(path: &Path) {
    update(|c| {
        if let Some(b) = c.builds.iter_mut().find(|b| b.found.path == path) {
            b.ticked = !b.ticked;
        }
    });
}

pub fn tick_all_builds(on: bool) {
    update(|c| c.builds.iter_mut().for_each(|b| b.ticked = on));
}

/// Ticks a location with temporary files, or unticks it.
pub fn tick_place(index: usize) {
    update(|c| {
        let elevated = c.elevated;
        if let Some(r) = c.temp.get_mut(index).filter(|r| !r.blocked(elevated)) {
            r.ticked = !r.ticked;
        }
    });
}

/// Ticks every location LostByte suggests, or unticks all of them.
pub fn tick_all_places(on: bool) {
    update(|c| c.temp.iter_mut().for_each(|r| r.ticked = on && (r.ticked || r.place.suggested())));
}

/// Measures the temp locations on a thread, then redraws.
fn measure_temp() {
    let (jobs, generation) = with_ctl(|c| {
        c.temp_generation += 1;
        c.temp_measuring = true;
        let elevated = c.elevated;
        let jobs: Vec<(usize, PathBuf, Option<Duration>)> = c
            .temp
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.blocked(elevated))
            .filter_map(|(i, r)| Some((i, r.path.clone()?, r.place.keep_newer_than())))
            .collect();
        (jobs, c.temp_generation)
    });
    with_ui(|ui| refresh(&ui));
    let spawned = std::thread::Builder::new().name("temp-measure".into()).spawn(move || {
        let now = std::time::SystemTime::now();
        let results: Vec<(usize, Result<_, String>)> = jobs
            .into_par_iter()
            .map(|(i, path, keep)| (i, temp::measure(&path, keep, now).map_err(|e| e.to_string())))
            .collect();
        let _ = slint::invoke_from_event_loop(move || {
            update(|c| {
                if c.temp_generation != generation {
                    return;
                }
                c.temp_measuring = false;
                for (i, r) in results {
                    if let Some(row) = c.temp.get_mut(i) {
                        let (stats, kept) = r.map_or_else(|e| (Err(e), Vec::new()), |(s, kept)| (Ok(s), kept));
                        row.stats = Some(stats);
                        row.kept = Arc::new(kept);
                    }
                }
                if std::mem::take(&mut c.auto_open) && c.temp.iter().any(|r| r.will_clean(c.elevated)) {
                    c.pending = Some(Pending::CleanTemp(Scope::Temp));
                }
            })
        });
    });
    if spawned.is_err() {
        with_ctl(|c| c.temp_measuring = false);
    }
}

impl Ctl {
    fn busy(&self) -> bool {
        self.op.is_some()
    }

    fn ticked_builds(&self) -> impl Iterator<Item = &builds::Found> {
        self.builds.iter().filter(|b| b.ticked).map(|b| &b.found)
    }

    /// The ticked locations and build folders in `scope`.
    fn chosen(&self, scope: Scope) -> (Vec<&TempRow>, Vec<&builds::Found>) {
        let temp = self.temp.iter().filter(|r| scope == Scope::Temp && r.will_clean(self.elevated)).collect();
        (temp, self.ticked_builds().filter(|_| scope == Scope::Builds).collect())
    }

    fn anything_ticked(&self, scope: Scope) -> bool {
        let (temp, builds) = self.chosen(scope);
        !temp.is_empty() || !builds.is_empty()
    }
}

/// A scan finished (or was cleared with `None`): look for build folders in it on a thread.
pub fn on_tree(ui: &AppWindow, tree: Option<Arc<lostbyte_core::tree::Tree>>) {
    let tree = tree.filter(|t| !t.is_empty());
    with_ctl(|c| {
        c.builds_generation += 1;
        c.builds.clear();
        c.builds_from = if tree.is_some() { BuildsFrom::Looking } else { BuildsFrom::NoScan };
    });
    refresh_places(ui);
    if let Some(tree) = tree {
        find_builds(tree);
        measure_bin();
    }
}

/// Deleted items left the scan: lists its build folders again, the ticked ones still ticked.
pub fn tree_changed(_ui: &AppWindow, tree: Arc<lostbyte_core::tree::Tree>) {
    with_ctl(|c| c.builds_generation += 1);
    find_builds(tree);
}

fn find_builds(tree: Arc<lostbyte_core::tree::Tree>) {
    let generation = with_ctl(|c| c.builds_generation);
    let spawned = std::thread::Builder::new().name("build-folders".into()).spawn(move || {
        let mut found = builds::find(&tree);
        // The scan may be older than the disk.
        found.retain(|f| f.path.is_dir());
        let _ = slint::invoke_from_event_loop(move || {
            with_ctl(|c| {
                if c.builds_generation == generation {
                    let ticked: Vec<PathBuf> = c.ticked_builds().map(|b| b.path.clone()).collect();
                    c.builds = found.into_iter().map(|found| BuildRow { ticked: ticked.contains(&found.path), found }).collect();
                    c.builds_from = BuildsFrom::Scan;
                }
            });
            with_ui(|ui| refresh_places(&ui));
        });
    });
    if spawned.is_err() {
        with_ctl(|c| c.builds_from = BuildsFrom::Scan);
    }
}

// ---------------------------------------------------------------- operations

fn accept() {
    let mut ack = false;
    with_ui(|ui| ack = ui.global::<TempFilesState>().get_confirm_ack());
    if let Some((name, cmd)) = with_ctl(|c| match c.pending.take() {
        Some(Pending::Uninstall(n, cmd)) => Some((n, cmd)),
        other => {
            c.pending = other;
            None
        }
    }) {
        let text = match crate::deep_scan::run_uninstaller(&cmd) {
            Ok(()) => format!("Started the uninstaller of {name}. Scan again when it is done to see the space it freed."),
            Err(e) => format!("Could not start the uninstaller of {name}: {e}"),
        };
        with_ui(|ui| ui.set_status(text.into()));
        with_ui(|ui| refresh(&ui));
        return;
    }
    let op = with_ctl(|c| {
        let pending = c.pending.take()?;
        if c.busy() {
            return None;
        }
        Some(match pending {
            Pending::Uninstall(..) => return None,
            Pending::Trash(it, warning) => {
                let windows_ok = warning.as_ref().is_some_and(|w| w.danger);
                if windows_ok && !ack {
                    c.pending = Some(Pending::Trash(it, warning));
                    return None;
                }
                Op::Trash { path: it.path, size: it.size, windows_ok }
            }
            Pending::TrashMany(items, warning) => {
                let windows_ok = warning.as_ref().is_some_and(|w| w.danger);
                if windows_ok && !ack {
                    c.pending = Some(Pending::TrashMany(items, warning));
                    return None;
                }
                Op::TrashMany { items: items.into_iter().map(|it| (it.path, it.size)).collect(), windows_ok }
            }
            Pending::Erase(items, _) => Op::Erase {
                items: items.into_iter().map(|it| (it.path, it.size)).collect(),
                log: temp::log_path(&crate::shrink_view::journal_path()),
            },
            Pending::CleanTemp(scope) => {
                let (rows, builds) = c.chosen(scope);
                Op::CleanTemp {
                    size: rows.iter().map(|r| r.removable()).chain(builds.iter().map(|b| b.size)).sum(),
                    builds: builds.iter().map(|b| b.path.clone()).collect(),
                    places: rows.iter().filter_map(|r| Some((r.place, r.path.clone()?))).collect(),
                    log: temp::log_path(&crate::shrink_view::journal_path()),
                }
            }
            Pending::EmptyBin { bin, .. } => Op::EmptyBin { bin, log: temp::log_path(&crate::shrink_view::journal_path()) },
        })
    });
    match op {
        Some(op) => start(op),
        None => with_ui(|ui| refresh(&ui)),
    }
}

fn start(op: Op) {
    // The preview may have gone on to read a file while the question was open.
    crate::preview::release_file();
    let control = Arc::new(Control::default());
    with_ctl(|c| {
        c.op = Some(OpRun { op: op.clone(), control: Arc::clone(&control), started: Instant::now() });
        c.notice = None;
    });
    with_ui(|ui| refresh(&ui));
    ensure_poll();
    worker::start(op, control, move |done| {
        let _ = slint::invoke_from_event_loop(move || op_done(done));
    });
}

/// Puts a question on show. One operation runs at a time, so while one does, it says that.
fn ask(pending: Pending) {
    if with_ctl(|c| c.busy()) {
        crate::preview::note(BUSY);
        return;
    }
    with_ui(|ui| ui.global::<TempFilesState>().set_confirm_ack(false));
    update(|c| c.pending = Some(pending));
}

pub const BUSY: &str = "Another operation is still running. Try again when it ends.";

/// Asks before starting a program's own uninstaller (from the Analyze page).
pub fn request_uninstall(name: String, command: String) {
    ask(Pending::Uninstall(name, command));
}

/// Asks to move one item to the bin (from the Analyze page); `warning` comes from its Deep
/// scan label.
pub fn request_trash(path: PathBuf, size: u64, modified: i64, is_dir: bool, warning: Option<Warning>) {
    ask(Pending::Trash(TrashItem { path, size, modified, is_dir }, warning));
}

/// Asks to delete items for good. The question is always shown.
pub fn request_erase(items: Vec<(PathBuf, u64, i64, bool)>, warning: Option<Warning>) {
    let items: Vec<TrashItem> = items.into_iter().map(|(path, size, modified, is_dir)| TrashItem { path, size, modified, is_dir }).collect();
    if !items.is_empty() {
        ask(Pending::Erase(items, warning));
    }
}

/// The next request shows its question whatever the setting says (typed commands).
pub fn ask_anyway(on: bool) {
    with_ctl(|c| c.ask_anyway = on);
}

/// Compresses files and folders in place with Windows, or takes that back. Returns whether it
/// started: one operation runs at a time.
pub fn compress_in_place(items: Vec<PathBuf>, undo: bool) -> bool {
    let free = with_ctl(|c| !c.busy() && c.pending.is_none());
    if free {
        start(Op::Pack { items, undo });
    }
    free
}

/// Several items from a list (path, size, modified, folder?) to the Recycle Bin, after the
/// same confirmation as one; `warning` is the strongest any of them needs.
pub fn request_trash_many(items: Vec<(PathBuf, u64, i64, bool)>, warning: Option<Warning>) {
    if items.is_empty() {
        return;
    }
    let items: Vec<TrashItem> = items.into_iter().map(|(path, size, modified, is_dir)| TrashItem { path, size, modified, is_dir }).collect();
    ask(Pending::TrashMany(items, warning));
}

fn op_done(done: Done) {
    let message = done.message.clone();
    let error = (!done.ok).then(|| message.clone());
    let (was_temp, logged, paths) = with_ctl(|c| {
        let op = c.op.as_ref().map(|r| &r.op);
        let was_temp = matches!(op, Some(Op::CleanTemp { .. }));
        (was_temp, was_temp || matches!(op, Some(Op::Erase { .. } | Op::EmptyBin { .. })), op.map(Op::paths).unwrap_or_default())
    });
    with_ui(|ui| {
        if ui.get_page() == 0 {
            ui.set_status(message.into());
        }
    });
    // Explore says it in the line at the bottom only.
    let mut exploring = false;
    with_ui(|ui| exploring = ui.get_page() == 0 && ui.get_explore());
    update(|c| {
        c.op = None;
        c.builds.retain(|b| !done.gone.contains(&b.found.path));
        c.notice = (!exploring).then_some((done.message, !done.ok));
        if was_temp {
            c.temp_measuring = true;
        }
    });
    if was_temp {
        measure_temp();
    }
    measure_bin();
    if logged {
        with_ui(|ui| crate::history_view::refresh(&ui));
    }
    if paths.is_empty() {
        // Compressing deletes nothing, but the drive has more room.
        crate::after_delete::with(crate::show_volume);
        return;
    }
    crate::shrink_view::on_deleted(&paths, error.as_deref());
    crate::preview::on_deleted(&paths, error.as_deref());
    crate::after_delete::changed(paths);
}

/// Polls progress while an operation runs.
fn ensure_poll() {
    if with_ctl(|c| c.poll.is_some()) {
        return;
    }
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
        if !with_ctl(|c| c.busy()) {
            with_ctl(|c| c.poll = None);
            return;
        }
        with_ui(|ui| refresh_status(&ui));
    });
    with_ctl(|c| c.poll = Some(timer));
}

// ---------------------------------------------------------------- rendering

/// "1 file", "3 files".
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", format::count(n as u64), if n == 1 { one } else { many })
}

/// "lostbyte · target": the project's folder and the build folder in it.
fn build_name(b: &builds::Found) -> String {
    let project = b.path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
    project.map_or_else(|| b.kind.folder().to_string(), |p| format!("{p} · {}", b.kind.folder()))
}

/// Fraction done, clamped to 0..=1; 0 when the total is unknown.
fn fraction(done: u64, total: u64) -> f32 {
    if total == 0 { 0.0 } else { (done as f64 / total as f64).clamp(0.0, 1.0) as f32 }
}

/// Redraws everything.
fn refresh(ui: &AppWindow) {
    refresh_places(ui);
    refresh_status(ui);
}

/// What is being measured and what the bin holds. The lists follow through the total.
fn refresh_places(ui: &AppWindow) {
    let s = ui.global::<TempFilesState>();
    with_ctl(|c| {
        s.set_temp_measuring(c.temp_measuring);
        s.set_bin_any(c.bin.is_some_and(|b| b.items > 0));
        s.set_bin_size(c.bin.map(|b| format::bytes(b.bytes)).unwrap_or_default().into());
        s.set_bin_detail(c.bin.map(|b| plural(b.items as usize, "item", "items")).unwrap_or_default().into());
    });
    crate::gain::changed();
}

/// The operation strip, the dialog and the notice.
fn refresh_status(ui: &AppWindow) {
    let s = ui.global::<TempFilesState>();
    with_ctl(|c| {
        s.set_busy(c.busy());
        match &c.op {
            Some(run) => {
                let done = run.control.done.load(Ordering::Relaxed);
                let total = run.control.total.load(Ordering::Relaxed);
                s.set_op_lasting(run.lasting());
                s.set_op_label(run.op.label().into());
                s.set_op_item(run.op.item().into());
                let step = match &run.op {
                    Op::EmptyBin { .. } => "Emptying the Recycle Bin…".to_string(),
                    Op::Trash { .. } | Op::TrashMany { .. } => "Moving to the Recycle Bin…".to_string(),
                    _ if run.control.cancel.load(Ordering::Relaxed) => "Stopping safely…".to_string(),
                    Op::Pack { .. } => format!("{} of {} done", format::bytes(done), format::bytes(total)),
                    Op::Erase { .. } | Op::CleanTemp { .. } => {
                        format!("{} freed of up to {}", format::bytes(done), format::bytes(total))
                    }
                };
                s.set_op_step(step.into());
                s.set_op_progress(fraction(done, total));
                s.set_op_can_cancel(run.op.cancel_text().is_some() && !run.control.cancel.load(Ordering::Relaxed));
                s.set_op_cancel_text(run.op.cancel_text().unwrap_or("Cancel").into());
            }
            None => s.set_op_lasting(false),
        }

        match &c.notice {
            Some((text, error)) => {
                s.set_notice(text.clone().into());
                s.set_notice_error(*error);
            }
            None => s.set_notice(SharedString::default()),
        }

        let (open, title, body, detail, action) = match &c.pending {
            None => (false, String::new(), String::new(), String::new(), String::new()),
            Some(p) => {
                let (t, b, d, a) = confirm_text(c, p);
                (true, t, b, d, a)
            }
        };
        let warning = match &c.pending {
            Some(Pending::Trash(_, Some(w)) | Pending::TrashMany(_, Some(w)) | Pending::Erase(_, Some(w))) => Some(w.clone()),
            _ => None,
        };
        s.set_confirm_warning(warning.as_ref().map(|w| w.text.clone()).unwrap_or_default().into());
        s.set_confirm_always(c.pending.as_ref().is_some_and(Pending::forced));
        s.set_confirm_final(c.pending.as_ref().is_some_and(Pending::is_final));
        s.set_confirm_danger(warning.as_ref().is_some_and(|w| w.danger));
        s.set_confirm_ack_text(warning.map(|w| w.ack).unwrap_or_default().into());
        s.set_confirm_open(open);
        s.set_confirm_title(title.into());
        s.set_confirm_body(body.into());
        s.set_confirm_detail(detail.into());
        s.set_confirm_action(action.into());
    });
}

/// Title, body, detail and button text of the confirmation dialog.
fn confirm_text(c: &Ctl, p: &Pending) -> (String, String, String, String) {
    match p {
        Pending::Trash(it, _) => {
            let what = if it.is_dir { "This folder and everything in it" } else { "This file" };
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let when = crate::rows::modified_text(it.modified, now);
            (
                format!("Move “{}” to the Recycle Bin?", it.name()),
                format!(
                    "{what} ({}, last changed {when}) goes to the Recycle Bin. You can put it back from there; the space comes back when the bin is emptied.",
                    format::bytes(it.size)
                ),
                it.path.display().to_string(),
                "Move to Recycle Bin".into(),
            )
        }
        Pending::TrashMany(items, _) => {
            let size: u64 = items.iter().map(|i| i.size).sum();
            let folders = items.iter().filter(|i| i.is_dir).count();
            let what = if folders > 0 { "These items (folders with everything in them)" } else { "These files" };
            const LISTED: usize = 12;
            let mut detail: Vec<String> = items.iter().take(LISTED).map(|i| i.path.display().to_string()).collect();
            if items.len() > LISTED {
                detail.push(format!("and {} more", items.len() - LISTED));
            }
            (
                format!("Move {} to the Recycle Bin?", plural(items.len(), "item", "items")),
                format!(
                    "{what} ({} in all) go to the Recycle Bin. You can put them back from there; the space comes back when the bin is emptied.",
                    format::bytes(size)
                ),
                detail.join("\n"),
                "Move to Recycle Bin".into(),
            )
        }
        Pending::Erase(items, _) => {
            let size: u64 = items.iter().map(|i| i.size).sum();
            let title = match items.as_slice() {
                [one] => format!("Delete “{}” permanently?", one.name()),
                _ => format!("Delete {} permanently?", plural(items.len(), "item", "items")),
            };
            let folders = if items.iter().any(|i| i.is_dir) { " Folders go with everything in them." } else { "" };
            const LISTED: usize = 12;
            let mut detail: Vec<String> = items.iter().take(LISTED).map(|i| i.path.display().to_string()).collect();
            if items.len() > LISTED {
                detail.push(format!("and {} more", items.len() - LISTED));
            }
            (
                title,
                format!("{} is deleted for good. It does not go to the Recycle Bin and this cannot be undone.{folders}", format::bytes(size)),
                detail.join("\n"),
                "Delete permanently".into(),
            )
        }
        Pending::CleanTemp(Scope::Builds) => {
            let builds = c.chosen(Scope::Builds).1;
            let bytes: u64 = builds.iter().map(|b| b.size).sum();
            const LISTED: usize = 12;
            let mut detail: Vec<String> = builds.iter().take(LISTED).map(|b| b.path.display().to_string()).collect();
            if builds.len() > LISTED {
                detail.push(format!("and {} more", builds.len() - LISTED));
            }
            (
                format!("Delete {}?", plural(builds.len(), "build folder", "build folders")),
                format!(
                    "LostByte deletes up to {} for good. Nothing goes to the Recycle Bin and this cannot be undone. That includes files of your own inside packages or Cargo's folders, like deps and doc; files your programs left next to them are kept. The projects need to build or install again before they run; files in use are skipped.",
                    format::bytes(bytes)
                ),
                detail.join("\n"),
                "Delete for good".into(),
            )
        }
        Pending::CleanTemp(Scope::Temp) => {
            let rows = c.chosen(Scope::Temp).0;
            let bytes: u64 = rows.iter().map(|r| r.removable()).sum();
            (
                format!("Delete temporary files from {}?", plural(rows.len(), "location", "locations")),
                format!(
                    "LostByte deletes the files inside these folders for good, up to {}. They do not go to the Recycle Bin and this cannot be undone. The folders themselves stay; files in use are skipped, and in the temp folders anything changed in the last 24 hours is kept.",
                    format::bytes(bytes)
                ),
                rows.iter()
                    .filter_map(|r| r.path.as_deref().map(Path::display).map(|d| d.to_string()))
                    .collect::<Vec<_>>()
                    .join("\n"),
                "Delete temporary files".into(),
            )
        }
        Pending::EmptyBin { bin, originals } => {
            let mut body = format!(
                "The Recycle Bin of all your drives holds {}, {} in all. LostByte deletes everything in it for good, including what you or other programs put there. This cannot be undone.",
                plural(bin.items as usize, "item", "items"),
                format::bytes(bin.bytes)
            );
            if *originals > 0 {
                body.push_str(&format!(
                    " Originals of files you shrank are kept there too: Undo in History stops working for up to {}.",
                    plural(*originals, "shrunk file", "shrunk files")
                ));
            }
            ("Empty the Recycle Bin?".into(), body, String::new(), "Empty Recycle Bin".into())
        }
        Pending::Uninstall(name, cmd) => (
            format!("Uninstall {name}?"),
            format!("LostByte starts {name}'s own uninstaller, the same one Windows' Installed apps uses. It removes the program with its shortcuts and registry entries; your own files made with it stay. Some uninstallers remove the program at once without asking again."),
            cmd.clone(),
            "Start uninstaller".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_work_that_takes_a_while_shows() {
        let run = |ago| OpRun {
            op: Op::Pack { items: Vec::new(), undo: false },
            control: Arc::default(),
            started: Instant::now().checked_sub(Duration::from_millis(ago)).unwrap(),
        };
        assert!(!run(0).lasting());
        assert!(run(700).lasting());
    }

    #[test]
    fn only_normal_files_for_the_bin_can_go_without_a_question() {
        let item = || TrashItem { path: "/a/b.txt".into(), size: 1, modified: 0, is_dir: false };
        let warn = |danger| Some(Warning { text: "In use".into(), danger, ack: String::new() });
        for p in [Pending::Trash(item(), None), Pending::Trash(item(), warn(false)), Pending::TrashMany(vec![item()], None)] {
            assert!(!p.forced() && !p.is_final(), "{p:?}");
        }
        for (p, is_final) in [
            (Pending::Trash(item(), warn(true)), false),
            (Pending::TrashMany(vec![item()], warn(true)), false),
            (Pending::Uninstall("App".into(), "app.exe".into()), false),
            (Pending::Erase(vec![item()], None), true),
            (Pending::CleanTemp(Scope::Temp), true),
            (Pending::CleanTemp(Scope::Builds), true),
            (Pending::EmptyBin { bin: Bin::default(), originals: 0 }, true),
        ] {
            assert!(p.forced(), "{p:?}");
            assert_eq!(p.is_final(), is_final, "{p:?}");
        }
    }

    #[test]
    fn cleaning_one_part_leaves_the_other_alone() {
        let page = crate::list_scroll_tests::Page::empty();
        let ui = &page.ui;
        connect(ui);
        let stats = Stats { files: 3, bytes: 1000, ..Stats::default() };
        let row = |place, path: &str, ticked| TempRow { place, path: Some(path.into()), ticked, stats: Some(Ok(stats)), kept: Arc::default() };
        let build = |path: &str, ticked| BuildRow {
            found: builds::Found { kind: builds::Kind::Cargo, path: path.into(), size: 5000, files: 9 },
            ticked,
        };
        with_ctl(|c| {
            c.temp = vec![row(Place::UserTemp, "/tmp/a", true), row(Place::Recent, "/tmp/recent", false)];
            c.builds = vec![build("/code/one/target", true), build("/code/two/target", false)];
        });
        let s = ui.global::<TempFilesState>();
        let asked = |scope| {
            request_clean(scope);
            assert!(s.get_confirm_open() && s.get_confirm_final() && s.get_confirm_always());
            let text = (s.get_confirm_title().to_string(), s.get_confirm_detail().to_string());
            s.invoke_confirm_cancel();
            text
        };
        let (title, detail) = asked(Scope::Builds);
        assert_eq!((title.as_str(), detail.as_str()), ("Delete 1 build folder?", "/code/one/target"));
        let (title, detail) = asked(Scope::Temp);
        assert_eq!((title.as_str(), detail.as_str()), ("Delete temporary files from 1 location?", "/tmp/a"));

        // What costs something is only ticked by hand, and "all" does not need it.
        let (temp, builds) = (temp_sheet(), builds_sheet());
        assert_eq!((temp.ticked, temp.gives, temp.all), (1, 1000, 2));
        assert_eq!((builds.ticked, builds.gives, builds.all), (1, 5000, 1));
        tick_all_places(true);
        assert!(!temp_sheet().rows[1].ticked);
        tick_place(1);
        assert_eq!(temp_sheet().gives, 2000);
        tick_all_places(false);
        assert_eq!((temp_sheet().ticked, temp_sheet().all, temp_sheet().can_act), (0, 0, false));
        request_clean(Scope::Temp);
        assert!(!s.get_confirm_open(), "nothing is ticked");
        tick_build(Path::new("/code/two/target"));
        assert_eq!((builds_sheet().gives, builds_sheet().all), (10000, 2));
        with_ctl(|c| c.temp_measuring = true);
        assert!(builds_sheet().can_act && !temp_sheet().can_act, "only what is measured can go");
    }

    /// Free up shows where each location is, what stays,
    /// how the work goes with a way to stop it, and what came of it.
    #[test]
    fn free_up_shows_the_work_and_what_came_of_it() {
        let page = crate::list_scroll_tests::Page::empty();
        let ui = &page.ui;
        connect(ui);
        crate::cleanup::connect(ui);
        let s = ui.global::<TempFilesState>();
        let clean = ui.global::<crate::CleanState>();
        let stats = Stats { files: 5, bytes: 5000, recent_files: 1, recent_bytes: 2048 };
        with_ctl(|c| {
            c.temp = vec![TempRow { place: Place::UserTemp, path: Some("/tmp/a".into()), ticked: true, stats: Some(Ok(stats)), kept: Arc::default() }];
        });
        ui.set_page(3);
        ui.set_explore(true);
        open_temp(ui);
        assert_eq!((ui.get_page(), ui.get_explore(), clean.get_slab()), (0, false, crate::cleanup::TEMP));
        let row = slint::Model::row_data(&clean.get_rows(), 0).unwrap();
        assert_eq!(row.place, "/tmp/a");
        assert!(row.note.starts_with("2.0 KB from the last 24 hours stays. "), "{}", row.note);

        let clean_up = || {
            let op = Op::CleanTemp { places: Vec::new(), builds: Vec::new(), size: 10, log: PathBuf::new() };
            let control = Arc::new(Control::default());
            let started = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
            update(|c| c.op = Some(OpRun { op, control: control.clone(), started }));
            control
        };
        let done = || Done { ok: true, message: "Freed 3.0 KB".into(), gone: Vec::new() };
        let control = clean_up();
        assert!(s.get_op_lasting() && s.get_op_can_cancel());
        s.invoke_op_cancel();
        assert!(control.cancel.load(Ordering::Relaxed));
        op_done(done());
        assert!(!s.get_op_lasting());
        assert_eq!(s.get_notice(), "Freed 3.0 KB");
        clean.invoke_slab_chosen(crate::cleanup::BIN);
        assert_eq!(s.get_notice(), "", "it is about the part before");
        // Explore says it in the line at the bottom.
        clean_up();
        ui.set_explore(true);
        op_done(done());
        assert_eq!((s.get_notice().as_str(), ui.get_status().as_str()), ("", "Freed 3.0 KB"));
    }

    #[test]
    fn a_delete_asked_for_while_something_runs_says_so() {
        let page = crate::list_scroll_tests::Page::empty();
        let ui = &page.ui;
        connect(ui);
        crate::preview::connect(ui);
        ui.set_page(0);
        with_ctl(|c| {
            c.op = Some(OpRun { op: Op::Pack { items: Vec::new(), undo: false }, control: Arc::default(), started: Instant::now() });
        });
        let item = || (PathBuf::from("/a/b.txt"), 1, 0, false);
        request_erase(vec![item()], None);
        assert_eq!(ui.get_status(), BUSY);
        ui.set_status("".into());
        request_trash(PathBuf::from("/a/b.txt"), 1, 0, false, None);
        assert_eq!(ui.get_status(), BUSY);
        assert!(!ui.global::<TempFilesState>().get_confirm_open());
        with_ctl(|c| c.op = None);
        request_erase(vec![item()], None);
        assert!(ui.global::<TempFilesState>().get_confirm_open());
    }

    #[test]
    fn dialog_is_skipped_only_when_the_setting_is_off() {
        assert!(skip_dialog(true, false, false));
        assert!(!skip_dialog(true, true, false));
        assert!(!skip_dialog(false, false, false));
        assert!(!skip_dialog(true, false, true));
    }

    #[test]
    fn helpers() {
        assert_eq!(plural(1, "file", "files"), "1 file");
        assert_eq!(plural(3, "file", "files"), "3 files");
        assert_eq!(fraction(5, 0), 0.0);
        assert_eq!(fraction(5, 10), 0.5);
        assert_eq!(fraction(20, 10), 1.0);
        let it = TrashItem { path: PathBuf::from("/a/b.txt"), size: 1, modified: 0, is_dir: false };
        assert_eq!(it.name(), "b.txt");
    }
}
