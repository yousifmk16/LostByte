//! What the History page shows, worked out from the journal: one row per swap (newest first),
//! its state in plain words, whether it can still be undone, and which lossy originals wait in
//! the Recycle Bin for a confirm. Pure logic, no UI.

use std::path::Path;

use lostbyte_core::format;
use lostbyte_shrink::journal::{Entry, SwapId, SwapState};
use lostbyte_shrink::pipeline::RecoveryReport;

/// Look of the state tag (matches `HistoryRow.state-kind` in ui/history.slint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Shrunk, nothing waiting.
    Ok = 0,
    /// Waiting for the user (original in the Recycle Bin, lossy).
    Waiting = 1,
    /// Settled and quiet (confirmed, undone).
    Muted = 2,
    /// Failed or rolled back.
    Bad = 3,
}

/// One History row, before it becomes a Slint struct.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: SwapId,
    pub name: String,
    pub folder: String,
    pub action: String,
    pub sizes: String,
    pub saved: String,
    pub date: String,
    /// Short tag: "Shrunk", "Lost some quality", "Undone", "Failed".
    pub state: String,
    /// Where the original is: "Original in Recycle Bin"...
    pub state_detail: String,
    pub tone: Tone,
    pub can_undo: bool,
    /// Size on disk after the swap (0 for temp-file cleanups), avoiding UI-thread `metadata()`.
    pub size_after: u64,
}

/// The original still exists (in the Recycle Bin or next to the file), so `undo` can work.
pub fn can_undo(e: &Entry) -> bool {
    matches!(e.state, SwapState::Swapped | SwapState::OriginalRecycled)
}

/// Lossy changes whose original is still kept.
pub fn awaiting_confirm(e: &Entry) -> bool {
    e.lossy && can_undo(e)
}

/// The smaller file is in place (the change was not undone, failed or left unfinished).
pub fn counts_as_saved(e: &Entry) -> bool {
    matches!(
        e.state,
        SwapState::Swapped
            | SwapState::OriginalRecycled
            | SwapState::OriginalDeleted
            | SwapState::Confirmed
    )
}

/// Rows for every entry, newest first.
#[cfg(test)]
pub fn rows(entries: &[Entry], now: u64) -> Vec<Row> {
    let mut out: Vec<Row> = entries.iter().map(|e| row(e, now)).collect();
    out.reverse();
    out
}

/// Journal rows and temp-file cleans together, newest first.
pub fn rows_with_temp(entries: &[Entry], temp: &[TempLog], now: u64) -> Vec<Row> {
    let mut all: Vec<(u64, Row)> = entries.iter().map(|e| (e.time, row(e, now))).collect();
    all.extend(temp.iter().map(|t| (t.time, temp_row(t, now))));
    // Stable: equal times keep journal order (oldest first) before reversing.
    all.sort_by_key(|(t, _)| *t);
    all.into_iter().rev().map(|(_, r)| r).collect()
}

pub use crate::temp_files_view::temp::LogEntry as TempLog;
use crate::temp_files_view::temp::{BIN, BUILD, ERASED};

/// What was done, and what kind of files it was done to.
fn deleted_what(t: &TempLog) -> (&'static str, &'static str) {
    match t.place.as_str() {
        ERASED => ("Deleted permanently", "For good"),
        BUILD => ("Deleted a build folder", "Build folder"),
        BIN => ("Emptied the Recycle Bin", "Recycle Bin"),
        _ => ("Cleaned temporary files", "Temporary files"),
    }
}

/// Something deleted for good, such as a temp-file clean, so it cannot be undone.
pub fn temp_row(t: &TempLog, now: u64) -> Row {
    let (action, kind) = deleted_what(t);
    // A file or folder of the person's own goes by its name.
    let own = (t.place == ERASED).then(|| std::path::Path::new(&t.path).file_name()).flatten();
    Row {
        id: 0,
        name: own.map_or_else(|| t.place.clone(), |n| n.to_string_lossy().into_owned()),
        folder: t.path.clone(),
        action: action.into(),
        sizes: format!(
            "{} {} deleted{}",
            format::count(t.deleted),
            plural(t.deleted as usize, "file", "files"),
            if t.skipped > 0 {
                format!(" · {} skipped", format::count(t.skipped))
            } else {
                String::new()
            }
        ),
        saved: if t.freed > 0 { format!("−{}", format::bytes(t.freed)) } else { String::new() },
        date: when_text(t.time, now),
        state: "Deleted".into(),
        state_detail: format!("{kind} · cannot be undone"),
        tone: Tone::Ok,
        can_undo: false,
        size_after: 0,
    }
}

