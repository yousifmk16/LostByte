//! Pipeline tests with a fake shrinker and a folder recycler (no real Recycle Bin needed).

use super::*;
use crate::Candidate;
use std::sync::Arc;

/// Where `run` pretends to crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrashPoint {
    AfterPlanned,
    BetweenRenames,
    AfterRenames,
    AfterSwapped,
}

/// Writes the input's first `keep` fraction as the "shrunk" copy.
struct Fake {
    keep: f64,
    lossy: bool,
    verify_ok: bool,
    fail: bool,
}

impl Fake {
    fn lossless(keep: f64) -> Fake {
        Fake { keep, lossy: false, verify_ok: true, fail: false }
    }
}

impl Shrinker for Fake {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn accepts(&self, _: &Path) -> bool {
        true
    }
    fn estimate_ratio(&self, _: &Path) -> f64 {
        self.keep
    }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let data = fs::read(input).map_err(|e| Skip::Failed(e.to_string()))?;
        let n = ((data.len() as f64) * self.keep) as usize;
        fs::write(output, &data[..n]).map_err(|e| Skip::Failed(e.to_string()))?;
        if self.fail {
            return Err(Skip::Failed("encoder crashed".into()));
        }
        Ok(Candidate { output: output.to_path_buf(), lossy: self.lossy, target_extension: None })
    }
    fn verify(&self, _: &Path, _: &Path) -> Result<(), String> {
        if self.verify_ok { Ok(()) } else { Err("does not decode".into()) }
    }
}

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    file: PathBuf,
    journal: Journal,
    recycler: Arc<FolderRecycler>,
    opts: Options,
}

const ORIGINAL: &[u8] = &[7u8; 10_000];

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    fs::create_dir(&root).unwrap();
    let file = root.join("photo.png");
    fs::write(&file, ORIGINAL).unwrap();
    let journal = Journal::open(dir.path().join("journal.jsonl")).unwrap();
    let recycler = Arc::new(FolderRecycler::new(dir.path().join("bin")).unwrap());
    let opts = Options { recycler: recycler.clone(), free_space_margin: 0, ..Options::default() };
    Env { root, file, journal, recycler, opts, _dir: dir }
}

impl Env {
    /// Files in the folder other than the real one (temp, backup leftovers).
    fn stray_files(&self) -> Vec<String> {
        fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "photo.png")
            .collect()
    }
    fn only_entry(&self) -> Entry {
        let mut e = self.journal.entries().unwrap();
        assert_eq!(e.len(), 1);
        e.pop().unwrap()
    }
}

#[test]
fn lossless_replace_recycles_original_and_undo_restores_it() {
    let env = env();
    let out = run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    assert!(out.is_replaced(), "{out:?}");
    assert_eq!((out.bytes_before, out.bytes_after, out.bytes_saved()), (10_000, 5_000, 5_000));
    assert_eq!(fs::metadata(&env.file).unwrap().len(), 5_000);
    assert!(env.stray_files().is_empty(), "{:?}", env.stray_files());

    let entry = env.only_entry();
    assert_eq!(entry.state, SwapState::OriginalRecycled);
    assert!(env.recycler.slot(&entry.backup).exists());

    undo(&entry, &env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert_eq!(env.only_entry().state, SwapState::Undone);
    assert!(env.stray_files().is_empty());
    assert!(undo(&env.only_entry(), &env.journal, env.recycler.as_ref()).is_err());
}

#[test]
fn lossy_keeps_original_until_confirm_even_in_tight_mode() {
    let mut env = env();
    env.opts.tight_disk = true;
    let fake = Fake { lossy: true, ..Fake::lossless(0.3) };
    let out = run(&fake, &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Replaced { lossy: true, original: OriginalFate::Recycled, .. }), "{out:?}");
    let entry = env.only_entry();
    assert!(env.recycler.slot(&entry.backup).exists());

    let report = recover(&env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(report.pending_confirmation.len(), 1);

    confirm(&entry, &env.journal, env.recycler.as_ref()).unwrap();
    assert!(!env.recycler.slot(&entry.backup).exists());
    assert_eq!(env.only_entry().state, SwapState::Confirmed);
    assert!(undo(&env.only_entry(), &env.journal, env.recycler.as_ref()).is_err());
}

#[test]
fn tight_disk_lossless_deletes_original() {
    let mut env = env();
    env.opts.tight_disk = true;
    let out = run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Replaced { original: OriginalFate::Deleted, .. }), "{out:?}");
    let entry = env.only_entry();
    assert_eq!(entry.state, SwapState::OriginalDeleted);
    assert!(!env.recycler.slot(&entry.backup).exists());
    assert!(env.stray_files().is_empty());
    assert!(undo(&entry, &env.journal, env.recycler.as_ref()).is_err());
}

