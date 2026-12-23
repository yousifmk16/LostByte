//! Build folders a developer's tools can make again: Cargo's `target` and npm's
//! `node_modules`. Found in the last scan (no disk walk) and deleted for good when ticked on
//! the Temporary files page.
//!
//! A folder counts only with proof next to it that it can be rebuilt, and never inside
//! installed programs or a program's own data, where a `node_modules` is part of the program.
//! The proof is checked again on disk right before deleting.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lostbyte_core::tree::{NodeId, Tree};
use rayon::prelude::*;

use super::temp::{is_link, remove_file};

/// Smaller ones are not worth a row.
const MIN_BYTES: u64 = 1024 * 1024;
/// Rows shown at most, largest first.
const MAX_ROWS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Cargo,
    Node,
}

impl Kind {
    const ALL: [Kind; 2] = [Kind::Cargo, Kind::Node];

    pub fn folder(self) -> &'static str {
        match self {
            Kind::Cargo => "target",
            Kind::Node => "node_modules",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Kind::Cargo => "Rust build output. The next build takes longer. Files and folders in it that Cargo did not make are kept.",
            Kind::Node => "Installed packages. Your package manager's install command brings them back.",
        }
    }

    /// Files that must be next to the folder: every group needs one of its names.
    fn beside(self) -> &'static [&'static [&'static str]] {
        match self {
            Kind::Cargo => &[&["Cargo.toml"]],
            // The lock file is what makes the same packages installable again.
            Kind::Node => &[
                &["package.json"],
                &["package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "pnpm-lock.yaml", "bun.lock", "bun.lockb"],
            ],
        }
    }

    /// Files the tool itself writes at the top of the folder; one must be there (if any are listed).
    fn inside(self) -> &'static [&'static str] {
        match self {
            Kind::Cargo => &[".rustc_info.json", "CACHEDIR.TAG"],
            Kind::Node => &[],
        }
    }

    fn proven(self, beside: impl Fn(&str) -> bool, inside: impl Fn(&str) -> bool) -> bool {
        self.beside().iter().all(|names| names.iter().any(|n| beside(n)))
            && (self.inside().is_empty() || self.inside().iter().any(|n| inside(n)))
    }

    fn of_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| name.eq_ignore_ascii_case(k.folder()))
    }
}

/// One build folder of the scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub kind: Kind,
    pub path: PathBuf,
    pub size: u64,
    pub files: u32,
}

/// Folders whose contents belong to Windows or to installed programs. Names starting with a
/// dot hold a tool's own data (`.vscode\extensions`, `.cargo`).
fn off_limits(name: &str) -> bool {
    const NAMES: [&str; 6] =
        ["windows", "program files", "program files (x86)", "programdata", "appdata", "system volume information"];
    name.starts_with(['.', '$']) || NAMES.iter().any(|n| name.eq_ignore_ascii_case(n))
}

/// Whether `path` runs through a folder build folders are never taken from.
pub fn in_off_limits(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::Normal(n) if off_limits(&n.to_string_lossy())))
}

/// The build folders of `tree`, largest first. Reads only the scan.
pub fn find(tree: &Tree) -> Vec<Found> {
    let mut out = Vec::new();
    if tree.is_empty() || in_off_limits(&tree.path_buf(tree.root())) {
        return out;
    }
    let has_file = |dir: NodeId, want: &str| {
        tree.children(dir).any(|c| !tree.node(c).is_dir && tree.with_name(c, |n| n.eq_ignore_ascii_case(want)))
    };
    let mut stack = vec![tree.root()];
    while let Some(dir) = stack.pop() {
        for c in tree.children(dir) {
            let node = tree.node(c);
            if !node.is_dir || node.size < MIN_BYTES {
                continue;
            }
            let (kind, skip) = tree.with_name(c, |n| (Kind::of_name(n), off_limits(n)));
            if skip {
                continue;
            }
            match kind {
                Some(kind) if kind.proven(|n| has_file(dir, n), |n| has_file(c, n)) => {
                    out.push(Found { kind, path: tree.path_buf(c), size: node.size, files: node.files });
                }
                // Unproven packages: nothing below them is a project of the user's.
                Some(Kind::Node) => {}
                _ => stack.push(c),
            }
        }
    }
    out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    out.truncate(MAX_ROWS);
    out
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub deleted: u64,
    pub freed: u64,
    /// Files and folders in use or locked, left where they are.
    pub in_use: u64,
    /// Files and folders at the top of a `target` that Cargo did not make.
    pub kept: u64,
}