fn row(e: &Entry, now: u64) -> Row {
    let (state, state_detail, tone) = state_text(e);
    Row {
        id: e.id,
        name: file_name(&e.original),
        folder: e
            .original
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        action: action_label(&e.shrinker, e.lossy),
        sizes: format!("{} → {}", format::bytes(e.size_before), format::bytes(e.size_after)),
        saved: if counts_as_saved(e) {
            format!("−{}", format::bytes(e.bytes_saved()))
        } else {
            String::new()
        },
        date: when_text(e.time, now),
        state: state.into(),
        state_detail: state_detail.into(),
        tone,
        can_undo: can_undo(e),
        size_after: e.size_after,
    }
}

fn state_text(e: &Entry) -> (&'static str, &'static str, Tone) {
    let shrunk = if e.lossy {
        ("Lost some quality", Tone::Waiting)
    } else {
        ("Shrunk", Tone::Ok)
    };
    match e.state {
        SwapState::Planned => ("Unfinished", "Settled when LostByte starts", Tone::Bad),
        SwapState::Swapped => (shrunk.0, "Original kept next to the file", shrunk.1),
        SwapState::OriginalRecycled => (shrunk.0, "Original in Recycle Bin", shrunk.1),
        SwapState::OriginalDeleted => ("Shrunk", "Original deleted (low disk space)", Tone::Ok),
        SwapState::Confirmed => ("Shrunk", "Original deleted for good", Tone::Muted),
        SwapState::Undone => ("Undone", "Original put back", Tone::Muted),
        SwapState::Aborted => ("Failed", "Rolled back · original kept", Tone::Bad),
    }
}

/// "Optimized PNG (lossless)" from the journal's shrinker name.
pub fn action_label(shrinker: &str, lossy: bool) -> String {
    let base = match shrinker.split_whitespace().next().unwrap_or("") {
        "png" => "Optimized PNG",
        "jpeg" => "Optimized JPEG",
        "pdf" => "Repacked PDF",
        "video" if shrinker.contains("H.264") => "Video to H.264",
        "video" if shrinker.contains("H.265") => "Video to H.265",
        "video" => "Video to AV1",
        _ => return shrinker.to_string(),
    };
    format!("{base} ({})", if lossy { "lossy" } else { "lossless" })
}

/// "just now", "12 min ago", "3 h ago", "yesterday", "4 days ago", else "18 Dec 2026".
pub fn when_text(time: u64, now: u64) -> String {
    when_text_in(time, now, crate::clock::zone)
}

fn when_text_in(time: u64, now: u64, zone: impl Fn(i64) -> i64 + Copy) -> String {
    if time == 0 {
        return String::new();
    }
    let ago = now.saturating_sub(time);
    match ago {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", ago / 60),
        3600..86_400 => format!("{} h ago", ago / 3600),
        _ => match crate::clock::days_ago(time as i64, now as i64, zone) {
            i64::MIN..=1 => "yesterday".into(),
            days @ 2..=6 => format!("{days} days ago"),
            _ => crate::clock::date_text(time as i64, zone),
        },
    }
}

