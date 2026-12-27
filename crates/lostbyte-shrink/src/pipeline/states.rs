//! Undo, confirm and crash recovery from every state a swap can be in.
//!
//! What a swap can leave behind is finite: each of its places holds nothing, the original, the
//! shrunk copy, or a file of the user's own that was put there later. This goes through all of
//! them, in every journal state, with a Recycle Bin that works and one that does not, and runs
//! the real code on real files. As every state is covered, so is every state that a crash or an
//! earlier undo, confirm or recovery can leave.
//!
//! Outside this model: a user's file at the shrunk copy's place with exactly its size (LostByte
//! tells its own copy by the size), and another program changing files during the call.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum What {
    Original,
    Shrunk,
    Users,
}
use What::*;

impl What {
    fn data(self) -> &'static [u8] {
        match self {
            Original => &[b'o'; 100],
            Shrunk => &[b's'; 50],
            Users => &[b'u'; 70],
        }
    }
}

/// What is at one place.
type Place = Option<What>;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Disk {
    original: Place,
    /// Only when the swap changed the extension.
    target: Place,
    backup: Place,
    candidate: Place,
    bin: Place,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Undo,
    UndoMany,
    Confirm,
    ConfirmMany,
    Recover,
}

/// A bin that cannot be reached.
#[derive(Debug)]
struct NoBin;

impl Recycler for NoBin {
    fn recycle(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::other("no bin"))
    }
    fn restore(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::other("no bin"))
    }
    fn purge(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::other("no bin"))
    }
}

