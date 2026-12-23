//! End-to-end run of the Shrink and History engines on a throwaway copy of a demo
//! folder. Ignored by default: `LOSTBYTE_E2E_DIR` is the copy (it is changed), and
//! `LOSTBYTE_E2E_PRISTINE` the untouched original every result is compared with, byte for byte.
//! Everything removed goes to folder bins inside the copy's parent, never the Recycle Bin.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use lostbyte_shrink::journal::{Journal, Record};
use lostbyte_shrink::pipeline::{FolderRecycler, backup_path_for};
use lostbyte_shrink::queue::{CpuLimit, JobState, Queue, confirm_all, history, recover_on_startup, undo};
use lostbyte_shrink::video::Preset;

use super::jobs;
use super::options::Options;
use super::plan::{self, Capabilities};

fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn same_as_pristine(work: &Path, pristine: &Path, what: &str) {
    let a = files(work);
    let b = files(pristine);
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>(), "{what}: file lists differ");
    for (k, v) in &b {
        assert!(a[k] == *v, "{what}: {k} differs from the original");
    }
    println!("ok  {what}: {} files identical to the original", b.len());
}

fn scan(dir: &Path) -> lostbyte_core::tree::Tree {
    lostbyte_core::scan::scan(dir, &lostbyte_core::scan::Progress::default()).unwrap().result.tree
}

#[test]
#[ignore]
fn demo_folder_end_to_end() {
    let (Some(work), Some(pristine)) = (std::env::var_os("LOSTBYTE_E2E_DIR"), std::env::var_os("LOSTBYTE_E2E_PRISTINE"))
    else {
        eprintln!("skipped: set LOSTBYTE_E2E_DIR and LOSTBYTE_E2E_PRISTINE");
        return;
    };
    let (work, pristine) = (PathBuf::from(work), PathBuf::from(pristine));
    let side = work.with_extension("e2e");
    let _ = fs::remove_dir_all(&side);
    fs::create_dir_all(&side).unwrap();
    let journal = side.join("journal.jsonl");
    let bin = Arc::new(FolderRecycler::new(side.join("bin")).unwrap());
    same_as_pristine(&work, &pristine, "start");

    let caps = Capabilities::detect();
    println!("video: {:?}", caps.video_unavailable);

    let opts = Options::default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let tree = scan(&work);
    let groups = plan::estimate(plan::collect(&tree, &lostbyte_core::classify::label_tree(&tree, &lostbyte_core::classify::Context::this_pc()), &opts), &caps, &opts, &|_, _| {});
    for g in &groups {
        println!("plan {:?}: {} files, {} -> {} bytes, {} already small", g.kind, g.items.len(), g.size(), g.after(), g.already_small);
    }
    let jobs_list = plan::queue(&groups);
    assert!(!jobs_list.is_empty(), "the demo has PNG/JPEG to shrink");

    let mut qopts = jobs::options(&opts, CpuLimit::default(), None);
    qopts.journal_path = journal.clone();
    qopts.recycler = bin.clone();
    let run = |qopts: lostbyte_shrink::queue::QueueOptions| {
        let t = Instant::now();
        let q = Queue::start(jobs::planned(&jobs_list, Preset::KeepQuality, None, &opts, 100), qopts).unwrap();
        q.pause();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(q.snapshot().paused);
        q.resume();
        let s = q.wait();
        for j in &s.jobs {
            println!("job {}: {:?}", j.path.display(), j.state);
        }
        println!("queue: {} done, {} skipped, {} failed in {:?}", s.totals.files_done, s.totals.files_skipped, s.totals.files_failed, t.elapsed());
        s
    };
    let s = run(qopts.clone());
    assert!(s.totals.files_done > 0);
    assert!(s.jobs.iter().all(|j| !matches!(j.state, JobState::Failed { .. })), "no failures");

    for h in history(&journal).unwrap() {
        undo(&journal, h.entry.id, &*bin).unwrap_or_else(|e| println!("undo {}: {e}", h.entry.original.display()));
    }
    same_as_pristine(&work, &pristine, "shrink then undo");

    let s = run(qopts.clone());
    assert!(s.totals.files_done > 0);
    let report = confirm_all(&journal, &*bin).unwrap();
    println!("confirm: {} confirmed, {} bytes freed", report.confirmed.len(), report.bytes_freed);
    assert!(fs::read_dir(side.join("bin")).unwrap().next().is_none(), "the bin is empty after confirm");

    // Crash between the two renames of a swap, then startup recovery.
    let victim = work.join("photos-copy").join("pic0.png");
    let original = fs::read(&victim).unwrap();
    let j = Journal::open(&journal).unwrap();
    let id = j.next_id();
    j.append(&Record::Planned {
        id,
        time: now as u64,
        shrinker: "png (oxipng)".into(),
        original: victim.clone(),
        candidate: lostbyte_shrink::temp_output_for(&victim),
        backup: backup_path_for(&victim, id),
        target: None,
        size_before: original.len() as u64,
        size_after: 1,
        lossy: false,
    })
    .unwrap();
    drop(j);
    fs::rename(&victim, backup_path_for(&victim, id)).unwrap();
    let r = recover_on_startup(&journal, &*bin).unwrap();
    println!("recover: {} rolled back, {} need attention", r.rolled_back.len(), r.needs_attention.len());
    assert_eq!(r.rolled_back.len(), 1);
    assert_eq!(fs::read(&victim).unwrap(), original, "recovery put the original back");

    let _ = fs::remove_dir_all(&side);
}