/// One line about what startup recovery did, or `None` when it had nothing to settle.
pub fn recovery_notice(r: &RecoveryReport) -> Option<String> {
    let mut parts = Vec::new();
    if !r.rolled_back.is_empty() {
        parts.push(format!(
            "{} unfinished {} put back to the original",
            format::count(r.rolled_back.len() as u64),
            plural(r.rolled_back.len(), "change was", "changes were")
        ));
    }
    if !r.completed.is_empty() {
        parts.push(format!(
            "{} finished {} completed",
            format::count(r.completed.len() as u64),
            plural(r.completed.len(), "change was", "changes were")
        ));
    }
    if let Some((e, why)) = r.needs_attention.first() {
        let more = r.needs_attention.len() - 1;
        let tail = if more > 0 {
            format!(" (and {more} more)")
        } else {
            String::new()
        };
        parts.push(format!(
            "{} needs a look: {why}{tail}",
            file_name(&e.original)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "After the last unexpected stop: {}.",
        parts.join("; ")
    ))
}

/// The History filter choices (labels live in ui/history.slint).
pub const FILTERS: [&str; 4] = ["All", "Lost some quality", "Can be undone", "Failed"];

/// Rows that pass the filter (index into [`FILTERS`]) and contain `query` in their name or
/// folder (case-insensitive).
pub fn filtered(rows: &[Row], filter: usize, query: &str) -> Vec<Row> {
    let q = query.trim().to_lowercase();
    rows.iter()
        .filter(|r| match filter {
            1 => r.tone == Tone::Waiting,
            2 => r.can_undo,
            3 => r.tone == Tone::Bad,
            _ => true,
        })
        .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q) || r.folder.to_lowercase().contains(&q))
        .cloned()
        .collect()
}

/// Entries that can still be undone, newest first (the order "Undo all" works in).
pub fn undoable(entries: &[Entry]) -> Vec<SwapId> {
    entries.iter().rev().filter(|e| can_undo(e)).map(|e| e.id).collect()
}