#[test]
fn verify_failure_leaves_original_and_no_temp() {
    let env = env();
    let fake = Fake { verify_ok: false, ..Fake::lossless(0.5) };
    let out = run(&fake, &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Failed(ref s) if s.contains("verification")), "{out:?}");
    assert_eq!(out.bytes_saved(), 0);
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty());
    assert!(env.journal.entries().unwrap().is_empty());
}

/// Someone saves over the file, or deletes it, while it is being shrunk.
struct Meanwhile(fn(&Path));

impl Shrinker for Meanwhile {
    fn name(&self) -> &'static str {
        "meanwhile"
    }
    fn accepts(&self, _: &Path) -> bool {
        true
    }
    fn estimate_ratio(&self, _: &Path) -> f64 {
        0.5
    }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let made = Fake::lossless(0.5).shrink(input, output);
        self.0(input);
        made
    }
    fn verify(&self, _: &Path, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn a_file_saved_over_or_deleted_meanwhile_is_left_as_it_is() {
    let env = env();
    let newer = |p: &Path| fs::write(p, [9u8; 12_345]).unwrap();
    let out = run(&Meanwhile(newer), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(_)), "{out:?}");
    assert_eq!(fs::read(&env.file).unwrap(), [9u8; 12_345]);
    let gone = |p: &Path| fs::remove_file(p).unwrap();
    let out = run(&Meanwhile(gone), &env.file, &env.opts, &env.journal);
    assert!(!out.is_replaced(), "{out:?}");
    assert!(!env.file.exists(), "a deleted file does not come back");
    assert!(env.stray_files().is_empty());
    assert!(env.journal.entries().unwrap().is_empty());
}

#[test]
fn shrinker_failure_cleans_partial_output() {
    let env = env();
    let fake = Fake { fail: true, ..Fake::lossless(0.5) };
    let out = run(&fake, &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Failed(_)), "{out:?}");
    assert!(env.stray_files().is_empty());
}

#[test]
fn below_threshold_is_skipped() {
    let mut env = env();
    // Lossy respects min_saving threshold.
    let lossy = Fake { lossy: true, ..Fake::lossless(0.95) };
    let out = run(&lossy, &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(ref s) if s.contains("threshold")), "{out:?}");
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty());

    // With keep_any_lossless = false, lossless also respects min_saving.
    env.opts.keep_any_lossless = false;
    let out = run(&Fake::lossless(0.95), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(ref s) if s.contains("threshold")), "{out:?}");

    // With keep_any_lossless = true (default), lossless keeps any strictly smaller output.
    env.opts.keep_any_lossless = true;
    let out = run(&Fake::lossless(0.95), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Replaced { lossy: false, .. }), "{out:?}");
}

#[test]
fn zero_threshold_keeps_any_smaller_lossy_output() {
    let mut env = env();
    env.opts.min_saving = 0.0;
    let lossy = Fake { lossy: true, ..Fake::lossless(0.98) };
    let out = run(&lossy, &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Replaced { lossy: true, .. }), "{out:?}");
}

#[test]
fn not_enough_space_is_skipped_before_shrinking() {
    let mut env = env();
    env.opts.free_space_margin = u64::MAX / 2;
    let out = run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(ref s) if s.contains("free space")), "{out:?}");
    assert!(env.stray_files().is_empty());
}

#[test]
fn timestamps_carried_over() {
    let env = env();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    fs::File::options()
        .write(true)
        .open(&env.file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old).set_accessed(old))
        .unwrap();
    assert!(run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal).is_replaced());
    assert_eq!(fs::metadata(&env.file).unwrap().modified().unwrap(), old);
}

fn crash_and_recover(point: CrashPoint) -> (Env, RecoveryReport) {
    let mut env = env();
    env.opts.crash_at = Some(point);
    let out = run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Failed(ref s) if s == "simulated crash"));
    // "Restart": reopen the journal from disk.
    let journal = Journal::open(env.journal.path()).unwrap();
    let report = recover(&journal, env.recycler.as_ref()).unwrap();
    env.journal = journal;
    (env, report)
}

