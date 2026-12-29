//! Writes a panic's message, place and backtrace to `crash.log` next to the change log, since a
//! release build has no console to show it. Then the app closes: nothing may go on with a thread
//! missing. Errors from libjpeg are not panics in this sense: they unwind without this hook.

use std::io::Write;
use std::path::{Path, PathBuf};

pub fn log_path() -> PathBuf {
    let journal = crate::shrink_view::journal_path();
    journal.parent().map_or_else(|| PathBuf::from("crash.log"), |d| d.join("crash.log"))
}

pub fn install() {
    let path = log_path();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = format!("{info}\n{}", std::backtrace::Backtrace::force_capture());
        let _ = append(&path, &text);
        default(info);
        std::process::abort();
    }));
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    writeln!(f, "--- LostByte {} crashed at unix time {secs}\n{text}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    /// Runs itself again in a process of its own, which `install` may close.
    #[test]
    fn a_crash_on_any_thread_closes_the_app_and_an_error_from_libjpeg_does_not() {
        const CHILD: &str = "LOSTBYTE_TEST_CRASH";
        if let Ok(how) = std::env::var(CHILD) {
            super::install();
            let worker = std::thread::spawn(move || {
                if how == "libjpeg" {
                    // How the shrinkers catch it, see `guarded` in lostbyte-shrink's image/jpeg.rs.
                    let caught = std::panic::catch_unwind(|| std::panic::resume_unwind(Box::new("damaged photo".to_string())));
                    assert!(caught.is_err());
                } else {
                    panic!("a worker crashed");
                }
            });
            let _ = worker.join();
            return;
        }
        let dir = std::env::temp_dir().join(format!("lostbyte-crash-thread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |how: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "crash::tests::a_crash_on_any_thread_closes_the_app_and_an_error_from_libjpeg_does_not"])
                .env(CHILD, how)
                .env("LOSTBYTE_JOURNAL", dir.join("journal.jsonl"))
                .output()
                .unwrap()
        };
        assert!(run("libjpeg").status.success());
        assert!(!dir.join("crash.log").exists());
        assert!(!run("panic").status.success(), "nothing goes on without the worker");
        assert!(std::fs::read_to_string(dir.join("crash.log")).unwrap().contains("a worker crashed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appends_each_crash() {
        let dir = std::env::temp_dir().join(format!("lostbyte-crash-test-{}", std::process::id()));
        let path = dir.join("crash.log");
        super::append(&path, "first").unwrap();
        super::append(&path, "second").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("first") && text.contains("second"));
        assert_eq!(text.matches("crashed at").count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
