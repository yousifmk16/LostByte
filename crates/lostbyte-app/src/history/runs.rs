//! The "Shrink runs" list on the History page: every run from the session log, newest first,
//! each followed by its sessions (started, stopped, files done). Pure logic, no UI.

use lostbyte_core::format;
use lostbyte_shrink::queue::{LoggedSession, SessionEnd};

use crate::clock;

/// One line of the list: a run's header or one of its sessions.
#[derive(Debug, Clone, PartialEq)]
pub struct RunLine {
    pub header: bool,
    pub title: String,
    pub detail: String,
}

/// Runs newest first, each header followed by its sessions in order.
pub fn lines(log: &[LoggedSession], now: u64) -> Vec<RunLine> {
    let mut runs: Vec<(u64, Vec<&LoggedSession>)> = Vec::new();
    for s in log {
        match runs.iter_mut().find(|r| r.0 == s.run) {
            Some(r) => r.1.push(s),
            None => runs.push((s.run, vec![s])),
        }
    }
    runs.sort_by_key(|r| std::cmp::Reverse(r.1.iter().map(|s| s.session.started).max().unwrap_or(0)));
    let mut out = Vec::new();
    for (_, mut sessions) in runs {
        sessions.sort_by_key(|s| (s.number, s.session.started));
        let (Some(first), Some(last)) = (sessions.first(), sessions.last()) else { continue };
        let done: usize = sessions.iter().map(|s| s.session.files_done).sum();
        let saved: u64 = sessions.iter().map(|s| s.session.bytes_saved).sum();
        let state = match last.session.end {
            Some(SessionEnd::Finished) => "finished".to_string(),
            Some(SessionEnd::Cancelled) => "cancelled".to_string(),
            _ if last.files_left == 0 => "finished".to_string(),
            _ => format!("{} left", files(last.files_left)),
        };
        out.push(RunLine {
            header: true,
            title: format!("Run started {}", clock::when_text(first.session.started, now)),
            detail: format!(
                "{} · {} done · {} saved · {state}",
                files(last.files_total),
                format::count(done as u64),
                format::bytes(saved)
            ),
        });
        for s in sessions {
            out.push(session_line(s, now));
        }
    }
    out
}

fn session_line(s: &LoggedSession, now: u64) -> RunLine {
    let r = &s.session;
    let span = match r.stopped {
        Some(end) if same_day(r.started, end) => {
            format!("{} to {}", clock::when_text(r.started, now), clock::time_text(end))
        }
        Some(end) => format!("{} to {}", clock::when_text(r.started, now), clock::when_text(end, now)),
        None => clock::when_text(r.started, now),
    };
    let end = match r.end {
        Some(SessionEnd::Stopped) => "stopped",
        Some(SessionEnd::Finished) => "finished",
        Some(SessionEnd::Cancelled) => "cancelled",
        Some(SessionEnd::Interrupted) | None => "app closed",
    };
    RunLine {
        header: false,
        title: format!("Session {} · {span}", s.number),
        detail: format!(
            "{} done · {} saved · {end}",
            files(r.files_done),
            format::bytes(r.bytes_saved)
        ),
    }
}

fn same_day(a: u64, b: u64) -> bool {
    let (a, b) = (clock::local(a), clock::local(b));
    (a.year, a.month, a.day) == (b.year, b.month, b.day)
}

fn files(n: usize) -> String {
    format!("{} {}", format::count(n as u64), if n == 1 { "file" } else { "files" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_shrink::queue::RunSession;

    fn logged(run: u64, number: usize, started: u64, stopped: u64, done: usize, left: usize, end: SessionEnd) -> LoggedSession {
        LoggedSession {
            run,
            number,
            session: RunSession { started, stopped: Some(stopped), files_done: done, bytes_saved: done as u64 * 1_000_000, end: Some(end) },
            files_total: 10,
            files_left: left,
        }
    }

    #[test]
    fn runs_are_newest_first_with_their_sessions_in_order() {
        let now = 1_800_000_000;
        let log = vec![
            logged(1, 1, now - 90_000, now - 86_000, 4, 6, SessionEnd::Stopped),
            logged(2, 1, now - 50_000, now - 49_000, 10, 0, SessionEnd::Finished),
            logged(1, 2, now - 3_600, now - 600, 6, 0, SessionEnd::Finished),
        ];
        let l = lines(&log, now);
        assert_eq!(l.len(), 5);
        assert!(l[0].header);
        assert!(l[0].detail.starts_with("10 files · 10 done"), "{}", l[0].detail);
        assert!(l[0].detail.ends_with("finished"));
        assert!(l[1].title.starts_with("Session 1 · "));
        assert!(l[1].detail.contains("4 files done") && l[1].detail.ends_with("stopped"), "{}", l[1].detail);
        assert!(l[2].title.starts_with("Session 2 · today"), "{}", l[2].title);
        assert!(l[3].header && l[4].title.starts_with("Session 1"));
    }

    #[test]
    fn a_run_still_open_says_how_much_is_left() {
        let now = 1_800_000_000;
        let l = lines(&[logged(7, 1, now - 100, now - 10, 3, 7, SessionEnd::Interrupted)], now);
        assert!(l[0].detail.ends_with("7 files left"), "{}", l[0].detail);
        assert!(l[1].detail.ends_with("app closed"));
    }
}
