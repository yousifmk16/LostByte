//! History page (every change, with undo and confirm).
//! Talks to ui/history.slint through the `HistoryState` global. Journal reads, undo and
//! confirm run on short-lived threads (confirm searches the Recycle Bin, which can be slow);
//! what to show is worked out in `history/model.rs`. The journal path and the recycler are the
//! Shrink page's (`shrink_view::journal_path` / `recycler`), so both pages see one change log.

#[path = "history/model.rs"]
mod model;
#[path = "history/runs.rs"]
mod runs;
#[path = "history/list.rs"]
mod list;

pub(crate) use model::when_text;

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lostbyte_core::format;
use lostbyte_core::tree::Tree;
use lostbyte_shrink::journal::{Entry, SwapId};
use lostbyte_shrink::queue::{confirm_lossy, open_journal, recover_on_startup, run_log, run_log_path, undo, undo_batch};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};

use self::model::Row;
use crate::shrink_view::{journal_path, recycler};
use crate::{AppWindow, HistoryRow, HistoryState, Prefs, RunLine};

#[derive(Default)]
struct Ctl {
    ui: Option<Weak<AppWindow>>,
    /// Bumped per load, so an older read that finishes late is dropped.
    generation: u64,
    /// Lossy changes waiting for a confirm, from the last load.
    pending: Vec<(SwapId, u64)>,
    busy: bool,
    rows: Vec<Row>,
    undoable: Vec<SwapId>,
    filter: usize,
    query: String,
    search_timer: Timer,
    undo_all_armed: bool,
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

/// Connects the page's callbacks and runs startup recovery. Called once at startup.
pub fn connect(ui: &AppWindow) {
    with_ctl(|c| c.ui = Some(ui.as_weak()));
    list::register();
    let s = ui.global::<HistoryState>();
    s.on_undo(|id| undo_one(id.max(0) as SwapId));
    s.on_confirm_all(confirm_pending);
    s.set_filter_choices(ModelRc::new(VecModel::from(
        model::FILTERS.iter().map(|f| SharedString::from(*f)).collect::<Vec<_>>(),
    )));
    s.on_filter_chosen(|i| {
        with_ctl(|c| {
            c.filter = (i.max(0) as usize).min(model::FILTERS.len() - 1);
            c.search_timer.stop();
        });
        show_rows();
    });
    s.on_search_edited(|q| {
        with_ctl(|c| {
            c.query = q.to_string();
            c.search_timer.start(TimerMode::SingleShot, Duration::from_millis(120), show_rows);
        });
    });
    s.on_undo_all(undo_all);
    s.on_export_csv(export_csv);
    let weak = ui.as_weak();
    s.on_dismiss_notice(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<HistoryState>()
                .set_notice(SharedString::default());
        }
    });
    let weak = ui.as_weak();
    s.on_dismiss_message(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<HistoryState>()
                .set_message(SharedString::default());
        }
    });

    // Settle swaps a crash left half done, then show the journal. Recovery may recycle files,
    // so it runs off the UI thread; nothing to do when there is no journal yet.
    let generation = next_generation();
    background("history-recover", move || {
        let path = journal_path();
        let locked = lostbyte_shrink::queue::is_run_locked(&path);
        let notice = if locked {
            Some("Another LostByte instance is currently shrinking files. Leave it running or click 'Stop and save' there first.".to_string())
        } else if path.exists() {
            match recover_on_startup(&path, &*recycler()) {
                Ok(report) => model::recovery_notice(&report),
                Err(e) => Some(format!(
                    "Could not check the change log after the last stop: {e}"
                )),
            }
        } else {
            None
        };
        // After recovery, so a run the app never ended is settled against a clean journal.
        // Never settle or touch saved-run.json while another instance holds run.lock.
        let saved = if locked {
            None
        } else {
            crate::shrink_view::check_saved_run()
        };
        let loaded = load(&path);
        let _ = slint::invoke_from_event_loop(move || {
            with_ui(|ui| {
                if let Some(n) = notice {
                    ui.global::<HistoryState>().set_notice(n.into());
                }
                crate::shrink_view::set_external_locked(&ui, locked);
                crate::shrink_view::show_saved(&ui, saved, true);
            });
            show(generation, loaded);
        });
    });
}

