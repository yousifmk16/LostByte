//! What waits behind the shrink run that is going or was stopped: each a run of its own with the
//! settings it was started with, in the form the engine saves a stopped run in. The line is kept
//! on disk next to the change log, so closing LostByte loses nothing.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use lostbyte_shrink::queue::{SavedRun, open_journal};

pub const FILE: &str = "waiting-runs.json";

pub fn path(journal: &Path) -> PathBuf {
    journal.with_file_name(FILE)
}

/// The line of `journal`. The runs with the ids `started` left the line when they began, even if
/// LostByte closed before that was written. Files the change log
/// shows as shrunk since they were lined up are done. A damaged file is kept under another name;
/// one that cannot be read is an error, so that nobody writes an empty line over it.
pub fn load(journal: &Path, started: &[u64]) -> io::Result<Vec<SavedRun>> {
    let file = path(journal);
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let Ok(mut runs) = serde_json::from_slice::<Vec<SavedRun>>(&bytes) else {
        fs::rename(&file, file.with_file_name("waiting-runs.corrupt.json"))?;
        return Ok(Vec::new());
    };
    runs.retain(|r| !started.contains(&r.id));
    if !runs.is_empty() && journal.exists() {
        let entries = open_journal(journal).and_then(|j| j.entries()).unwrap_or_default();
        for run in &mut runs {
            run.settle(&entries);
        }
    }
    runs.retain(|r| r.files_left() > 0);
    Ok(runs)
}

/// Writes the line in one step: a power cut leaves the old one or the new one.
pub fn save(journal: &Path, runs: &[SavedRun]) -> io::Result<()> {
    let file = path(journal);
    if runs.is_empty() {
        return match fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(runs).map_err(io::Error::other)?)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, &file)
}

/// The files of `run` that are still to do.
pub fn left(run: &SavedRun) -> impl Iterator<Item = &Path> {
    run.jobs.iter().filter(|j| !j.state.is_final()).map(|j| j.path.as_path())
}

#[cfg(test)]
mod tests {
    use lostbyte_shrink::queue::{SavedJob, SavedState};

    use super::*;

    fn load(journal: &Path, started: &[u64]) -> Vec<SavedRun> {
        super::load(journal, started).unwrap()
    }

    fn run(id: u64, files: &[&str]) -> SavedRun {
        let job = |f: &&str| SavedJob {
            path: f.into(),
            size: 100,
            label: "png".into(),
            lossy: false,
            estimated_ratio: 0.5,
            estimated_saving: 50,
            tag: "png".into(),
            state: SavedState::Pending,
            segments: None,
        };
        SavedRun { id, jobs: files.iter().map(job).collect(), ..SavedRun::new(&[], serde_json::json!({ "png": 1 })) }
    }

    #[test]
    fn the_line_comes_back_in_order_with_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("log").join("journal.jsonl");
        assert!(load(&journal, &[]).is_empty());
        let runs = vec![run(1, &["a.png"]), run(2, &["b.png", "c.png"])];
        save(&journal, &runs).unwrap();
        assert_eq!(load(&journal, &[]), runs);
        // The first one began, and LostByte closed before it was taken off the line.
        assert_eq!(load(&journal, &[1]), runs[1..]);
        save(&journal, &[]).unwrap();
        assert!(!path(&journal).exists());
        save(&journal, &[]).unwrap();
    }

    #[test]
    fn a_run_with_nothing_left_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        let mut done = run(1, &["a.png", "b.png"]);
        done.jobs[0].state = SavedState::Cancelled;
        assert_eq!(left(&done).collect::<Vec<_>>(), [Path::new("b.png")]);
        done.jobs[1].state = SavedState::Cancelled;
        save(&journal, &[done, run(2, &["c.png"])]).unwrap();
        assert_eq!(load(&journal, &[]).iter().map(|r| r.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_line_that_cannot_be_read_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        fs::create_dir(path(&journal)).unwrap();
        assert!(super::load(&journal, &[]).is_err());
    }

    #[test]
    fn a_damaged_line_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.jsonl");
        fs::write(path(&journal), "[{\"version\":").unwrap();
        assert!(load(&journal, &[]).is_empty());
        assert!(!path(&journal).exists());
        assert!(dir.path().join("waiting-runs.corrupt.json").exists());
    }
}