#[test]
fn recover_after_crash_before_renames() {
    let (env, report) = crash_and_recover(CrashPoint::AfterPlanned);
    assert_eq!(report.rolled_back.len(), 1);
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty(), "{:?}", env.stray_files());
    assert_eq!(env.only_entry().state, SwapState::Aborted);
    let info = env.journal.abort_info(env.only_entry().id).unwrap().unwrap();
    assert_eq!(info.kind, crate::journal::AbortKind::Crash, "{info:?}");
    assert!(info.message.starts_with("recovered after crash"), "{info:?}");
}

#[test]
fn undo_of_unfinished_swap_is_recorded_as_cancelled() {
    let mut env = env();
    env.opts.crash_at = Some(CrashPoint::AfterPlanned);
    run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    let e = env.only_entry();
    assert_eq!(e.state, SwapState::Planned);
    undo(&e, &env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    let h = env.journal.history().unwrap();
    assert_eq!(h[0].abort.as_ref().unwrap().kind, crate::journal::AbortKind::Cancelled);
}

#[test]
fn recover_after_crash_between_renames() {
    let (env, report) = crash_and_recover(CrashPoint::BetweenRenames);
    assert_eq!(report.rolled_back.len(), 1);
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty(), "{:?}", env.stray_files());
}

#[test]
fn recover_after_unrecorded_swap() {
    let (env, report) = crash_and_recover(CrashPoint::AfterRenames);
    assert_eq!(report.rolled_back.len(), 1, "{report:?}");
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty(), "{:?}", env.stray_files());
}

