//! Items deleted since a scan: finds which of its files and folders are no longer on disk, so
//! the tree can leave them out ([`Tree::without`]) without a new scan.
//!
//! The disk decides, not the delete that was asked for: a folder that was only partly removed
//! keeps what is still there. The paths LostByte deleted something at are also noted next to
//! the saved scans, because a saved scan still lists them the next time it is shown.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::tree::{NodeId, Tree};

const NOTES: &str = "deleted.txt";
/// The oldest notes go once there are more: they only matter for scans saved before them.
const NOTES_AT_MOST: usize = 5000;

/// Names compare as Windows does, whatever their case.
fn key(name: &str) -> String {
    if cfg!(windows) { name.to_lowercase() } else { name.to_string() }
}

/// `path` with short names (`LONGUS~1`) written out, as the scan has them: %TEMP% holds one
/// when the user name is long. What is gone keeps the name it was given.
fn long_names(path: &Path) -> PathBuf {
    if !cfg!(windows) || !path.to_string_lossy().contains('~') {
        return path.to_path_buf();
    }
    for there in path.ancestors() {
        let Ok(full) = fs::canonicalize(there) else { continue };
        let full = full.to_string_lossy();
        let full = match full.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => full.strip_prefix(r"\\?\").unwrap_or(&full).to_string(),
        };
        let rest = path.strip_prefix(there).unwrap_or(Path::new(""));
        return Path::new(&full).join(rest);
    }
    path.to_path_buf()
}

fn parts(path: &Path) -> Vec<String> {
    long_names(path)
        .components()
        .filter(|c| !matches!(c, Component::CurDir | Component::RootDir))
        .map(|c| key(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// The paths to look for, as a tree of names.
#[derive(Default)]
struct Wanted {
    here: bool,
    below: HashMap<String, Wanted>,
}

/// The nodes of `tree` that `paths` name. A path under several scanned places has a node in each.
pub fn locate(tree: &Tree, paths: &[PathBuf]) -> Vec<NodeId> {
    let mut found = Vec::new();
    if tree.is_empty() {
        return found;
    }
    let root = tree.root();
    let tops: Vec<NodeId> = if tree.is_virtual() { tree.children(root).collect() } else { vec![root] };
    for top in tops {
        let place = tree.path_buf(top);
        // The place is offline: nothing in it was deleted.
        if !place.exists() {
            continue;
        }
        let base = parts(&place);
        let mut wanted = Wanted::default();
        for p in paths {
            let p = parts(p);
            if p.starts_with(&base) {
                let mut at = &mut wanted;
                for name in &p[base.len()..] {
                    at = at.below.entry(name.clone()).or_default();
                }
                at.here = true;
            } else if base.starts_with(&p) {
                wanted.here = true;
            }
        }
        let mut stack = vec![(top, &wanted)];
        while let Some((id, w)) = stack.pop() {
            if w.here {
                found.push(id);
            } else if !w.below.is_empty() {
                stack.extend(tree.children(id).filter_map(|c| Some((c, w.below.get(&key(&tree.name(c)))?))));
            }
        }
    }
    found
}

/// Nothing is at `path` any more (and not just unreadable).
pub fn is_gone(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound) && !is_listed(path)
}

/// Windows cannot open some names by their path (a dot or space at the end, letters that are
/// not valid Unicode): only their folder's listing tells whether they are there.
fn is_listed(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| key(&n.to_string_lossy())) else { return false };
    if !name.ends_with(['.', ' ']) && !name.contains(char::REPLACEMENT_CHARACTER) {
        return false;
    }
    let Some(entries) = path.parent().and_then(|p| fs::read_dir(p).ok()) else { return false };
    entries.flatten().any(|e| key(&e.file_name().to_string_lossy()) == name)
}

/// What `tree` still lists at `paths`, or in the folders they name, that is not on disk any
/// more. Reads the disk: not for the UI thread.
pub fn missing(tree: &Tree, paths: &[PathBuf]) -> HashSet<NodeId> {
    let mut gone = HashSet::new();
    for id in locate(tree, paths) {
        let path = tree.path_buf(id);
        if is_gone(&path) {
            gone.insert(id);
        } else if tree.node(id).is_dir {
            compare(tree, id, &path, &mut gone);
        }
    }
    gone
}

/// Adds what folder `id` lists that is not in `dir`. A folder that cannot be read keeps all.
fn compare(tree: &Tree, id: NodeId, dir: &Path, gone: &mut HashSet<NodeId>) {
    if tree.children(id).is_empty() {
        return;
    }
    let Ok(Ok(there)) = fs::read_dir(dir).map(|entries| {
        entries.map(|e| e.map(|e| key(&e.file_name().to_string_lossy()))).collect::<io::Result<HashSet<String>>>()
    }) else {
        return;
    };
    for c in tree.children(id) {
        let name = tree.name(c);
        let path = dir.join(&*name);
        if there.contains(&key(&name)) {
            if tree.node(c).is_dir {
                compare(tree, c, &path, gone);
            }
        } else if is_gone(&path) {
            gone.insert(c);
        }
    }
}

fn read_notes(dir: &Path) -> Vec<(i64, String)> {
    let text = fs::read_to_string(dir.join(NOTES)).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let (time, path) = l.split_once('\t')?;
            Some((time.parse().ok()?, path.to_string()))
        })
        .collect()
}

