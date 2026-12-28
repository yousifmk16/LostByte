//! Knows when the window draws, and measures how smooth it is. With `LOSTBYTE_FRAME_LOG=<file>`, every run of frames that
//! follow each other closely (an animation) adds one line to that file.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A longer wait than this between two frames ends a run.
const REST: Duration = Duration::from_millis(150);

struct Log {
    file: PathBuf,
    last: Option<Instant>,
    /// For each frame: milliseconds since the one before, and milliseconds of work for it.
    run: Vec<(f64, f64)>,
    /// Work done for the next frame before the window draws.
    before: f64,
}

thread_local! {
    static LOG: RefCell<Option<Log>> = RefCell::new(
        std::env::var_os("LOSTBYTE_FRAME_LOG").map(|f| Log { file: f.into(), last: None, run: Vec::new(), before: 0.0 }),
    );
}

thread_local! {
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

/// How often the window has drawn. An animation that paints a picture of its own waits for this
/// to change, so that it does not paint pictures that nobody sees.
pub fn count() -> u64 {
    COUNT.get()
}

/// The window is about to draw.
pub fn drawn() {
    COUNT.set(COUNT.get() + 1);
    LOG.with_borrow_mut(|log| {
        let Some(log) = log else { return };
        let now = Instant::now();
        let gap = log.last.replace(now).map(|t| now - t);
        match gap {
            Some(g) if g < REST => log.run.push((ms(g), std::mem::take(&mut log.before))),
            _ => {
                if let Some(line) = summary(&log.run) {
                    let file = std::fs::OpenOptions::new().create(true).append(true).open(&log.file);
                    let _ = file.and_then(|mut f| writeln!(f, "{line}"));
                }
                log.run.clear();
            }
        }
        // Runs when the window is done drawing.
        let _ = slint::invoke_from_event_loop(move || work(now.elapsed(), true));
    });
}

/// Counts work for a frame: the one just drawn, or the next one.
pub fn work(time: Duration, drawn: bool) {
    LOG.with_borrow_mut(|log| {
        let Some(log) = log else { return };
        match log.run.last_mut() {
            Some(frame) if drawn => frame.1 += ms(time),
            None if drawn => {}
            _ => log.before += ms(time),
        }
    });
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn summary(run: &[(f64, f64)]) -> Option<String> {
    if run.len() < 3 {
        return None;
    }
    let sorted = |part: fn(&(f64, f64)) -> f64| {
        let mut all: Vec<f64> = run.iter().map(part).collect();
        all.sort_by(f64::total_cmp);
        (all[all.len() / 2], all[all.len() - 1])
    };
    let ((gap, longest), (work, most)) = (sorted(|f| f.0), sorted(|f| f.1));
    let each: Vec<String> = run.iter().map(|f| format!("{:.0}", f.1)).collect();
    let total: f64 = run.iter().map(|f| f.0).sum();
    Some(format!(
        "{} frames in {total:.0} ms: one every {gap:.1} ms (longest {longest:.1}), {work:.1} ms of work each (most {most:.1}): {}",
        run.len(),
        each.join(" ")
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_run_is_summed_up() {
        assert_eq!(super::summary(&[(5.0, 1.0), (5.0, 1.0)]), None);
        assert_eq!(
            super::summary(&[(9.0, 1.0), (5.0, 2.0), (4.0, 7.0)]).unwrap(),
            "3 frames in 18 ms: one every 5.0 ms (longest 9.0), 2.0 ms of work each (most 7.0): 1 2 7"
        );
    }
}
