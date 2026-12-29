//! Build folders a developer's tools can make again: Cargo's `target` and npm's
//! `node_modules`. Found in the last scan (no disk walk) and deleted for good when ticked on
//! the Free up page.
//!
//! A folder counts only with proof next to it that it can be rebuilt, and never inside
//! installed programs or a program's own data, where a `node_modules` is part of the program.
//! The proof is checked again on disk right before deleting.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lostbyte_core::safe_dir::{Dir, Freed, is_link};
use lostbyte_core::tree::{NodeId, Tree};
use rayon::prelude::*;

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
            Kind::Cargo => "Rust build output",
            Kind::Node => "Installed packages",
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
    /// Bytes that came back: a file with several names (hard links) counts once, when all are gone.
    pub freed: u64,
    /// Files and folders in use, locked or unreadable, left where they are.
    pub in_use: u64,
    /// Files and folders in a `target`, outside of Cargo's own folders, that Cargo did not make.
    pub kept: u64,
}

/// What an open folder holds: the name, the name in lower case, and whether it is a real folder.
type Listed = (Arc<Dir>, Vec<(OsString, String, bool)>);

/// Something to delete: the open folder it is in, and its name there.
type Spot = (Arc<Dir>, OsString);

/// What of a `target` goes, and in which order.
#[derive(Default)]
struct Split {
    /// Cargo's output, deleted whole.
    output: Vec<Spot>,
    /// What proves a folder is Cargo's. Goes last: a stopped or partly blocked run can be repeated.
    markers: Vec<Spot>,
    /// The folders those are in, outer before inner. Go when nothing is left in them.
    folders: Vec<Spot>,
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
    /// Opens the folder at `spot` and lists it with whether each entry is a real folder.
    fn entries(&mut self, spot: Spot) -> Option<Listed> {
        let listed = spot.0.dir(&spot.1).and_then(|dir| Ok((dir.entries()?, dir)));
        self.folders.push(spot);
        let Ok((entries, dir)) = listed else {
            self.unreadable += 1;
            return None;
        };
        let lower = |n: &OsString| n.to_string_lossy().to_lowercase();
        Some((Arc::new(dir), entries.into_iter().map(|e| (lower(&e.name), e)).map(|(low, e)| (e.name, low, e.is_dir)).collect()))
    }

    /// A `target`, or the folder of one platform in it (`x86_64-pc-windows-gnu`).
    fn target(&mut self, spot: Spot) {
        let Some((dir, entries)) = self.entries(spot) else { return };
        for (path, name, is_dir) in entries {
            let inside = if is_dir { dir.dir(&path).ok() } else { None };
            let has = |f: &str| inside.as_ref().is_some_and(|d| d.has(f));
            let path = (Arc::clone(&dir), path);
            match (is_dir, name.as_str()) {
                (false, ".rustc_info.json" | "cachedir.tag") => self.markers.push(path),
                (false, ".rustdoc_fingerprint.json" | ".future-incompat-report.json") => self.output.push(path),
                (true, "doc" | "package" | "tmp" | "cargo-timings") => self.output.push(path),
                (true, "debug" | "release") => self.profile(path),
                (true, _) if has(".fingerprint") || LOCKS.iter().any(|f| has(f)) => self.profile(path),
                (true, _) if has("CACHEDIR.TAG") => self.target(path),
                _ => self.kept += 1,
            }
        }
    }