/// Whether Cargo made this folder at the top of a `target`: one of its fixed names, or a custom
/// profile or a platform (`x86_64-pc-windows-gnu`), known by what Cargo puts in it.
fn made_by_cargo(dir: &Path) -> bool {
    const NAMES: [&str; 5] = ["debug", "release", "doc", "package", "tmp"];
    const INSIDE: [&str; 3] = [".cargo-lock", ".fingerprint", "CACHEDIR.TAG"];
    dir.file_name().is_some_and(|n| NAMES.iter().any(|k| n.eq_ignore_ascii_case(k)))
        || INSIDE.iter().any(|k| dir.join(k).exists())
}

/// Deletes a build folder for good after checking on disk that it still is one. Links inside
/// are removed themselves, never what they point to. `freed` rises as bytes go; `cancel` stops
/// between files.
pub fn remove(path: &Path, cancel: &AtomicBool, freed: &AtomicU64) -> io::Result<Removed> {
    let refuse = |why: &str| Err(io::Error::other(format!("{} {why}; left alone", path.display())));
    let kind = path.file_name().and_then(|n| Kind::of_name(&n.to_string_lossy()));
    let (Some(kind), Some(parent)) = (kind, path.parent()) else {
        return refuse("is not a build folder");
    };
    let meta = fs::symlink_metadata(path)?;
    if is_link(&meta) || !meta.is_dir() {
        return refuse("is not a plain folder");
    }
    if !kind.proven(|n| parent.join(n).is_file(), |n| path.join(n).is_file()) {
        return refuse("no longer looks like a build folder");
    }
    let count = Count::default();
    // The tool's own marker files go last: a stopped or partly blocked run can be repeated.
    let (mut markers, mut rest) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let (path, name) = (entry.path(), entry.file_name());
        if kind != Kind::Cargo {
            rest.push(path);
        } else if kind.inside().iter().any(|n| name.eq_ignore_ascii_case(n)) {
            markers.push(path);
        } else if entry.metadata().is_ok_and(|m| m.is_dir() && !is_link(&m)) && made_by_cargo(&path) {
            rest.push(path);
        } else {
            count.kept.fetch_add(1, Ordering::Relaxed);
        }
    }
    rest.par_iter().for_each(|p| remove_entry(p, cancel, freed, &count));
    if !cancel.load(Ordering::Relaxed) && count.in_use.load(Ordering::Relaxed) == 0 {
        markers.iter().for_each(|p| remove_entry(p, cancel, freed, &count));
        // Only goes when empty.
        let _ = fs::remove_dir(path);
    }
    Ok(count.report())
}

#[derive(Default)]
struct Count {
    deleted: AtomicU64,
    freed: AtomicU64,
    in_use: AtomicU64,
    kept: AtomicU64,
}

impl Count {
    fn report(&self) -> Removed {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Removed { deleted: get(&self.deleted), freed: get(&self.freed), in_use: get(&self.in_use), kept: get(&self.kept) }
    }
}