/// A scan finished (or was cleared with `None`). History does not depend on the tree.
pub fn on_tree(_ui: &AppWindow, _tree: Option<Arc<Tree>>) {}

/// Re-reads the journal and redraws the page (the Shrink page calls this after a run).
pub fn refresh(_ui: &AppWindow) {
    let generation = next_generation();
    background("history-load", move || {
        let loaded = load(&journal_path());
        let _ = slint::invoke_from_event_loop(move || show(generation, loaded));
    });
}

fn next_generation() -> u64 {
    with_ctl(|c| {
        c.generation += 1;
        c.generation
    })
}

fn background(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        with_ui(|ui| {
            let s = ui.global::<HistoryState>();
            s.set_message(format!("Could not read the change log: {e}").into());
            s.set_message_bad(true);
        });
    }
}

/// What a load found: the rows, the lossy changes waiting, and a read error if any.
struct Loaded {
    rows: Vec<Row>,
    undoable: Vec<SwapId>,
    pending: Vec<(SwapId, u64)>,
    changes: usize,
    saved: u64,
    runs: Vec<runs::RunLine>,
    error: Option<String>,
}

fn load(path: &Path) -> Loaded {
    let entries: Result<Vec<Entry>, String> = if path.exists() {
        open_journal(path)
            .and_then(|j| j.entries())
            .map_err(|e| e.to_string())
    } else {
        Ok(Vec::new())
    };
    let (entries, error) = match entries {
        Ok(e) => (e, None),
        Err(e) => (
            Vec::new(),
            Some(format!("Could not read the change log: {e}")),
        ),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let pending = entries
        .iter()
        .filter(|e| model::awaiting_confirm(e))
        .map(|e| (e.id, e.size_before))
        .collect();
    let kept: Vec<&Entry> = entries
        .iter()
        .filter(|e| model::counts_as_saved(e))
        .collect();
    let temp = crate::temp_files_view::temp::read_log(&crate::temp_files_view::temp::log_path(path));
    let temp_freed: u64 = temp.iter().map(|t| t.freed).sum();
    Loaded {
        rows: model::rows_with_temp(&entries, &temp, now),
        undoable: model::undoable(&entries),
        pending,
        changes: kept.len() + temp.len(),
        saved: kept.iter().map(|e| e.bytes_saved()).sum::<u64>() + temp_freed,
        runs: runs::lines(&run_log(&run_log_path(path)).unwrap_or_default(), now),
        error,
    }
}

fn show(generation: u64, loaded: Loaded) {
    let current = with_ctl(|c| {
        if c.generation != generation {
            return false;
        }
        c.pending = loaded.pending.clone();
        c.rows = loaded.rows.clone();
        c.undoable = loaded.undoable.clone();
        c.undo_all_armed = false;
        true
    });
    if !current {
        return;
    }
    show_rows();
    with_ui(|ui| {
        let s = ui.global::<HistoryState>();
        s.set_total_count(loaded.rows.len() as i32);
        s.set_runs(ModelRc::new(VecModel::from(
            loaded
                .runs
                .iter()
                .map(|r| RunLine { header: r.header, title: r.title.clone().into(), detail: r.detail.clone().into() })
                .collect::<Vec<_>>(),
        )));
        s.set_loaded(true);
        s.set_summary(
            if loaded.changes == 0 {
                String::new()
            } else {
                format!(
                    "{} {} in place · {} saved",
                    format::count(loaded.changes as u64),
                    if loaded.changes == 1 {
                        "change"
                    } else {
                        "changes"
                    },
                    format::bytes(loaded.saved)
                )
            }
            .into(),
        );
        let n = loaded.pending.len();
        let bytes: u64 = loaded.pending.iter().map(|p| p.1).sum();
        s.set_pending_count(n as i32);
        s.set_badge(if n == 0 {
            SharedString::default()
        } else {
            format::count(n as u64).into()
        });
        s.set_pending_text(
            format!(
                "{} lossy {} {} {} original in the Recycle Bin ({})",
                format::count(n as u64),
                if n == 1 { "change" } else { "changes" },
                if n == 1 { "keeps" } else { "keep" },
                if n == 1 { "its" } else { "their" },
                format::bytes(bytes)
            )
            .into(),
        );
        s.set_confirm_text(format!("Confirm all ({})", format::count(n as u64)).into());
        if let Some(e) = loaded.error {
            s.set_message(e.into());
            s.set_message_bad(true);
        }
    });
}

fn show_rows() {
    let (rows, filter, undoable, armed) = with_ctl(|c| {
        (model::filtered(&c.rows, c.filter, &c.query), c.filter, c.undoable.len(), c.undo_all_armed)
    });
    let keys: Vec<u64> = rows.iter().map(list::key_of).collect();
    crate::lists::retain(crate::lists::HISTORY, &keys);
    with_ui(|ui| {
        let s = ui.global::<HistoryState>();
        s.set_shown_count(rows.len() as i32);
        s.set_rows(ModelRc::new(VecModel::from(rows.into_iter().map(slint_row).collect::<Vec<_>>())));
        s.set_filter_index(filter as i32);
        s.set_undoable_count(undoable as i32);
        s.set_undo_all_text(
            if armed {
                format!("Click again to undo {}", format::count(undoable as u64))
            } else {
                format!("Undo all ({})", format::count(undoable as u64))
            }
            .into(),
        );
    });
}

/// Undo all asks for a second click unless "Confirm before deleting" is off.
/// Returns the new armed state and whether to run now.
fn undo_all_step(armed: bool, ask: bool) -> (bool, bool) {
    if !ask || armed {
        (false, true)
    } else {
        (true, false)
    }
}

fn undo_all() {
    let mut ask = true;
    with_ui(|ui| ask = ui.global::<Prefs>().get_confirm_before_delete());
    let (run, ids) = with_ctl(|c| {
        let (armed, run) = undo_all_step(c.undo_all_armed, ask);
        c.undo_all_armed = armed;
        (run, c.undoable.clone())
    });
    if !run || ids.is_empty() {
        show_rows();
        return;
    }
    run_action(move || {
        let path = journal_path();
        let recycler = recycler();
        let results = match undo_batch(&path, &ids, &*recycler) {
            Ok(r) => r,
            Err(e) => return (format!("Could not undo: {e}"), true),
        };
        let done = results.iter().filter(|r| r.is_ok()).count() as u64;
        let errors: Vec<String> = results.into_iter().filter_map(|r| r.err().map(|e| e.to_string())).collect();
        let mut text = format!(
            "Undid {} {}.",
            format::count(done),
            if done == 1 { "change" } else { "changes" }
        );
        if let Some(first) = errors.first() {
            text.push_str(&format!(" {} could not be undone: {first}", format::count(errors.len() as u64)));
        }
        (text, !errors.is_empty())
    });
}

/// Where the CSV goes: next to a test journal, otherwise the Documents folder.
fn export_path() -> std::path::PathBuf {
    let journal = journal_path();
    let docs = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| std::path::PathBuf::from(h).join("Documents"))
        .filter(|d| d.is_dir());
    let dir = if std::env::var_os("LOSTBYTE_JOURNAL").is_some_and(|v| !v.is_empty()) {
        journal.parent().map(Path::to_path_buf)
    } else {
        docs.or_else(|| journal.parent().map(Path::to_path_buf))
    };
    dir.unwrap_or_else(std::env::temp_dir).join("LostByte history.csv")
}

