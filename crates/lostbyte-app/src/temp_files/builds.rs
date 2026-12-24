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
            Kind::Cargo => "Rust build output. The next build takes longer. Keeps files your programs left next to them, but not files inside Cargo's own folders, like deps or doc.",
            Kind::Node => "Installed packages, with any files you changed or added in them. Your package manager's install command brings the originals back.",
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
    /// Files and folders in use, locked or unreadable, left where they are.
    pub in_use: u64,
    /// Files and folders in a `target`, outside of Cargo's own folders, that Cargo did not make.
    pub kept: u64,
}

/// What of a `target` goes, and in which order.
#[derive(Default)]
struct Split {
    /// Cargo's output, deleted whole.
    output: Vec<PathBuf>,
    /// What proves a folder is Cargo's. Goes last: a stopped or partly blocked run can be repeated.
    markers: Vec<PathBuf>,
    /// The folders those are in, outer before inner. Go when nothing is left in them.
    folders: Vec<PathBuf>,
    kept: u64,
    unreadable: u64,
}

/// Cargo's own files next to a profile's programs, by what follows the name of the program.
const OUTPUT: [&str; 14] = [
    "", ".d", ".exe", ".pdb", ".dll", ".dll.lib", ".dll.exp", ".lib", ".rlib", ".rmeta", ".so", ".dylib", ".a", ".wasm",
];

/// Files Cargo locks while it builds a profile.
const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