    /// `debug`, `release` or a custom profile. Programs run from here often leave their settings
    /// and data next to them, so a file goes only when Cargo's `.d` file for it is there.
    fn profile(&mut self, spot: Spot) {
        let Some((dir, entries)) = self.entries(spot) else { return };
        // Cargo writes `my-app.d` for `my-app.exe`, whose symbols are in `my_app.pdb`.
        let plain = |n: &str| n.replace('-', "_");
        let built: Vec<String> = entries.iter().filter(|e| !e.2).filter_map(|e| e.1.strip_suffix(".d").map(plain)).collect();
        for (path, name, is_dir) in entries {
            let path = (Arc::clone(&dir), path);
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
/// are removed themselves, never what they point to, also when a folder is swapped for a link
/// during the run (see [`lostbyte_core::safe_dir`]). `cancel` stops between files.
pub fn remove(path: &Path, cancel: &AtomicBool, freed: &Freed) -> io::Result<Removed> {
    let refuse = |why: &str| Err(io::Error::other(format!("{} {why}; left alone", path.display())));
    let kind = path.file_name().and_then(|n| Kind::of_name(&n.to_string_lossy()));
    let (Some(kind), Some(name), Some(parent)) = (kind, path.file_name(), path.parent()) else {
        return refuse("is not a build folder");
    };
    let parent = match Dir::open_without_links(parent) {
        Ok(dir) => Arc::new(dir),
        Err(e) => return refuse(&format!("could not be opened ({e})")),
    };
    let meta = parent.look(name)?;
    if is_link(&meta) || !meta.is_dir() {
        return refuse("is not a plain folder");
    }
    let dir = parent.dir(name)?;
    if !kind.proven(|n| parent.has_file(n), |n| dir.has_file(n)) {
        return refuse("no longer looks like a build folder");
    }
    drop(dir);
    let mut split = Split::default();
    let spot = (parent, name.to_os_string());
    match kind {
        Kind::Cargo => split.target(spot),
        Kind::Node => split.output.push(spot),
    }
    let count = Count::default();
    count.kept.store(split.kept, Ordering::Relaxed);
    count.in_use.store(split.unreadable, Ordering::Relaxed);
    split.output.par_iter().for_each(|(dir, name)| remove_entry(dir, name, cancel, freed, &count));
    if !cancel.load(Ordering::Relaxed) && count.in_use.load(Ordering::Relaxed) == 0 {
        split.markers.iter().for_each(|(dir, name)| remove_entry(dir, name, cancel, freed, &count));
        // Closes the folders these are in: some drives keep an open folder until then.
        split.output.clear();
        split.markers.clear();
        while let Some((dir, name)) = split.folders.pop() {
            // Only goes when empty.
            let _ = dir.remove_empty(&name);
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

/// Deletes `path` for good: a file, a link itself, or a folder with everything in it. Links are
/// never followed. `cancel` stops between files.
pub fn erase(path: &Path, cancel: &AtomicBool, freed: &Freed) -> io::Result<Removed> {
    let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
        return Err(io::Error::other(format!("{} is not a file or folder", path.display())));
    };
    let parent = Dir::open_without_links(parent)?;
    parent.look(name)?;
    let count = Count::default();
    remove_entry(&parent, name, cancel, freed, &count);
    Ok(count.report())
}

fn remove_entry(dir: &Dir, name: &OsStr, cancel: &AtomicBool, freed: &Freed, count: &Count) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let blocked = || {
        count.in_use.fetch_add(1, Ordering::Relaxed);
    };
    // The entry itself, never what a link points to.
    let Ok(meta) = dir.look(name) else { return blocked() };
    if meta.is_dir() && !is_link(&meta) {
        let Ok((inside, entries)) = dir.dir(name).and_then(|d| Ok((d.entries()?, d))).map(|(e, d)| (d, e)) else {
            return blocked();
        };
        entries.par_iter().for_each(|e| remove_entry(&inside, &e.name, cancel, freed, count));
        drop(inside);
        // Still holds something blocked (already counted) or the run was stopped.
        let _ = dir.remove_empty(name);
        return;
    }
    let Ok(item) = dir.item(name) else { return blocked() };
    if is_link(&item.meta) {
        if item.delete().is_err() {
            blocked();
        }
        return;
    }
    // Swapped for a folder just now.
    if item.meta.is_dir() {
        return blocked();
    }
    match freed.delete(item) {
        Ok(bytes) => {
            count.deleted.fetch_add(1, Ordering::Relaxed);
            count.freed.fetch_add(bytes, Ordering::Relaxed);
        }
        Err(_) => blocked(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    /// A proof by trying everything: all ways to put these folders into each other, up to five deep,
    /// each with everything that would make a build folder of it.
    #[cfg(windows)]
    #[test]
    fn no_build_folder_is_ever_part_of_windows_or_a_program() {
        use lostbyte_core::classify::{Label, Places, Rules, path_label_with};
        const NAMES: [&str; 8] = ["Windows", "Program Files", "AppData", "Users", ".cargo", "code", "target", "node_modules"];
        const PROOF: [&str; 5] = ["Cargo.toml", "package.json", "yarn.lock", "CACHEDIR.TAG", "a.bin"];
        let rules = Rules::compile(lostbyte_core::classify::rules::BUILT_IN, &Places::standard('C')).0;
        let (mut ways, mut found) = (0, 0);
        for depth in 1..=5u32 {
            for mut way in 0..NAMES.len().pow(depth) {
                let mut files: Vec<String> = PROOF.iter().map(|f| (*f).to_string()).collect();
                let mut at = String::new();
                for _ in 0..depth {
                    at = format!("{at}{}/", NAMES[way % NAMES.len()]);
                    way /= NAMES.len();
                    files.extend(PROOF.iter().map(|f| format!("{at}{f}")));
                }
                let files: Vec<&str> = files.iter().map(String::as_str).collect();
                let all = find(&tree(r"C:\", &files));
                for f in &all {
                    assert!(!in_off_limits(&f.path), "{}", f.path.display());
                    let label = path_label_with(&rules, &f.path);
                    assert!(!matches!(label, Label::Windows | Label::Program), "{} is {label:?}", f.path.display());
                    assert!(all.iter().all(|o| o == f || !f.path.starts_with(&o.path)), "one inside another");
                }
                ways += 1;
                found += all.len();
            }
        }
        assert!(ways == 37_448 && found > 5000, "{ways} {found}");
    }

    fn put(p: PathBuf) -> PathBuf {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![1u8; 100]).unwrap();
        p
    }

    /// Without links or short names on the way, which the system's temp folder can have.
    fn tempdir() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = fs::canonicalize(d.path()).unwrap();
        // mklink does not take the prefix Windows adds.
        let p = PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\"));
        (d, p)
    }

    fn run(p: &Path) -> io::Result<Removed> {
        remove(p, &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0)))
    }

    /// Cargo gives a finished program two names: one in `deps`, one next to it.
    #[test]
    fn hard_links_are_counted_once() {
        let (_d, d) = tempdir();
        put(d.join("Cargo.toml"));
        let t = d.join("target");
        put(t.join("CACHEDIR.TAG"));
        put(t.join("debug/app.d"));
        let dep = put(t.join("debug/deps/app-1a2b.exe"));
        fs::hard_link(&dep, t.join("debug/app.exe")).unwrap();
        // Also in a folder that stays, so deleting it here frees nothing.
        let lib = put(d.join("store/lib.rlib"));
        fs::hard_link(&lib, t.join("debug/deps/lib.rlib")).unwrap();
        let total = AtomicU64::new(0);
        let r = remove(&t, &AtomicBool::new(false), &Freed::new(&total)).unwrap();
        assert_eq!(r, Removed { deleted: 5, freed: 300, in_use: 0, kept: 0 });
        assert_eq!(total.load(Ordering::Relaxed), 300);
        assert!(!t.exists() && lib.exists());
    }

    #[test]
    fn a_build_folder_reached_through_a_link_is_refused() {
        let (_d, d) = tempdir();
        put(d.join("real/Cargo.toml"));
        let tag = put(d.join("real/target/CACHEDIR.TAG"));
        #[cfg(windows)]
        junction(&d.join("link"), &d.join("real"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        assert!(run(&d.join("link/target")).is_err());
        assert!(tag.exists());
        assert_eq!(run(&d.join("real/target")).unwrap().deleted, 1);
    }

    /// A program running from the build folder stays, and is counted as in use.
    #[cfg(windows)]
    #[test]
    fn a_running_program_stays() {
        let (_d, d) = tempdir();
        put(d.join("Cargo.toml"));
        let t = d.join("target");
        put(t.join("CACHEDIR.TAG"));
        let exe = t.join("debug/deps/wait.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(Path::new(&std::env::var("SystemRoot").unwrap()).join("System32/cmd.exe"), &exe).unwrap();
        let mut child = std::process::Command::new(&exe).args(["/K"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        let r = run(&t);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(r.unwrap().in_use, 1);
        assert!(exe.exists());
    }

    #[test]
    fn keeps_folders_cargo_did_not_make() {
        let (_d, d) = tempdir();
        put(d.join("Cargo.toml"));
        let t = d.join("target");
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
        let (_d, d) = tempdir();
        fs::write(d.join("Cargo.toml"), "[package]\nname = \"my-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
        fs::create_dir(d.join("src")).unwrap();
        fs::write(d.join("src/main.rs"), "fn main() {}\n").unwrap();
        let t = d.join("target");
        for args in [&["build", "--timings"][..], &["build", "--release"], &["doc"]] {
            let out = std::process::Command::new(env!("CARGO"))
                .args(args)
                .args(["--offline", "--target-dir"])
                .arg(&t)
                .current_dir(&d)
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
        let (_d, d) = tempdir();
        put(d.join("Cargo.toml"));
        let t = d.join("target");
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
        let (_d, d) = tempdir();
        let src = put(d.join("src/main.rs"));
        put(d.join("Cargo.toml"));
        let t = d.join("target");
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
        let (_d, d) = tempdir();
        let photo = put(d.join("target/photo.raw"));
        assert!(run(&d.join("target")).is_err());
        put(d.join("Cargo.toml"));
        assert!(run(&d.join("target")).is_err());
        let lib = put(d.join("node_modules/x/index.js"));
        put(d.join("package.json"));
        assert!(run(&d.join("node_modules")).is_err());
        assert!(run(&d.join("node_modules/x")).is_err());
        assert!(photo.exists() && lib.exists());
        put(d.join("pnpm-lock.yaml"));
        assert_eq!(run(&d.join("node_modules")).unwrap().deleted, 1);
        assert!(!d.join("node_modules").exists());
    }

    #[test]
    fn a_stopped_run_can_be_repeated() {
        let (_d, d) = tempdir();
        put(d.join("Cargo.toml"));
        let t = d.join("target");
        put(t.join("CACHEDIR.TAG"));
        put(t.join("debug/deps/a"));
        let r = remove(&t, &AtomicBool::new(true), &Freed::new(&AtomicU64::new(0))).unwrap();
        assert_eq!(r.deleted, 0);
        assert_eq!(run(&t).unwrap().deleted, 2);
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        // mklink takes a `/` in a path for a switch.
        let plain = |p: &Path| p.to_string_lossy().replace('/', "\\");
        let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J", &plain(link), &plain(target)]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(link.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn links_go_but_their_targets_stay_and_locked_files_are_counted() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_d, d) = tempdir();
        for f in ["package.json", "package-lock.json"] {
            put(d.join(f));
        }
        let linked = put(d.join("workspace/lib/index.js"));
        let m = d.join("node_modules");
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