/// One CSV cell: quoted when needed, and with a leading `'` when a spreadsheet would read it
/// as a formula (`=`, `+`, `-`, `@`, tab, carriage return).
pub fn csv_cell(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// The whole journal as CSV, one line per change, oldest first.
#[cfg(test)]
pub fn history_csv(entries: &[Entry]) -> String {
    history_csv_with_temp(entries, &[])
}

/// The journal and temporary-file cleans together as CSV, one line per change, oldest first.
pub fn history_csv_with_temp(entries: &[Entry], temp: &[TempLog]) -> String {
    let mut rows: Vec<(u64, [String; 8])> = entries
        .iter()
        .map(|e| {
            let (state, _, _) = state_text(e);
            (
                e.time,
                [
                    e.id.to_string(),
                    e.time.to_string(),
                    e.original.display().to_string(),
                    action_label(&e.shrinker, e.lossy),
                    e.size_before.to_string(),
                    e.size_after.to_string(),
                    e.lossy.to_string(),
                    state.to_string(),
                ],
            )
        })
        .collect();
    for t in temp {
        rows.push((
            t.time,
            [
                "0".into(),
                t.time.to_string(),
                t.path.clone(),
                if t.place == ERASED { ERASED.into() } else { format!("{} ({})", deleted_what(t).0, t.place) },
                t.freed.to_string(),
                "0".into(),
                "false".into(),
                "Deleted".into(),
            ],
        ));
    }
    rows.sort_by_key(|(time, _)| *time);
    let mut out = String::from("id,time_unix,file,action,bytes_before,bytes_after,lossy,state\r\n");
    for (_, cells) in rows {
        out.push_str(&cells.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(id: SwapId, state: SwapState, lossy: bool) -> Entry {
        Entry {
            id,
            time: 1_000_000,
            shrinker: "png (oxipng)".into(),
            original: PathBuf::from("/photos/a.png"),
            candidate: PathBuf::from("/photos/a.png.lostbyte-tmp"),
            backup: PathBuf::from("/photos/.a.png.lostbyte-orig-1"),
            target: None,
            size_before: 4096,
            size_after: 1024,
            lossy,
            state,
        }
    }

    #[test]
    fn temp_cleans_are_listed_by_time_and_cannot_be_undone() {
        let mut a = entry(1, SwapState::OriginalRecycled, false);
        a.time = 100;
        let mut b = entry(2, SwapState::OriginalRecycled, false);
        b.time = 300;
        let t = TempLog {
            time: 200,
            place: "Prefetch".into(),
            path: "C:\\Windows\\Prefetch".into(),
            freed: 5 << 20,
            deleted: 12,
            skipped: 3,
        };
        let rows = rows_with_temp(&[a, b], std::slice::from_ref(&t), 400);
        let names: Vec<_> = rows.iter().map(|r| (r.id, r.name.as_str())).collect();
        assert_eq!(names, [(2, "a.png"), (0, "Prefetch"), (1, "a.png")]);
        let r = &rows[1];
        assert!(!r.can_undo);
        assert_eq!(r.state, "Deleted");
        assert!(r.sizes.contains("12 files deleted") && r.sizes.contains("3 skipped"), "{}", r.sizes);
        assert!(r.saved.contains("5"));
        assert!(r.state_detail.contains("cannot be undone"));
    }

    #[test]
    fn rows_are_newest_first_with_states() {
        let entries = [
            entry(1, SwapState::Confirmed, true),
            entry(2, SwapState::OriginalRecycled, true),
            entry(3, SwapState::Aborted, false),
        ];
        let r = rows(&entries, 1_000_030);
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!(r[1].state, "Lost some quality");
        assert_eq!(r[1].state_detail, "Original in Recycle Bin");
        assert_eq!(r[1].tone, Tone::Waiting);
        assert!(r[1].can_undo && !r[0].can_undo && !r[2].can_undo);
        assert_eq!(r[0].saved, "", "a failed swap saved nothing");
        assert_eq!(r[1].sizes, "4.0 KB → 1.0 KB");
        assert_eq!(r[1].name, "a.png");
        assert_eq!(r[1].date, "just now");
    }

    #[test]
    fn only_lossy_undoable_entries_await_confirm() {
        assert!(awaiting_confirm(&entry(
            1,
            SwapState::OriginalRecycled,
            true
        )));
        assert!(awaiting_confirm(&entry(1, SwapState::Swapped, true)));
        assert!(!awaiting_confirm(&entry(
            1,
            SwapState::OriginalRecycled,
            false
        )));
        assert!(!awaiting_confirm(&entry(1, SwapState::Confirmed, true)));
        assert!(!awaiting_confirm(&entry(
            1,
            SwapState::OriginalDeleted,
            false
        )));
    }

    #[test]
    fn a_video_goes_by_the_codec_it_got() {
        use lostbyte_shrink::Shrinker;
        use lostbyte_shrink::video::{Preset, VideoConfig, VideoShrinker};
        for (preset, codec) in [
            (Preset::Av1Fast, "AV1"),
            (Preset::KeepQuality, "AV1"),
            (Preset::HevcFast, "H.265"),
            (Preset::HevcSlow, "H.265"),
            (Preset::H264Fast, "H.264"),
            (Preset::H264Slow, "H.264"),
        ] {
            let name = VideoShrinker::new(VideoConfig { preset, ..VideoConfig::default() }).name();
            assert_eq!(action_label(name, true), format!("Video to {codec} (lossy)"));
        }
    }

    #[test]
    fn labels_and_dates() {
        assert_eq!(
            action_label("png (oxipng)", false),
            "Optimized PNG (lossless)"
        );
        assert_eq!(
            action_label("video (hardware H.264)", true),
            "Video to H.264 (lossy)"
        );
        assert_eq!(action_label("fake", false), "fake");
        assert_eq!(when_text(1000, 1000 + 125), "2 min ago");
        assert_eq!(when_text(1000, 1000 + 2 * 86_400), "2 days ago");
        let utc = |_| 0;
        // 2026-12-18 00:00 UTC
        assert_eq!(when_text_in(1_797_552_000, 1_797_552_000 + 30 * 86_400, utc), "18 Dec 2026");
        assert_eq!(when_text_in(1, 30 * 86_400, utc), "1 Jan 1970");
        // One hour before it, the 18th has begun three hours ahead of UTC.
        let three_ahead = |_| 3 * 3600;
        assert_eq!(when_text_in(1_797_548_400, 1_797_548_400 + 30 * 86_400, three_ahead), "18 Dec 2026");
        // At one at night, 30 hours ago was the evening of the day before yesterday.
        let one_at_night = 1_797_544_800;
        assert_eq!(when_text_in(one_at_night - 30 * 3600, one_at_night, three_ahead), "2 days ago");
        assert_eq!(when_text_in(one_at_night - 24 * 3600, one_at_night, three_ahead), "yesterday");
    }

    #[test]
    fn recovery_notice_mentions_what_happened() {
        assert_eq!(recovery_notice(&RecoveryReport::default()), None);
        let mut r = RecoveryReport::default();
        r.rolled_back.push(entry(1, SwapState::Planned, false));
        r.needs_attention.push((
            entry(2, SwapState::Planned, false),
            "unexpected file".into(),
        ));
        let n = recovery_notice(&r).unwrap();
        assert!(n.contains("1 unfinished change was put back"), "{n}");
        assert!(n.contains("a.png needs a look: unexpected file"), "{n}");
    }

    #[test]
    fn filters_and_search() {
        let mut a = entry(1, SwapState::OriginalRecycled, true);
        a.original = PathBuf::from("/photos/Beach.jpg");
        let b = entry(2, SwapState::Aborted, false);
        let c = entry(3, SwapState::Confirmed, false);
        let d = entry(4, SwapState::OriginalRecycled, false);
        let rows = rows(&[a, b, c, d], 2_000_000);
        let ids = |f: usize, q: &str| filtered(&rows, f, q).iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(0, ""), [4, 3, 2, 1]);
        assert_eq!(ids(1, ""), [1]);
        assert_eq!(ids(2, ""), [4, 1]);
        assert_eq!(ids(3, ""), [2]);
        assert_eq!(ids(0, "beach"), [1]);
        assert_eq!(ids(0, "PHOTOS"), [4, 3, 2, 1]);
        assert_eq!(ids(3, "beach"), Vec::<SwapId>::new());
    }

    #[test]
    fn undo_all_takes_undoable_newest_first() {
        let e = [
            entry(1, SwapState::OriginalRecycled, true),
            entry(2, SwapState::Confirmed, false),
            entry(3, SwapState::Swapped, false),
            entry(4, SwapState::OriginalDeleted, false),
        ];
        assert_eq!(undoable(&e), [3, 1]);
    }

    #[test]
    fn csv_cells_cannot_become_formulas() {
        assert_eq!(csv_cell("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_cell("+1"), "'+1");
        assert_eq!(csv_cell("-2"), "'-2");
        assert_eq!(csv_cell("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_cell("\tcmd"), "'\tcmd");
        assert_eq!(csv_cell("plain.png"), "plain.png");
        assert_eq!(csv_cell("a,b"), "\"a,b\"");
        let mut e1 = entry(7, SwapState::OriginalRecycled, false);
        e1.time = 100;
        e1.original = PathBuf::from("=cmd|' /C calc'!A0");
        let mut e2 = entry(8, SwapState::Confirmed, false);
        e2.time = 300;
        let csv = history_csv(&[e1.clone()]);
        assert!(csv.starts_with("id,"));
        assert!(!csv.contains(",=") && !csv.contains(",\"="), "{csv}");
        let temp = [TempLog {
            time: 200,
            place: "+temp".into(),
            path: "=cmd".into(),
            freed: 1234,
            deleted: 3,
            skipped: 0,
        }];
        let with_temp = history_csv_with_temp(&[e1, e2], &temp);
        let lines: Vec<&str> = with_temp.lines().collect();
        assert_eq!(lines.len(), 4, "{with_temp}");
        assert!(lines[1].starts_with("7,100,'=cmd"), "{}", lines[1]);
        assert!(lines[2].starts_with("0,200,'=cmd,Cleaned temporary files (+temp),1234,0,false,Deleted"), "{}", lines[2]);
        assert!(lines[3].starts_with("8,300,"), "{}", lines[3]);
        assert_eq!(csv.lines().count(), 2);
    }

    #[test]
    fn what_was_deleted_for_good_is_not_called_temporary() {
        let log = |place: &str, path: &str| TempLog { time: 1, place: place.into(), path: path.into(), freed: 5, deleted: 1, skipped: 0 };
        let own = temp_row(&log(ERASED, "/films/old.iso"), 2);
        assert_eq!((own.name.as_str(), own.action.as_str()), ("old.iso", "Deleted permanently"));
        assert_eq!(own.state_detail, "For good · cannot be undone");
        assert_eq!(temp_row(&log(BUILD, "/app/target"), 2).action, "Deleted a build folder");
        let temp = temp_row(&log("Windows temp", "/temp"), 2);
        assert_eq!((temp.name.as_str(), temp.action.as_str()), ("Windows temp", "Cleaned temporary files"));
        assert!(history_csv_with_temp(&[], &[log(ERASED, "/films/old.iso")]).contains("/films/old.iso,Deleted permanently,5,"));
    }
}