fn export_csv() {
    run_action(|| {
        let path = journal_path();
        let entries = if path.exists() { open_journal(&path).and_then(|j| j.entries()) } else { Ok(Vec::new()) };
        let temp = crate::temp_files_view::temp::read_log(&crate::temp_files_view::temp::log_path(&path));
        let out = export_path();
        match entries.and_then(|e| std::fs::write(&out, model::history_csv_with_temp(&e, &temp))) {
            Ok(()) => (format!("Saved the change list to {}.", out.display()), false),
            Err(e) => (format!("Could not save the change list: {e}"), true),
        }
    });
}

fn slint_row(r: Row) -> HistoryRow {
    let selected = crate::lists::is_selected(crate::lists::HISTORY, list::key_of(&r));
    HistoryRow {
        selected,
        id: i32::try_from(r.id).unwrap_or(i32::MAX),
        name: r.name.into(),
        folder: r.folder.into(),
        action: r.action.into(),
        sizes: r.sizes.into(),
        saved: r.saved.into(),
        date: r.date.into(),
        state: r.state.into(),
        state_detail: r.state_detail.into(),
        state_kind: r.tone as i32,
        can_undo: r.can_undo,
    }
}

/// Marks the page busy (buttons off) while `work` runs on a thread, then shows its message
/// and reloads.
fn run_action(work: impl FnOnce() -> (String, bool) + Send + 'static) {
    let started = with_ctl(|c| !std::mem::replace(&mut c.busy, true));
    if !started {
        return;
    }
    with_ui(|ui| ui.global::<HistoryState>().set_busy(true));
    let spawned = std::thread::Builder::new()
        .name("history-action".into())
        .spawn(move || {
            let (text, bad) = work();
            let _ = slint::invoke_from_event_loop(move || {
                with_ctl(|c| c.busy = false);
                with_ui(|ui| {
                    let s = ui.global::<HistoryState>();
                    s.set_busy(false);
                    s.set_message(text.into());
                    s.set_message_bad(bad);
                    refresh(&ui);
                });
            });
        });
    if let Err(e) = spawned {
        with_ctl(|c| c.busy = false);
        with_ui(|ui| {
            let s = ui.global::<HistoryState>();
            s.set_busy(false);
            s.set_message(format!("Could not start: {e}").into());
            s.set_message_bad(true);
        });
    }
}

