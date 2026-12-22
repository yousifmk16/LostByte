//! Shared tools (Python, Java, Node.js, .NET): finding their folders in a scanned tree by their
//! own files, and, only when asked, what would break if one were deleted.

use std::path::{Path, PathBuf};

use rayon::prelude::*;

use super::{Labels, OwnerKind};
use crate::tree::{NodeId, Tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Runtime {
    Python,
    Java,
    Node,
    DotNet,
}

impl Runtime {
    pub fn name(self) -> &'static str {
        match self {
            Runtime::Python => "Python",
            Runtime::Java => "Java",
            Runtime::Node => "Node.js",
            Runtime::DotNet => ".NET",
        }
    }

    /// "Python (Python311)", or just "Node.js" when the folder is called after it.
    pub fn display_name(self, folder: &str) -> String {
        let base = self.name();
        let squash = |s: &str| s.to_lowercase().replace(['.', ' ', '-', '_'], "");
        if squash(folder) == squash(base) || (self == Runtime::Node && folder.eq_ignore_ascii_case("nodejs")) {
            base.to_string()
        } else {
            format!("{base} ({folder})")
        }
    }
}

/// GPU and game shader-cache folder names (their notes warn about a first-launch stutter).
pub fn is_shader_cache_name(name: &str) -> bool {
    const NAMES: &[&str] =
        &["dxcache", "glcache", "nv_cache", "dxccache", "vkcache", "d3dscache", "shadercache", "grshadercache"];
    NAMES.iter().any(|n| name.eq_ignore_ascii_case(n))
}

fn child_named(tree: &Tree, dir: NodeId, name: &str, want_dir: bool) -> Option<NodeId> {
    tree.children(dir)
        .find(|&c| tree.node(c).is_dir == want_dir && tree.name(c).eq_ignore_ascii_case(name))
}

/// Folders that hold a shared tool, found by its program file and the folders next to it:
/// `python.exe` beside `Lib`, `bin\java.exe` beside `lib`, `node.exe` beside `node_modules`,
/// `dotnet.exe` beside `shared`. Virtual environments (`Scripts\python.exe`) are not tools.
pub fn find(tree: &Tree) -> Vec<(NodeId, Runtime)> {
    if tree.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(NodeId, Runtime)> = (0..tree.len() as u32)
        .into_par_iter()
        .filter_map(|id| {
            let n = tree.node(id);
            tree.with_name(id, |name| {
                if n.is_dir || name.len() > 10 {
                    return None;
                }
                let parent = super::parent(tree, id)?;
                if name.eq_ignore_ascii_case("python.exe") {
                    child_named(tree, parent, "Lib", true)?;
                    return Some((parent, Runtime::Python));
                }
                if name.eq_ignore_ascii_case("java.exe") && tree.name(parent).eq_ignore_ascii_case("bin") {
                    let home = super::parent(tree, parent)?;
                    child_named(tree, home, "lib", true)?;
                    return Some((home, Runtime::Java));
                }
                if name.eq_ignore_ascii_case("node.exe") {
                    child_named(tree, parent, "node_modules", true)?;
                    return Some((parent, Runtime::Node));
                }
                if name.eq_ignore_ascii_case("dotnet.exe") {
                    child_named(tree, parent, "shared", true)?;
                    return Some((parent, Runtime::DotNet));
                }
                None
            })
        })
        .collect();
    out.sort_unstable_by_key(|&(id, _)| id);
    out.dedup_by_key(|&mut (id, _)| id);
    out
}

/// What the system around a tool looks like, so the check can be tested without a real PC.
pub struct Probe<'a> {
    /// The `PATH` environment variable.
    pub path_var: String,
    pub java_home: Option<String>,
    /// Folders Windows has Python registered at (the `py` launcher and `.py` files use these).
    pub registered_python: Vec<PathBuf>,
    /// Folder of globally installed npm tools (`%APPDATA%\npm`).
    pub npm_global: Option<PathBuf>,
    /// Reads a small text file.
    pub read: &'a dyn Fn(&Path) -> Option<String>,
    /// Lists file names in a folder.
    pub list: &'a dyn Fn(&Path) -> Vec<String>,
}

impl Probe<'_> {
    /// The real environment, registry and files of this PC.
    pub fn this_pc<R: FnOnce(&Probe) -> T, T>(f: R) -> T {
        let read = |p: &Path| -> Option<String> {
            let meta = std::fs::metadata(p).ok()?;
            if meta.len() > 64 * 1024 {
                return None;
            }
            std::fs::read_to_string(p).ok()
        };
        let list = |p: &Path| -> Vec<String> {
            std::fs::read_dir(p)
                .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
                .unwrap_or_default()
        };
        let probe = Probe {
            path_var: std::env::var("PATH").unwrap_or_default(),
            java_home: std::env::var("JAVA_HOME").ok(),
            registered_python: super::installed::registered_python(),
            npm_global: std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("npm")),
            read: &read,
            list: &list,
        };
        f(&probe)
    }
}

/// What deleting a shared tool would break.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Breaks {
    pub tool: String,
    /// One line per thing that uses it, most important first.
    pub items: Vec<String>,
    /// A general warning when exact users cannot be listed.
    pub note: Option<String>,
}

/// Most things listed by name; the rest are counted.
const SHOW: usize = 6;

fn same_or_inside(path: &str, root: &str) -> bool {
    let norm = |s: &str| s.trim().trim_matches('"').trim().trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    let (p, r) = (norm(path), norm(root));
    !r.is_empty() && (p == r || p.starts_with(&format!("{r}\\")))
}