fn put(path: &Path, what: Place) {
    match what {
        Some(what) => fs::write(path, what.data()).unwrap(),
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

fn get(path: &Path) -> Place {
    let data = fs::read(path).ok()?;
    Some([Original, Shrunk, Users].into_iter().find(|w| w.data() == data).expect("a file's content changed"))
}

fn records(state: SwapState, planned: Record) -> Vec<Record> {
    let id = planned.id();
    let mut all = vec![planned];
    all.extend(match state {
        SwapState::Planned => vec![],
        SwapState::Swapped => vec![Record::Swapped { id }],
        SwapState::OriginalRecycled => vec![Record::Swapped { id }, Record::OriginalRecycled { id }],
        SwapState::OriginalDeleted => vec![Record::Swapped { id }, Record::OriginalDeleted { id }],
        SwapState::Confirmed => vec![Record::Swapped { id }, Record::OriginalRecycled { id }, Record::Confirmed { id }],
        SwapState::Undone => vec![Record::Swapped { id }, Record::OriginalRecycled { id }, Record::Undone { id }],
        SwapState::Aborted => vec![Record::aborted(id, AbortKind::Failure, "test")],
    });
    all
}

const STATES: [SwapState; 7] = [
    SwapState::Planned,
    SwapState::Swapped,
    SwapState::OriginalRecycled,
    SwapState::OriginalDeleted,
    SwapState::Confirmed,
    SwapState::Undone,
    SwapState::Aborted,
];

fn disks(new_name: bool) -> Vec<Disk> {
    let mut all = Vec::new();
    for original in [None, Some(Original), Some(Shrunk), Some(Users)] {
        for target in if new_name { vec![None, Some(Shrunk), Some(Users)] } else { vec![None] } {
            for backup in [None, Some(Original)] {
                for candidate in [None, Some(Shrunk)] {
                    for bin in [None, Some(Original)] {
                        all.push(Disk { original, target, backup, candidate, bin });
                    }
                }
            }
        }
    }
    all
}

/// Runs every action on every disk with the journal at `state`. Returns how many cases that
/// were, and what went wrong, one line each.
fn problems(new_name: bool, state: SwapState) -> (usize, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("files");
    fs::create_dir(&folder).unwrap();
    let original = std::path::absolute(folder.join("clip.avi")).unwrap();
    let target = original.with_extension("mp4");
    let (backup, candidate) = (backup_path_for(&original, 1), temp_output_for(&original));
    let bin = FolderRecycler::new(dir.path().join("bin")).unwrap();
    let slot = bin.slot(&backup);
    let journal_file = dir.path().join("journal.jsonl");
    let planned = Record::Planned {
        id: 1,
        time: 0,
        shrinker: "test".into(),
        original: original.clone(),
        candidate: candidate.clone(),
        backup: backup.clone(),
        target: new_name.then(|| target.clone()),
        size_before: Original.data().len() as u64,
        size_after: Shrunk.data().len() as u64,
        lossy: true,
    };
    let recyclers: [(&str, &dyn Recycler); 2] = [("bin", &bin), ("no bin", &NoBin)];
    let (mut cases, mut wrong) = (0, Vec::new());
    let lines: Vec<String> =
        records(state, planned.clone()).iter().map(|r| serde_json::to_string(r).unwrap() + "\n").collect();
    for before in disks(new_name) {
        for action in [Action::Undo, Action::UndoMany, Action::Confirm, Action::ConfirmMany, Action::Recover] {
            for (bin_name, recycler) in recyclers {
                put(&original, before.original);
                put(&target, before.target);
                put(&backup, before.backup);
                put(&candidate, before.candidate);
                put(&slot, before.bin);
                fs::write(&journal_file, lines.concat()).unwrap();
                let journal = Journal::open(&journal_file).unwrap();
                let entry = journal.entries().unwrap().pop().unwrap();
                assert_eq!((entry.state, entry_problem(&entry)), (state, None));
                let worked = match action {
                    Action::Undo => undo(&entry, &journal, recycler).is_ok(),
                    Action::UndoMany => undo_many(&[entry], &journal, recycler).pop().unwrap().is_ok(),
                    Action::Confirm => confirm(&entry, &journal, recycler).is_ok(),
                    Action::ConfirmMany => confirm_many(&[entry], &journal, recycler).pop().unwrap().is_ok(),
                    Action::Recover => recover(&journal, recycler).is_ok(),
                };
                let after = Disk {
                    original: get(&original),
                    target: get(&target),
                    backup: get(&backup),
                    candidate: get(&candidate),
                    bin: get(&slot),
                };
                let now = journal.entries().unwrap().pop().unwrap().state;
                cases += 1;
                let mut check = |ok: bool, what: &str| {
                    if !ok {
                        wrong.push(format!("{what}: {action:?} of {state:?} with {bin_name}, {before:?} -> {after:?} {now:?}"));
                    }
                };
                let undoes = matches!(action, Action::Undo | Action::UndoMany);
                let confirms = matches!(action, Action::Confirm | Action::ConfirmMany);
                let has = |d: &Disk| [d.original, d.backup, d.bin].contains(&Some(Original));
                let finished = matches!(state, SwapState::Swapped | SwapState::OriginalRecycled);

                check(before.original != Some(Users) || after.original == Some(Users), "a file of the user's was lost");
                check(before.target != Some(Users) || after.target == Some(Users), "a file of the user's was lost");
                // Only a confirm of a finished swap deletes an original.
                check((confirms && finished) || !has(&before) || has(&after), "the original was lost");
                check(!confirms || (after.original, after.target) == (before.original, before.target), "confirm touched the file in use");
                check(!(confirms && worked) || now == SwapState::Confirmed, "confirmed but not recorded");
                check(!(undoes && worked) || after.original == Some(Original) || state == SwapState::Planned, "undone without the original in place");
                check(!(undoes && worked) || matches!(now, SwapState::Undone | SwapState::Aborted), "undone but not recorded");
                check(!state.is_final() || (after == before && now == state), "a settled swap was changed");
            }
        }
    }
    (cases, wrong)
}

fn all_hold(new_name: bool, expected: usize) {
    let each: Vec<_> = std::thread::scope(|s| {
        STATES.map(|state| s.spawn(move || problems(new_name, state))).into_iter().map(|t| t.join().unwrap()).collect()
    });
    let cases: usize = each.iter().map(|e| e.0).sum();
    let wrong: Vec<String> = each.into_iter().flat_map(|e| e.1).collect();
    assert_eq!(cases, expected, "every case ran");
    assert!(wrong.is_empty(), "{} of {cases} cases:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn no_state_loses_a_file() {
    all_hold(false, 4 * 2 * 2 * 2 * 7 * 5 * 2);
}

#[test]
fn no_state_loses_a_file_when_the_extension_changed() {
    all_hold(true, 4 * 3 * 2 * 2 * 2 * 7 * 5 * 2);
}