impl Split {
    /// Lists `dir` with whether each entry is a real folder.
    fn entries(&mut self, dir: &Path) -> Vec<(PathBuf, String, bool)> {
        let Ok(entries) = fs::read_dir(dir) else {
            self.unreadable += 1;
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries {
            match entry.and_then(|e| Ok((e.path(), e.file_name(), e.metadata()?))) {
                Ok((path, name, m)) => out.push((path, name.to_string_lossy().to_lowercase(), m.is_dir() && !is_link(&m))),
                Err(_) => self.unreadable += 1,
            }
        }
        out
    }

    /// A `target`, or the folder of one platform in it (`x86_64-pc-windows-gnu`).
    fn target(&mut self, dir: &Path) {
        self.folders.push(dir.to_path_buf());
        for (path, name, is_dir) in self.entries(dir) {
            let has = |f: &str| path.join(f).exists();
            match (is_dir, name.as_str()) {
                (false, ".rustc_info.json" | "cachedir.tag") => self.markers.push(path),
                (false, ".rustdoc_fingerprint.json" | ".future-incompat-report.json") => self.output.push(path),
                (true, "doc" | "package" | "tmp" | "cargo-timings") => self.output.push(path),
                (true, "debug" | "release") => self.profile(&path),
                (true, _) if has(".fingerprint") || LOCKS.iter().any(|f| has(f)) => self.profile(&path),
                (true, _) if has("CACHEDIR.TAG") => self.target(&path),
                _ => self.kept += 1,
            }
        }
    }

    /// `debug`, `release` or a custom profile. Programs run from here often leave their settings
    /// and data next to them, so a file goes only when Cargo's `.d` file for it is there.
    fn profile(&mut self, dir: &Path) {
        self.folders.push(dir.to_path_buf());
        let entries = self.entries(dir);
        // Cargo writes `my-app.d` for `my-app.exe`, whose symbols are in `my_app.pdb`.
        let plain = |n: &str| n.replace('-', "_");
        let built: Vec<String> = entries.iter().filter(|e| !e.2).filter_map(|e| e.1.strip_suffix(".d").map(plain)).collect();
        for (path, name, is_dir) in entries {
            let made = || {
                let name = plain(&name);
                built.iter().any(|b| {
                    let rest = name.strip_prefix(b.as_str()).or_else(|| name.strip_prefix(b.strip_prefix("lib")?));
                    rest.is_some_and(|r| OUTPUT.contains(&r))
                })
            };
            match (is_dir, name.as_str()) {
                (true, ".fingerprint") => self.markers.push(path),
                (false, n) if LOCKS.contains(&n) => self.markers.push(path),
                (true, "deps" | "build" | "examples" | "incremental") => self.output.push(path),
                (false, _) if made() => self.output.push(path),
                _ => self.kept += 1,
            }
        }
    }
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
    let mut split = Split::default();
    match kind {
        Kind::Cargo => split.target(path),
        Kind::Node => split.output.push(path.to_path_buf()),
    }
    let count = Count::default();
    count.kept.store(split.kept, Ordering::Relaxed);
    count.in_use.store(split.unreadable, Ordering::Relaxed);
    split.output.par_iter().for_each(|p| remove_entry(p, cancel, freed, &count));
    if !cancel.load(Ordering::Relaxed) && count.in_use.load(Ordering::Relaxed) == 0 {
        split.markers.iter().for_each(|p| remove_entry(p, cancel, freed, &count));
        for folder in split.folders.iter().rev() {
            // Only goes when empty.
            let _ = fs::remove_dir(folder);
        }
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
        let inside: Vec<PathBuf> = entries
            .filter_map(|e| match e {
                Ok(e) => Some(e.path()),
                Err(_) => {
                    blocked();
                    None
                }
            })
            .collect();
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
        let made = ["release/deps/app.exe", "x86_64-pc-windows-gnu/CACHEDIR.TAG", "dist/.fingerprint/a", "doc/index.html"];
        let made = made.map(|f| put(t.join(f)));
        let mine = put(t.join("screenshots/before.png"));
        let r = run(&t).unwrap();
        assert_eq!((r.deleted, r.kept, r.in_use), (5, 1, 0));
        assert!(mine.exists() && made.iter().all(|f| !f.exists()));
        for empty in ["release", "x86_64-pc-windows-gnu", "dist"] {
            assert!(!t.join(empty).exists(), "{empty}");
        }
    }

    /// Runs the Cargo that builds this test, so files that a newer one adds are noticed.
    #[test]
    fn everything_cargo_makes_goes() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("Cargo.toml"), "[package]\nname = \"my-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
        fs::create_dir(d.path().join("src")).unwrap();
        fs::write(d.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let t = d.path().join("target");
        for args in [&["build", "--timings"][..], &["build", "--release"], &["doc"]] {
            let out = std::process::Command::new(env!("CARGO"))
                .args(args)
                .args(["--offline", "--target-dir"])
                .arg(&t)
                .current_dir(d.path())
                .env_remove("CARGO_BUILD_TARGET")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let mine = put(t.join("debug/my-probe.json"));
        let r = run(&t).unwrap();
        assert_eq!((r.kept, r.in_use), (1, 0));
        assert!(mine.exists() && !t.join("release").exists() && !t.join("doc").exists());
        assert_eq!(fs::read_dir(t.join("debug")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&t).unwrap().count(), 1);
    }

    #[test]
    fn keeps_what_programs_left_next_to_them() {
        let d = tempfile::tempdir().unwrap();
        put(d.path().join("Cargo.toml"));
        let t = d.path().join("target");
        put(t.join("CACHEDIR.TAG"));
        for profile in ["debug", "x86_64-pc-windows-msvc/release"] {
            let p = t.join(profile);
            let made = [
                ".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock", ".fingerprint/a", "deps/my_app.exe", "build/x/out", "incremental/x", "examples/demo.exe",
                "my-app.d", "my-app.exe", "my_app.pdb", "my-tool", "my-tool.d", "libcore_part.d", "libcore_part.rlib",
                "plug.d", "plug.dll", "plug.dll.lib",
            ];
            let made = made.map(|f| put(p.join(f)));
            let mine = ["my-app.json", "my-app.exe.config", "saves/one.dat", "ffmpeg.exe", "notes.txt", "my-app-2.exe"];
            let mine = mine.map(|f| put(p.join(f)));
            if profile.starts_with("x86") {
                put(t.join("x86_64-pc-windows-msvc/CACHEDIR.TAG"));
            }
            let r = run(&t).unwrap();
            assert_eq!((r.kept, r.in_use), (if profile == "debug" { 6 } else { 12 }, 0), "{profile}");
            assert!(mine.iter().all(|f| f.exists()) && made.iter().all(|f| !f.exists()), "{profile}");
            put(t.join("CACHEDIR.TAG"));
        }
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
        put(t.join("debug/deps/a"));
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