#[test]
fn recover_after_swap_finishes_recycling() {
    let (env, report) = crash_and_recover(CrashPoint::AfterSwapped);
    assert_eq!(report.completed.len(), 1, "{report:?}");
    assert_eq!(fs::metadata(&env.file).unwrap().len(), 5_000);
    assert!(env.stray_files().is_empty(), "{:?}", env.stray_files());
    let entry = env.only_entry();
    assert_eq!(entry.state, SwapState::OriginalRecycled);
    undo(&entry, &env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
}

#[test]
fn recover_refuses_to_overwrite_foreign_file() {
    let mut env = env();
    env.opts.crash_at = Some(CrashPoint::AfterRenames);
    run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    fs::write(&env.file, b"user wrote something new").unwrap();
    let report = recover(&env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(report.needs_attention.len(), 1);
    assert_eq!(fs::read(&env.file).unwrap(), b"user wrote something new");
    assert!(env.journal.entries().unwrap()[0].backup.exists());
}

#[test]
fn undo_refuses_when_file_changed_after_shrink() {
    let env = env();
    assert!(run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal).is_replaced());
    fs::write(&env.file, b"edited").unwrap();
    assert!(undo(&env.only_entry(), &env.journal, env.recycler.as_ref()).is_err());
    assert_eq!(fs::read(&env.file).unwrap(), b"edited");
}

#[test]
fn recycle_failure_keeps_backup_next_to_file() {
    #[derive(Debug)]
    struct NoBin;
    impl Recycler for NoBin {
        fn recycle(&self, _: &Path) -> io::Result<()> {
            Err(io::Error::other("no recycle bin on this drive"))
        }
        fn restore(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn purge(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
    }
    let mut env = env();
    env.opts.recycler = Arc::new(NoBin);
    let out = run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal);
    let Status::Replaced { original: OriginalFate::KeptAt { backup, .. }, .. } = out.status else {
        panic!("{out:?}")
    };
    assert_eq!(fs::read(&backup).unwrap(), ORIGINAL);
    let entry = env.only_entry();
    assert_eq!(entry.state, SwapState::Swapped);
    undo(&entry, &env.journal, &NoBin).unwrap();
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
    assert!(env.stray_files().is_empty());
}

fn forged(env: &Env, id: SwapId, victim: &Path, state: Record) -> Entry {
    env.journal
        .append(&Record::Planned {
            id,
            time: 1,
            shrinker: "fake".into(),
            original: env.file.clone(),
            candidate: victim.to_path_buf(),
            backup: victim.to_path_buf(),
            target: None,
            size_before: 10_000,
            size_after: 5_000,
            lossy: false,
        })
        .unwrap();
    if !matches!(state, Record::Planned { .. }) {
        env.journal.append(&state).unwrap();
    }
    env.journal.entry(id).unwrap().unwrap()
}

#[test]
fn forged_journal_entries_never_touch_other_files() {
    let env = env();
    let victim = env.root.join("victim.doc");
    fs::write(&victim, b"precious").unwrap();

    let e = forged(&env, 900, &victim, Record::Swapped { id: 900 });
    assert!(entry_problem(&e).is_some());
    assert!(confirm(&e, &env.journal, env.recycler.as_ref()).is_err());
    assert!(undo(&e, &env.journal, env.recycler.as_ref()).is_err());
    let r = confirm_many(std::slice::from_ref(&e), &env.journal, env.recycler.as_ref());
    assert!(r[0].is_err());

    forged(&env, 901, &victim, Record::Planned {
        id: 901, time: 1, shrinker: String::new(), original: PathBuf::new(), candidate: PathBuf::new(),
        backup: PathBuf::new(), target: None, size_before: 0, size_after: 0, lossy: false,
    });
    let report = recover(&env.journal, env.recycler.as_ref()).unwrap();
    assert_eq!(report.needs_attention.len(), 2, "{report:?}");
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
}

#[test]
fn relative_or_dotted_journal_paths_are_refused() {
    let env = env();
    let mut e = Entry {
        id: 5,
        time: 0,
        shrinker: "fake".into(),
        original: PathBuf::from("rel.png"),
        candidate: PathBuf::new(),
        backup: PathBuf::new(),
        target: None,
        size_before: 1,
        size_after: 1,
        lossy: false,
        state: SwapState::Swapped,
    };
    e.backup = backup_path_for(&e.original, 5);
    e.candidate = crate::temp_output_for(&e.original);
    assert!(entry_problem(&e).is_some());
    e.original = env.root.join("..").join("x.png");
    e.backup = backup_path_for(&e.original, 5);
    e.candidate = crate::temp_output_for(&e.original);
    assert!(entry_problem(&e).is_some());
    e.original = env.file.clone();
    e.backup = backup_path_for(&e.original, 5);
    e.candidate = crate::temp_output_for(&e.original);
    assert!(entry_problem(&e).is_none());
}

#[test]
fn garbage_lines_in_the_journal_are_skipped() {
    let env = env();
    assert!(run(&Fake::lossless(0.5), &env.file, &env.opts, &env.journal).is_replaced());
    let path = env.journal.path().to_path_buf();
    let mut data = fs::read(&path).unwrap();
    data.extend_from_slice(b"{not json\n\x00\xff\xfe garbage\n{\"step\":\"swapped\"}\n");
    fs::write(&path, data).unwrap();
    let j = Journal::open(&path).unwrap();
    assert_eq!(j.entries().unwrap().len(), 1);
    let report = recover(&j, env.recycler.as_ref()).unwrap();
    assert_eq!(report.pending_confirmation.len(), 1);
    undo(&j.entries().unwrap()[0], &j, env.recycler.as_ref()).unwrap();
    assert_eq!(fs::read(&env.file).unwrap(), ORIGINAL);
}

#[test]
fn system_folders_are_never_shrunk() {
    let env = env();
    let bin = env.root.join("$Recycle.Bin");
    fs::create_dir(&bin).unwrap();
    let f = bin.join("photo.png");
    fs::write(&f, ORIGINAL).unwrap();
    let out = run(&Fake::lossless(0.5), &f, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(ref s) if s.contains("system")), "{out:?}");
    assert_eq!(fs::read(&f).unwrap(), ORIGINAL);
}

#[test]
fn confirm_many_batches_recycled_and_handles_other_states() {
    let env = env();
    let f1 = env.root.join("a.bin");
    let f2 = env.root.join("b.bin");
    fs::write(&f1, ORIGINAL).unwrap();
    fs::write(&f2, ORIGINAL).unwrap();
    let out1 = run(&Fake::lossless(0.5), &f1, &env.opts, &env.journal);
    let out2 = run(&Fake::lossless(0.5), &f2, &env.opts, &env.journal);
    assert!(out1.is_replaced() && out2.is_replaced());
    let entries = env.journal.entries().unwrap();
    assert_eq!(entries.len(), 2);
    let results = confirm_many(&entries, &env.journal, env.opts.recycler.as_ref());
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert!(env.journal.entries().unwrap().iter().all(|e| e.state == SwapState::Confirmed));
}

#[test]
fn undo_many_restores_the_good_ones_and_reports_the_rest() {
    let env = env();
    let files: Vec<PathBuf> = (0..4).map(|i| env.root.join(format!("{i}.bin"))).collect();
    for f in &files {
        fs::write(f, ORIGINAL).unwrap();
        assert!(run(&Fake::lossless(0.5), f, &env.opts, &env.journal).is_replaced());
    }
    let entries = env.journal.entries().unwrap();
    fs::write(&files[1], b"edited since").unwrap();
    env.recycler.purge(&entries[2].backup).unwrap();

    let res = undo_many(&entries, &env.journal, env.recycler.as_ref());
    assert!(res[0].is_ok() && res[3].is_ok(), "{res:?}");
    assert_eq!(res[1].as_ref().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    assert!(res[2].is_err());
    assert_eq!(fs::read(&files[0]).unwrap(), ORIGINAL);
    assert_eq!(fs::read(&files[1]).unwrap(), b"edited since");
    assert_ne!(fs::read(&files[2]).unwrap(), ORIGINAL);
    assert_eq!(fs::read(&files[3]).unwrap(), ORIGINAL);
    let states: Vec<_> = env.journal.entries().unwrap().into_iter().map(|e| e.state).collect();
    use SwapState::{OriginalRecycled, Undone};
    assert_eq!(states, [Undone, OriginalRecycled, OriginalRecycled, Undone]);
    // The edited file's original never left the bin.
    assert!(!entries[1].backup.exists());
}

#[test]
fn failed_double_rename_rollback_leaves_planned_for_recovery() {
    let env = env();
    let f = env.root.join("stuck.bin");
    fs::write(&f, ORIGINAL).unwrap();
    let mut opts = env.opts.clone();
    opts.crash_at = Some(CrashPoint::BetweenRenames);
    let out = run(&Fake::lossless(0.5), &f, &opts, &env.journal);
    assert!(!out.is_replaced());
    assert!(!f.exists());
    let entry = env.journal.entries().unwrap().pop().unwrap();
    assert_eq!(entry.state, SwapState::Planned);
    assert!(entry.backup.exists());
    let rep = recover(&env.journal, env.opts.recycler.as_ref()).unwrap();
    assert_eq!(rep.rolled_back.len(), 1);
    assert_eq!(fs::read(&f).unwrap(), ORIGINAL);
}

#[cfg(windows)]
#[test]
fn ancestor_junction_is_refused() {
    let env = env();
    let real = env.root.join("real");
    fs::create_dir(&real).unwrap();
    let target = real.join("photo.png");
    fs::write(&target, ORIGINAL).unwrap();
    let junc = env.root.join("junc");
    let ok = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc)
        .arg(&real)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return;
    }
    let via_junc = junc.join("photo.png");
    let out = run(&Fake::lossless(0.5), &via_junc, &env.opts, &env.journal);
    assert!(matches!(out.status, Status::Skipped(ref s) if s.contains("link") || s.contains("junction")), "{out:?}");
    assert_eq!(fs::read(&target).unwrap(), ORIGINAL);
    let _ = fs::remove_dir(&junc);
}