fn remove_entry(path: &Path, cancel: &AtomicBool, freed: &AtomicU64, count: &Count) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let blocked = || {
        count.in_use.fetch_add(1, Ordering::Relaxed);
    };
    // symlink_metadata: the entry itself, never what a link points to.
    let Ok(meta) = fs::symlink_metadata(path) else { return blocked() };
    if is_link(&meta) {
        // A directory link needs remove_dir, a file link remove_file; neither touches the target.
        if fs::remove_dir(path).is_err() && fs::remove_file(path).is_err() {
            blocked();
        }
        return;
    }
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else { return blocked() };
        let inside: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        inside.par_iter().for_each(|p| remove_entry(p, cancel, freed, count));
        // Still holds something blocked (already counted) or the run was stopped.
        let _ = fs::remove_dir(path);
        return;
    }
    if remove_file(path, &meta).is_ok() {
        count.deleted.fetch_add(1, Ordering::Relaxed);
        count.freed.fetch_add(meta.len(), Ordering::Relaxed);
        freed.fetch_add(meta.len(), Ordering::Relaxed);
    } else {
        blocked();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};

    /// A tree from file paths below `root`, 2 MB each.
    fn tree(root: &str, files: &[&str]) -> Tree {
        let mut entries = vec![RawEntry { name: root.into(), parent: NO_PARENT, size: 0, is_dir: true, hidden: false, modified: 0 }];
        let mut dirs = std::collections::HashMap::from([(String::new(), 0)]);
        for f in files {
            let parts: Vec<&str> = f.split('/').collect();
            let (mut at, mut key) = (0, String::new());
            for (i, name) in parts.iter().enumerate() {
                let is_dir = i + 1 < parts.len();
                key = format!("{key}/{name}");
                if let Some(&id) = dirs.get(&key) {
                    at = id;
                    continue;
                }
                let size = if is_dir { 0 } else { 2 * MIN_BYTES };
                entries.push(RawEntry { name: (*name).into(), parent: at, size, is_dir, hidden: false, modified: 0 });
                at = (entries.len() - 1) as NodeId;
                dirs.insert(key.clone(), at);
            }
        }
        Tree::build(entries, 0)
    }

    fn names(root: &str, files: &[&str]) -> Vec<String> {
        let root_path = PathBuf::from(root);
        let mut v: Vec<String> = find(&tree(root, files))
            .into_iter()
            .map(|f| f.path.strip_prefix(&root_path).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        v.sort();
        v
    }

    #[cfg(windows)]
    #[test]
    fn finds_only_folders_that_can_be_rebuilt() {
        let got = names(
            r"D:\",
            &[
                "rust/Cargo.toml",
                "rust/target/CACHEDIR.TAG",
                "rust/target/debug/app.exe",
                "web/package.json",
                "web/yarn.lock",
                "web/node_modules/a/index.js",
                // Not inside another one.
                "web/node_modules/a/package.json",
                "web/node_modules/a/yarn.lock",
                "web/node_modules/a/node_modules/b/index.js",
                // A folder that only shares the name.
                "photos/target/shot.raw",
                "mine/Cargo.toml",
                "mine/target/photo.raw",
                // No lock file: the same packages may not come back.
                "nolock/package.json",
                "nolock/node_modules/x/index.js",
            ],
        );
        assert_eq!(got, ["rust/target", "web/node_modules"]);
    }

    #[cfg(windows)]
    #[test]
    fn leaves_installed_programs_alone() {
        let app = |dir: &str| {
            ["package.json", "package-lock.json", "node_modules/x/index.js"].map(|f| format!("{dir}/{f}"))
        };
        let files: Vec<String> = [
            "Program Files/Tool/resources/app",
            "Program Files (x86)/Tool",
            "ProgramData/Tool",
            "Users/me/AppData/Local/Tool",
            "Users/me/.vscode/extensions/ext",
            "Windows/Tool",
            "Users/me/code/site",
        ]
        .iter()
        .flat_map(|d| app(d))
        .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        assert_eq!(names(r"C:\", &files), ["Users/me/code/site/node_modules"]);
        // Also when the scan starts inside such a folder.
        let inside = ["package.json", "package-lock.json", "node_modules/x/index.js"];
        assert!(names(r"C:\Program Files\Tool", &inside).is_empty());
    }

    fn put(p: PathBuf) -> PathBuf {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![1u8; 100]).unwrap();
        p
    }

    fn run(p: &Path) -> io::Result<Removed> {
        remove(p, &AtomicBool::new(false), &AtomicU64::new(0))
    }

    #[test]
    fn keeps_folders_cargo_did_not_make() {
        let d = tempfile::tempdir().unwrap();
        put(d.path().join("Cargo.toml"));
        let t = d.path().join("target");
        put(t.join("CACHEDIR.TAG"));
        let made = ["release/app.exe", "x86_64-pc-windows-gnu/CACHEDIR.TAG", "dist/.fingerprint/a", "doc/index.html"];
        let made = made.map(|f| put(t.join(f)));
        let mine = put(t.join("screenshots/before.png"));
        let r = run(&t).unwrap();
        assert_eq!((r.deleted, r.kept, r.in_use), (5, 1, 0));
        assert!(mine.exists() && made.iter().all(|f| !f.exists()));
    }

    #[test]
    fn removes_cargo_output_but_keeps_loose_files() {
        let d = tempfile::tempdir().unwrap();
        let src = put(d.path().join("src/main.rs"));
        put(d.path().join("Cargo.toml"));
        let t = d.path().join("target");
        put(t.join("CACHEDIR.TAG"));
        let exe = put(t.join("debug/deps/app.exe"));
        let mut ro = fs::metadata(&exe).unwrap().permissions();
        ro.set_readonly(true);
        fs::set_permissions(&exe, ro).unwrap();
        let mine = put(t.join("my-notes.txt"));
        let r = run(&t).unwrap();
        assert_eq!(r, Removed { deleted: 2, freed: 200, in_use: 0, kept: 1 });
        assert!(mine.exists() && src.exists() && !t.join("debug").exists());

        fs::remove_file(mine).unwrap();
        put(t.join("CACHEDIR.TAG"));
        run(&t).unwrap();
        assert!(!t.exists(), "an empty folder goes too");
    }

    #[test]
    fn refuses_a_folder_without_proof() {
        let d = tempfile::tempdir().unwrap();
        let photo = put(d.path().join("target/photo.raw"));
        assert!(run(&d.path().join("target")).is_err());
        put(d.path().join("Cargo.toml"));
        assert!(run(&d.path().join("target")).is_err());
        let lib = put(d.path().join("node_modules/x/index.js"));
        put(d.path().join("package.json"));
        assert!(run(&d.path().join("node_modules")).is_err());
        assert!(run(&d.path().join("node_modules/x")).is_err());
        assert!(photo.exists() && lib.exists());
        put(d.path().join("pnpm-lock.yaml"));
        assert_eq!(run(&d.path().join("node_modules")).unwrap().deleted, 1);
        assert!(!d.path().join("node_modules").exists());
    }

    #[test]
    fn a_stopped_run_can_be_repeated() {
        let d = tempfile::tempdir().unwrap();
        put(d.path().join("Cargo.toml"));
        let t = d.path().join("target");
        put(t.join("CACHEDIR.TAG"));
        put(t.join("debug/a"));
        let r = remove(&t, &AtomicBool::new(true), &AtomicU64::new(0)).unwrap();
        assert_eq!(r.deleted, 0);
        assert_eq!(run(&t).unwrap().deleted, 2);
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        // mklink takes a `/` in a path for a switch.
        let plain = |p: &Path| p.to_string_lossy().replace('/', "\\");
        let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J", &plain(link), &plain(target)]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(link.join("index.js").exists());
    }

    #[cfg(windows)]
    #[test]
    fn links_go_but_their_targets_stay_and_locked_files_are_counted() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tempfile::tempdir().unwrap();
        for f in ["package.json", "package-lock.json"] {
            put(d.path().join(f));
        }
        let linked = put(d.path().join("workspace/lib/index.js"));
        let m = d.path().join("node_modules");
        let locked = put(m.join("a/locked.node"));
        put(m.join("b/index.js"));
        let link = m.join("lib");
        junction(&link, linked.parent().unwrap());
        let hold = fs::OpenOptions::new().read(true).share_mode(1).open(&locked).unwrap();
        let r = run(&m).unwrap();
        assert_eq!((r.deleted, r.in_use), (1, 1));
        assert!(linked.exists() && locked.exists() && fs::symlink_metadata(&link).is_err());
        drop(hold);
        run(&m).unwrap();
        assert!(!m.exists() && linked.exists());

        // The build folder itself being a link is refused.
        junction(&m, linked.parent().unwrap());
        assert!(run(&m).is_err());
        assert!(linked.exists());
    }
}