/// Notes in the cache folder `dir` that something at `paths` was deleted at `now` (seconds
/// since the Unix epoch).
pub fn note(dir: &Path, paths: &[PathBuf], now: i64) -> io::Result<()> {
    let new: HashSet<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).filter(|p| !p.contains('\n')).collect();
    let mut notes = read_notes(dir);
    notes.retain(|(_, p)| !new.contains(p));
    notes.extend(new.into_iter().map(|p| (now, p)));
    let extra = notes.len().saturating_sub(NOTES_AT_MOST);
    let text: String = notes[extra..].iter().map(|(t, p)| format!("{t}\t{p}\n")).collect();
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{NOTES}.tmp{}", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, dir.join(NOTES))
}

/// Paths noted in `dir` since `time`.
pub fn noted_since(dir: &Path, time: i64) -> Vec<PathBuf> {
    read_notes(dir).into_iter().filter(|&(t, _)| t >= time).map(|(_, p)| PathBuf::from(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Progress, scan};

    fn write(p: PathBuf, size: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; size]).unwrap();
    }

    fn sample(dir: &Path) -> Tree {
        write(dir.join("a").join("one.bin"), 100);
        write(dir.join("a").join("two.bin"), 50);
        write(dir.join("a").join("deep").join("three.bin"), 25);
        write(dir.join("b").join("four.bin"), 10);
        scan(dir, &Progress::default()).unwrap().result.tree
    }

    fn names(tree: &Tree) -> Vec<String> {
        let mut v: Vec<String> = (0..tree.len() as NodeId).filter(|&i| i != tree.root()).map(|i| tree.name(i).to_string()).collect();
        v.sort();
        v
    }

    #[test]
    fn deleted_items_leave_the_tree_and_its_sizes() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = sample(tmp.path());
        let one = tmp.path().join("a").join("one.bin");
        assert!(missing(&tree, std::slice::from_ref(&one)).is_empty(), "still there");
        fs::remove_file(&one).unwrap();
        fs::remove_dir_all(tmp.path().join("b")).unwrap();
        let gone = missing(&tree, &[one, tmp.path().join("b")]);
        let (after, map) = tree.without(&gone);
        assert_eq!(names(&after), ["a", "deep", "three.bin", "two.bin"]);
        let root = after.node(after.root());
        assert_eq!((root.size, root.files), (75, 2));
        for old in 0..tree.len() as NodeId {
            match map[old as usize] {
                crate::tree::NO_PARENT => assert!(["one.bin", "b", "four.bin"].contains(&&*tree.name(old))),
                new => assert_eq!(after.path(new), tree.path(old)),
            }
        }
        let again = scan(tmp.path(), &Progress::default()).unwrap().result.tree;
        assert_eq!(after.extension_breakdown(), again.extension_breakdown(), "the same as a new scan");
    }

    #[test]
    fn a_partly_deleted_folder_keeps_what_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = sample(tmp.path());
        let a = tmp.path().join("a");
        fs::remove_file(a.join("deep").join("three.bin")).unwrap();
        fs::remove_file(a.join("two.bin")).unwrap();
        let (after, _) = tree.without(&missing(&tree, &[a]));
        assert_eq!(names(&after), ["a", "b", "deep", "four.bin", "one.bin"]);
        assert_eq!(after.node(after.root()).size, 110);
    }

    #[test]
    fn works_for_several_places_in_one_tree() {
        let (x, y) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let tree = Tree::combine("both", vec![sample(x.path()), sample(y.path())]);
        fs::remove_dir_all(y.path().join("a")).unwrap();
        let (after, _) = tree.without(&missing(&tree, &[y.path().join("a")]));
        assert!(after.is_virtual());
        assert_eq!(after.node(after.root()).size, 195);
        let paths: Vec<PathBuf> = after.children(after.root()).map(|c| after.path_buf(c)).collect();
        assert_eq!(paths, [x.path(), y.path()]);
    }

    #[test]
    fn an_offline_place_loses_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("usb");
        let tree = sample(&dir);
        fs::rename(&dir, tmp.path().join("away")).unwrap();
        assert!(missing(&tree, &[dir.join("a")]).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn letter_case_does_not_matter() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = sample(tmp.path());
        fs::remove_dir_all(tmp.path().join("a")).unwrap();
        let typed = PathBuf::from(tmp.path().join("A").to_string_lossy().to_uppercase());
        assert_eq!(missing(&tree, &[typed]).len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn short_names_are_understood() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a rather long name");
        let tree = sample(&dir);
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = [0u16; 1024];
        // SAFETY: a terminated string and a buffer of the given length.
        let n = unsafe { windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), 1024) };
        let short = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n as usize]));
        fs::remove_dir_all(dir.join("a")).unwrap();
        if short == dir {
            eprintln!("this drive makes no short names: not tested");
        }
        assert_eq!(missing(&tree, std::slice::from_ref(&short)).len(), 1, "{short:?}");
        assert_eq!(missing(&tree, &[short.join("a")]).len(), 1, "{short:?}");
    }

    #[test]
    fn notes_keep_the_newest_time_of_each_path() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (PathBuf::from("C:\\a"), PathBuf::from("C:\\b"));
        assert!(noted_since(tmp.path(), 0).is_empty());
        note(tmp.path(), &[a.clone(), b.clone()], 10).unwrap();
        note(tmp.path(), std::slice::from_ref(&a), 20).unwrap();
        assert_eq!(noted_since(tmp.path(), 11), [a]);
        assert_eq!(noted_since(tmp.path(), 0).len(), 2);
        let many: Vec<PathBuf> = (0..NOTES_AT_MOST).map(|i| PathBuf::from(format!("C:\\{i}"))).collect();
        note(tmp.path(), &many, 30).unwrap();
        assert_eq!(noted_since(tmp.path(), 0).len(), NOTES_AT_MOST);
    }
}