struct ConvertFake;

impl Shrinker for ConvertFake {
    fn name(&self) -> &'static str { "convert-fake" }
    fn accepts(&self, _path: &Path) -> bool { true }
    fn estimate_ratio(&self, _path: &Path) -> f64 { 0.5 }
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let mut data = fs::read(input).unwrap();
        data.truncate(data.len() / 2);
        fs::write(output, data).unwrap();
        Ok(Candidate { output: output.to_path_buf(), lossy: true, target_extension: Some("mp4") })
    }
    fn verify(&self, _original: &Path, _candidate: &Path) -> Result<(), String> { Ok(()) }
}

#[test]
fn target_extension_swap_and_undo_and_conflict() {
    let env = env();
    let avi = env.root.join("clip.avi");
    let mp4 = env.root.join("clip.mp4");
    fs::write(&avi, ORIGINAL).unwrap();

    let out = run(&ConvertFake, &avi, &env.opts, &env.journal);
    assert!(out.is_replaced(), "{out:?}");
    assert!(!avi.exists(), "original .avi replaced");
    assert!(mp4.exists(), "converted .mp4 created");

    let e = env.only_entry();
    assert_eq!(e.dest(), mp4.as_path());
    assert!(entry_problem(&e).is_none());

    undo(&e, &env.journal, env.recycler.as_ref()).unwrap();
    assert!(avi.exists(), "original .avi restored");
    assert!(!mp4.exists(), "converted .mp4 removed on undo");
    assert_eq!(fs::read(&avi).unwrap(), ORIGINAL);

    // Destination already exists: refuse cleanly without overwriting.
    fs::write(&mp4, b"existing").unwrap();
    let out2 = run(&ConvertFake, &avi, &env.opts, &env.journal);
    assert!(matches!(out2.status, Status::Failed(ref s) if s.contains("already exists")), "{out2:?}");
    assert_eq!(fs::read(&mp4).unwrap(), b"existing");
    assert_eq!(fs::read(&avi).unwrap(), ORIGINAL);
}