fn on_path(path_var: &str, root: &str) -> bool {
    path_var.split(';').any(|p| same_or_inside(p, root))
}

/// Files called `name` in `tree` (any case), as node ids.
fn files_named(tree: &Tree, name: &str) -> Vec<NodeId> {
    (0..tree.len() as u32)
        .into_par_iter()
        .filter(|&id| {
            let n = tree.node(id);
            !n.is_dir && tree.with_name(id, |nname| nname.len() == name.len() && nname.eq_ignore_ascii_case(name))
        })
        .collect()
}

fn list_some(out: &mut Vec<String>, what: &str, mut names: Vec<String>) {
    if names.is_empty() {
        return;
    }
    names.sort();
    let n = names.len();
    let shown: Vec<String> = names.into_iter().take(SHOW).collect();
    let more = if n > SHOW { format!(" and {} more", n - SHOW) } else { String::new() };
    out.push(format!("{what}: {}{more}", shown.join(", ")));
}

/// Works out what uses the shared tool that owns `id`. `None` when `id` is not in one.
/// Copies of a tool that live inside a program's own folder are that program's, not shared,
/// so they are never labelled as a shared tool and never reach this check.
pub fn what_breaks(tree: &Tree, labels: &Labels, id: NodeId, probe: &Probe) -> Option<Breaks> {
    let (root, owner) = labels.owner(tree, id)?;
    let OwnerKind::Runtime(rt) = owner.kind else { return None };
    let root_path = tree.path(root);
    let mut b = Breaks { tool: owner.name.clone(), ..Breaks::default() };
    let inside_root = |nid: NodeId| nid == root || tree.ancestors(nid).any(|a| a == root);
    match rt {
        Runtime::Python => {
            let mut envs = Vec::new();
            for cfg in files_named(tree, "pyvenv.cfg").into_iter().take(500) {
                if inside_root(cfg) {
                    continue;
                }
                let Some(text) = (probe.read)(&tree.path_buf(cfg)) else { continue };
                let home = text.lines().find_map(|l| {
                    let (k, v) = l.split_once('=')?;
                    k.trim().eq_ignore_ascii_case("home").then(|| v.trim().to_string())
                });
                if home.is_some_and(|h| same_or_inside(&h, &root_path))
                    && let Some(p) = super::parent(tree, cfg)
                {
                    envs.push(tree.path(p));
                }
            }
            list_some(&mut b.items, "Project environments that run on it", envs);
            if probe.registered_python.iter().any(|p| same_or_inside(&p.display().to_string(), &root_path)) {
                b.items.push("Windows has it registered: the py launcher and double-clicked .py files use it".into());
            }
            let scripts = Path::new(&root_path).join("Scripts");
            let tools: Vec<String> = (probe.list)(&scripts)
                .into_iter()
                .filter(|f| f.to_lowercase().ends_with(".exe"))
                .map(|f| f[..f.len() - 4].to_string())
                .filter(|f| !f.to_lowercase().starts_with("pip"))
                .collect();
            list_some(&mut b.items, "Tools installed into it", tools);
        }
        Runtime::Java => {
            if probe.java_home.as_deref().is_some_and(|h| same_or_inside(h, &root_path)) {
                b.items.push("JAVA_HOME points to it, so build tools and Java programs look for it there".into());
            }
            let jars: Vec<NodeId> = (0..tree.len() as u32)
                .into_par_iter()
                .filter(|&n| {
                    let node = tree.node(n);
                    !node.is_dir && !tree.is_orphan(n) && tree.with_name(n, |nname| nname.len() >= 4 && nname.as_bytes()[nname.len() - 4..].eq_ignore_ascii_case(b".jar"))
                })
                .collect();
            let outside = jars.into_iter().filter(|&j| !inside_root(j)).count();
            if outside > 0 {
                b.items.push(format!("{} .jar programs elsewhere on this drive need a Java to run", crate::format::count(outside as u64)));
            }
        }
        Runtime::Node => {
            let mut projects = Vec::new();
            for pkg in files_named(tree, "package.json") {
                if inside_root(pkg) {
                    continue;
                }
                let Some(dir) = super::parent(tree, pkg) else { continue };
                let in_modules = std::iter::once(dir).chain(tree.ancestors(dir)).any(|a| tree.name(a).eq_ignore_ascii_case("node_modules"));
                if !in_modules && child_named(tree, dir, "node_modules", true).is_some() {
                    projects.push(tree.path(dir));
                }
            }
            list_some(&mut b.items, "Projects that use Node.js", projects);
            if let Some(g) = &probe.npm_global {
                let tools: Vec<String> = (probe.list)(g)
                    .into_iter()
                    .filter(|f| f.to_lowercase().ends_with(".cmd"))
                    .map(|f| f[..f.len() - 4].to_string())
                    .collect();
                list_some(&mut b.items, "Tools installed with npm", tools);
            }
        }
        Runtime::DotNet => {
            b.note = Some("Many programs built with .NET need it to start. Remove .NET versions from Settings > Apps instead.".into());
        }
    }
    if on_path(&probe.path_var, &root_path) {
        b.items.push(format!("It is on PATH, so typing {} in a terminal runs this one", command_of(rt)));
    }
    if b.items.is_empty() && b.note.is_none() {
        b.note = Some(format!("LostByte found nothing on this drive that uses this {}, but programs on other drives might.", rt.name()));
    }
    Some(b)
}

fn command_of(rt: Runtime) -> &'static str {
    match rt {
        Runtime::Python => "python",
        Runtime::Java => "java",
        Runtime::Node => "node",
        Runtime::DotNet => "dotnet",
    }
}
