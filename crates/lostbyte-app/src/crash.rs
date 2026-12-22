//! Writes a panic's message, place and backtrace to `crash.log` next to the change log, since a
//! release build has no console to show it.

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