/// Undo for several changes from the list's menu.
fn undo_many(ids: Vec<SwapId>) {
    match ids.as_slice() {
        [] => {}
        [id] => undo_one(*id),
        _ => run_action(move || {
            let path = journal_path();
            let recycler = recycler();
            let results = match undo_batch(&path, &ids, &*recycler) {
                Ok(r) => r,
                Err(e) => return (format!("Could not undo: {e}"), true),
            };
            let errors: Vec<String> = results.into_iter().filter_map(|r| r.err().map(|e| e.to_string())).collect();
            let done = ids.len() - errors.len();
            let mut text = format!("Put {} of {} originals back.", format::count(done as u64), format::count(ids.len() as u64));
            if let Some(e) = errors.first() {
                text.push_str(&format!(" Not undone: {e}"));
                if errors.len() > 1 {
                    text.push_str(&format!(" (and {} more)", errors.len() - 1));
                }
            }
            (text, !errors.is_empty())
        }),
    }
}

fn undo_one(id: SwapId) {
    run_action(move || {
        let path = journal_path();
        let entry = open_journal(&path).ok().and_then(|j| j.entry(id).ok().flatten());
        let name = entry
            .and_then(|e| e.original.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "the file".into());
        match undo(&path, id, &*recycler()) {
            Ok(()) => (format!("Put the original of {name} back."), false),
            Err(e) => (format!("Could not undo the change to {name}: {e}"), true),
        }
    });
}

fn confirm_pending() {
    if with_ctl(|c| c.pending.is_empty()) {
        return;
    }
    run_action(move || {
        let path = journal_path();
        let recycler = recycler();
        match confirm_lossy(&path, &*recycler) {
            Ok(report) => {
                let done = report.confirmed.len() as u64;
                let mut text = format!(
                    "Confirmed {} {}; {} of originals deleted for good.",
                    format::count(done),
                    if done == 1 { "change" } else { "changes" },
                    format::bytes(report.bytes_freed)
                );
                if let Some((_, first)) = report.failed.first() {
                    text.push_str(&format!(
                        " {} could not be confirmed: {first}",
                        format::count(report.failed.len() as u64)
                    ));
                }
                (text, !report.failed.is_empty())
            }
            Err(e) => (format!("Could not confirm changes: {e}"), true),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::undo_all_step;

    #[test]
    fn undo_all_needs_a_second_click_only_when_asking() {
        assert_eq!(undo_all_step(false, true), (true, false));
        assert_eq!(undo_all_step(true, true), (false, true));
        assert_eq!(undo_all_step(false, false), (false, true));
        assert_eq!(undo_all_step(true, false), (false, true));
    }
}
