//! Deep scan: what each file and folder is, who needs it, and what deleting it does.
//!
//! One labelling pass over a scanned [`Tree`], folders only (files take their folder's label):
//! location rules from `rules.txt`, folder-name rules for caches, installed programs and game
//! libraries read from Windows and the launchers ([`installed`]), and shared tools found by
//! their own files ([`runtimes`]). The same labels drive Analyze, the delete warnings and the
//! places Temporary files and Shrink leave alone. What a shared tool's removal would break is worked
//! out only when asked ([`runtimes::what_breaks`]).

pub mod installed;
pub mod needed;
pub mod rules;
pub mod runtimes;
pub mod store;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};

use rayon::prelude::*;

use crate::tree::{NO_PARENT, NodeId, Tree};
pub use installed::Installed;
pub use needed::Needed;
pub use rules::{Places, Rules};
pub use runtimes::Runtime;

/// Marks "no owner".
pub const NO_OWNER: u32 = u32::MAX;

/// What a file or folder is, in the words the user sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
#[repr(u8)]
pub enum Label {
    #[default]
    Unknown = 0,
    Windows = 1,
    /// A shared tool other programs use (Python, Java, Node.js, .NET).
    Runtime = 2,
    /// An installed program or game, or program data.
    Program = 3,
    Cache = 4,
    Personal = 5,
}

impl Label {
    pub const ALL: [Label; 6] =
        [Label::Unknown, Label::Windows, Label::Runtime, Label::Program, Label::Cache, Label::Personal];

    pub fn from_u8(v: u8) -> Label {
        Label::ALL.get(v as usize).copied().unwrap_or_default()
    }

    pub(crate) fn from_word(w: &str) -> Option<Label> {
        Some(match w.to_ascii_lowercase().as_str() {
            "windows" => Label::Windows,
            "runtime" => Label::Runtime,
            "program" => Label::Program,
            "cache" => Label::Cache,
            "personal" => Label::Personal,
            "unknown" => Label::Unknown,
            _ => return None,
        })
    }

    /// The short tag shown next to an item; empty for [`Label::Unknown`].
    pub fn tag(self) -> &'static str {
        match self {
            Label::Unknown => "",
            Label::Windows => "Windows",
            Label::Runtime => "Shared tool",
            Label::Program => "Program",
            Label::Cache => "Cache",
            Label::Personal => "Your files",
        }
    }
}

/// What kind of thing owns a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    Program,
    Game,
    Runtime(Runtime),
}

/// A named program, game or shared tool that owns a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub name: String,
    pub kind: OwnerKind,
    pub publisher: String,
    /// The command (or `steam://` link) that uninstalls it, when Windows or the launcher knows one.
    pub uninstall: Option<String>,
    /// Where it was found: "Windows", "Steam", "Epic Games", or "files" for a shared tool found on disk.
    pub source: String,
}

impl Owner {
    pub fn label(&self) -> Label {
        match self.kind {
            OwnerKind::Runtime(_) => Label::Runtime,
            OwnerKind::Program | OwnerKind::Game => Label::Program,
        }
    }
}

/// The labels of one scanned tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Labels {
    /// One [`Label`] (as `u8`) per folder (indexed by `tree.dir_index(id)`).
    labels: Vec<u8>,
    /// Files whose label differs from their parent folder (e.g. `C:\pagefile.sys`, `C:\$MFT`).
    file_labels: HashMap<NodeId, u8>,
    /// The folders where an owner starts; everything below belongs to it until another one starts.
    anchors: HashMap<NodeId, u32>,
    pub owners: Vec<Owner>,
}

/// Everything known about one item, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub label: Label,
    /// One short line, e.g. "Part of Windows".
    pub title: String,
    /// One or two sentences on what deleting it does.
    pub detail: String,
    pub owner: Option<Owner>,
    /// The folder where the owner starts (for "what breaks" and Uninstall).
    pub owner_root: Option<NodeId>,
    /// A Windows setting that gets the space back properly, e.g. the page file's.
    pub settings: Option<Fix>,
}

/// A Windows settings page that frees space the right way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    /// Performance Options, where the page file's size is set.
    PageFile,
    /// Settings > System > Storage, where Windows removes its own leftovers.
    Storage,
}

/// What the labelling pass needs to know about this PC.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub places: Places,
    pub installed: Vec<Installed>,
}

impl Context {
    /// This PC: its folders from the environment and its installed programs from the registry
    /// and the game launchers (empty off Windows).
    pub fn this_pc() -> Context {
        Context { places: Places::this_pc(), installed: installed::read_installed() }
    }
}

/// Labels every node of `tree`.
pub fn label_tree(tree: &Tree, ctx: &Context) -> Labels {
    let mut out = Labels {
        labels: vec![0; tree.dir_count()],
        file_labels: HashMap::new(),
        anchors: HashMap::new(),
        owners: Vec::new(),
    };
    if tree.is_empty() {
        return out;
    }
    let (mut rules, _) = Rules::compile(rules::BUILT_IN, &ctx.places);
    for app in &ctx.installed {
        let idx = out.owners.len() as u32;
        out.owners.push(Owner {
            name: app.name.clone(),
            kind: if app.game { OwnerKind::Game } else { OwnerKind::Program },
            publisher: app.publisher.clone(),
            uninstall: app.uninstall.clone(),
            source: app.source.to_string(),
        });
        rules.add_path(&app.location.display().to_string(), Label::Program, idx);
    }
    let mut found: HashMap<NodeId, u32> = HashMap::new();
    for (dir, rt) in runtimes::find(tree) {
        let idx = out.owners.len() as u32;
        out.owners.push(Owner {
            name: rt.display_name(&tree.name(dir)),
            kind: OwnerKind::Runtime(rt),
            publisher: String::new(),
            uninstall: None,
            source: "files".into(),
        });
        found.insert(dir, idx);
    }
    Pass { tree, rules: &rules, found: &found, owners: &out.owners }
        .run(&mut out.labels, &mut out.file_labels, &mut out.anchors);
    out.shrink_to_fit();
    out
}

fn push_lower(dst: &mut String, s: &str) {
    dst.clear();
    if s.is_ascii() {
        dst.extend(s.bytes().map(|b| b.to_ascii_lowercase() as char));
    } else {
        for c in s.chars() {
            for lc in c.to_lowercase() {
                dst.push(lc);
            }
        }
    }
}

struct Pass<'a> {
    tree: &'a Tree,
    rules: &'a Rules,
    found: &'a HashMap<NodeId, u32>,
    owners: &'a [Owner],
}

struct Frame {
    id: NodeId,
    label: Label,
    owner: u32,
    at: Vec<u32>,
    drive_root: bool,
}

/// What one part of a level gave: the folders to go into, file labels and anchors.
#[derive(Default)]
struct Found {
    next: Vec<Frame>,
    files: Vec<(NodeId, u8)>,
    anchors: Vec<(NodeId, u32)>,
}

fn as_atomic(labels: &mut [u8]) -> &[AtomicU8] {
    // SAFETY: an AtomicU8 has the layout of a u8, and the exclusive borrow lasts as long.
    unsafe { &*(std::ptr::from_mut(labels) as *const [AtomicU8]) }
}

impl Pass<'_> {
    fn run(&self, labels: &mut [u8], file_labels: &mut HashMap<NodeId, u8>, anchors: &mut HashMap<NodeId, u32>) {
        let tree = self.tree;
        let root = tree.root();
        let mut stack: Vec<Frame> = Vec::new();
        if tree.virtual_root {
            if let Some(di) = tree.dir_index(root) {
                labels[di] = Label::Unknown as u8;
            }
            for c in tree.children(root) {
                self.start(c, &mut stack, labels, anchors);
            }
        } else {
            self.start(root, &mut stack, labels, anchors);
        }
        // Level by level: folders of one level do not need each other, and their items lie side by
        // side in the tree, so each name block is unpacked only a few times.
        let cells = as_atomic(labels);
        while !stack.is_empty() {
            let done: Vec<Found> = stack.par_chunks(128).map(|frames| self.level(frames, cells)).collect();
            stack = Vec::new();
            for d in done {
                stack.extend(d.next);
                file_labels.extend(d.files);
                anchors.extend(d.anchors);
            }
        }
    }

    /// Labels what lies directly in `frames`.
    fn level(&self, frames: &[Frame], labels: &[AtomicU8]) -> Found {
        let tree = self.tree;
        let mut found = Found::default();
        let mut lower = String::new();
        let mut next = Vec::new();
        for f in frames {
            let live = self.rules.live(&f.at);
            for c in tree.children(f.id) {
                let node = tree.node(c);
                if !node.is_dir {
                    let mut label = f.label;
                    if live {
                        tree.with_name(c, |name| {
                            push_lower(&mut lower, name);
                            self.rules.step(&f.at, &lower, &mut next);
                            if let Some(h) = self.rules.hit(&next) {
                                label = h.label;
                            }
                        });
                    }
                    if f.drive_root && tree.with_name(c, |name| name.starts_with('$')) {
                        label = Label::Windows;
                    }
                    if label != f.label {
                        found.files.push((c, label as u8));
                    }
                    continue;
                }
                tree.with_name(c, |name| push_lower(&mut lower, name));
                let at = if live {
                    self.rules.step(&f.at, &lower, &mut next);
                    std::mem::take(&mut next)
                } else {
                    Vec::new()
                };
                let (mut label, mut owner) = (f.label, f.owner);
                if let Some(l) = self.rules.name_rule(&lower) {
                    label = l;
                }
                if let Some(h) = self.rules.hit(&at) {
                    label = h.label;
                    if h.owner != NO_OWNER {
                        owner = h.owner;
                        found.anchors.push((c, h.owner));
                    }
                }
                if let Some(&o) = self.found.get(&c)
                    && !self.private_copy(c, f.label, f.owner)
                {
                    label = Label::Runtime;
                    owner = o;
                    found.anchors.push((c, o));
                }
                if let Some(di) = tree.dir_index(c) {
                    labels[di].store(label as u8, Ordering::Relaxed);
                }
                found.next.push(Frame { id: c, label, owner, at, drive_root: false });
            }
        }
        found
    }

    /// Whether a tool found at `dir` is a program's own copy rather than a shared one: it lies
    /// in a named program's folder, or somewhere in program data that is not an install
    /// place (`Program Files`, `AppData\Local\Programs`, a drive's top) one or two levels up.
    fn private_copy(&self, dir: NodeId, label: Label, owner: u32) -> bool {
        if owner != NO_OWNER {
            return !matches!(self.owners[owner as usize].kind, OwnerKind::Runtime(_));
        }
        if label != Label::Program {
            return false;
        }
        let tree = self.tree;
        let install_place = |a: NodeId| {
            let n = tree.name(a);
            let is_top = tree.node(a).parent == NO_PARENT || (tree.virtual_root && tree.node(a).parent == tree.root());
            ["program files", "program files (x86)", "programs"].iter().any(|c| n.eq_ignore_ascii_case(c))
                || (is_top && n.ends_with(['\\', '/', ':']))
        };
        !tree.ancestors(dir).take(2).any(install_place)
    }

    /// Labels a top node (the scanned path itself) from the rules along its whole path.
    fn start(&self, id: NodeId, stack: &mut Vec<Frame>, labels: &mut [u8], anchors: &mut HashMap<NodeId, u32>) {
        let comps = rules::components(&self.tree.name(id));
        let mut at = vec![self.rules.root()];
        let mut next = Vec::new();
        let (mut label, mut owner) = (Label::Unknown, NO_OWNER);
        for c in &comps {
            if let Some(l) = self.rules.name_rule(c) {
                label = l;
            }
            self.rules.step(&at, c, &mut next);
            std::mem::swap(&mut at, &mut next);
            if let Some(h) = self.rules.hit(&at) {
                label = h.label;
                if h.owner != NO_OWNER {
                    owner = h.owner;
                }
            }
        }
        if owner != NO_OWNER {
            anchors.insert(id, owner);
        }
        if let Some(&o) = self.found.get(&id) {
            label = Label::Runtime;
            owner = o;
            anchors.insert(id, o);
        }
        if let Some(di) = self.tree.dir_index(id) {
            labels[di] = label as u8;
        }
        let drive_root = comps.len() == 1 && comps[0].ends_with(':');
        if self.tree.node(id).is_dir {
            stack.push(Frame { id, label, owner, at, drive_root });
        }
    }
}

impl Labels {
    /// Whether these labels were made for a tree of this folder count (a stale set must not be used).
    pub fn fits(&self, tree: &Tree) -> bool {
        self.labels.len() == tree.dir_count()
    }

    /// Label of node `id` (folders look up `dir_index`; files check overrides then parent folder).
    pub fn label(&self, tree: &Tree, id: NodeId) -> Label {
        if let Some(di) = tree.dir_index(id) {
            return self.labels.get(di).map_or(Label::Unknown, |&v| Label::from_u8(v));
        }
        if let Some(&v) = self.file_labels.get(&id) {
            return Label::from_u8(v);
        }
        let p = tree.node(id).parent;
        if p == NO_PARENT {
            return Label::Unknown;
        }
        tree.dir_index(p)
            .and_then(|di| self.labels.get(di))
            .map_or(Label::Unknown, |&v| Label::from_u8(v))
    }

    /// The raw per-folder labels (for saving).
    pub fn raw(&self) -> &[u8] {
        &self.labels
    }

    /// Shrinks internal buffers after construction.
    pub fn shrink_to_fit(&mut self) {
        self.labels.shrink_to_fit();
        self.file_labels.shrink_to_fit();
        self.anchors.shrink_to_fit();
        self.owners.shrink_to_fit();
    }

    /// File-level label overrides (for saving).
    pub fn file_labels(&self) -> &HashMap<NodeId, u8> {
        &self.file_labels
    }

    pub fn anchors(&self) -> &HashMap<NodeId, u32> {
        &self.anchors
    }

    pub(crate) fn from_parts(
        labels: Vec<u8>,
        file_labels: HashMap<NodeId, u8>,
        anchors: HashMap<NodeId, u32>,
        owners: Vec<Owner>,
    ) -> Labels {
        Labels { labels, file_labels, anchors, owners }
    }

    /// The nearest folder at or above `id` where an owner starts, and that owner.
    pub fn owner(&self, tree: &Tree, id: NodeId) -> Option<(NodeId, &Owner)> {
        if self.anchors.is_empty() || id as usize >= tree.len() {
            return None;
        }
        std::iter::once(id)
            .chain(tree.ancestors(id))
            .find_map(|a| self.anchors.get(&a).map(|&o| (a, &self.owners[o as usize])))
    }

    /// How much of each label the tree holds: bytes per label of the topmost labelled nodes
    /// (a folder's size counts once, under its own label, unless a child is labelled differently).
    pub fn totals(&self, tree: &Tree) -> [u64; 6] {
        let mut out = [0u64; 6];
        if tree.is_empty() || !self.fits(tree) {
            return out;
        }
        let per: Vec<[u64; 6]> = (0..tree.len() as u32)
            .into_par_iter()
            .fold(
                || [0u64; 6],
                |mut acc, id| {
                    let n = tree.node(id);
                    if !n.is_dir && !tree.is_orphan(id) {
                        acc[self.label(tree, id) as usize] += n.size;
                    }
                    acc
                },
            )
            .collect();
        for p in per {
            for i in 0..6 {
                out[i] += p[i];
            }
        }
        out
    }

    /// What `id` is and what deleting it does, in plain words.
    pub fn describe(&self, tree: &Tree, id: NodeId) -> Info {
        let label = self.label(tree, id);
        let owner = self.owner(tree, id).filter(|(_, o)| o.label() == label || label == Label::Program);
        let name = tree.name(id).to_lowercase();
        let mut settings = None;
        let (title, detail) = match label {
            Label::Windows => match name.as_str() {
                "pagefile.sys" | "swapfile.sys" => {
                    settings = Some(Fix::PageFile);
                    (
                        "Windows' page file".to_string(),
                        "Extra memory Windows keeps on disk. Windows makes it again at startup, so deleting it frees nothing for long. You can make it smaller in Performance Options > Advanced > Virtual memory.".to_string(),
                    )
                }
                "hiberfil.sys" => (
                    "Windows' hibernation file".to_string(),
                    "Holds your open apps while the PC hibernates or starts fast. To get this space back, turn hibernation off: run powercfg /h off in an administrator terminal.".to_string(),
                ),
                "windows.old" | "$windows.~bt" | "$windows.~ws" => {
                    settings = Some(Fix::Storage);
                    (
                        "Your previous Windows".to_string(),
                        "A copy of the Windows you had before an upgrade. Windows removes it safely in Settings > System > Storage > Temporary files.".to_string(),
                    )
                }
                _ => (
                    "Part of Windows".to_string(),
                    "Windows needs this. Deleting it can stop Windows or its apps from working, or from starting at all.".to_string(),
                ),
            },
            Label::Runtime => {
                let what = owner.map_or("This tool".to_string(), |(_, o)| o.name.clone());
                (
                    format!("{what}: a shared tool"),
                    format!("{what} is a tool other programs and projects use. Deleting it can break them; LostByte checks what uses it before you delete."),
                )
            }
            Label::Program => match owner {
                Some((_, o)) => {
                    let kind = if o.kind == OwnerKind::Game { "game" } else { "program" };
                    let how = if o.uninstall.is_some() {
                        " Use Uninstall instead of deleting, so Windows forgets it cleanly."
                    } else {
                        ""
                    };
                    (
                        format!("Part of {}", o.name),
                        format!("This {kind} keeps its files here. Deleting it removes only {}.{how}", o.name),
                    )
                }
                None => (
                    "Program files and settings".to_string(),
                    "Installed programs and the data they keep. Deleting files here can break a program; uninstall the program instead.".to_string(),
                ),
            },
            Label::Cache => {
                let gpu = tree.ancestors(id).chain(std::iter::once(id)).any(|a| runtimes::is_shader_cache_name(&tree.name(a)));
                (
                    "Just a cache".to_string(),
                    if gpu {
                        "Safe to delete; it rebuilds itself. Games may stutter on first launch while it does.".to_string()
                    } else {
                        "Safe to delete; it rebuilds itself. Files in use are skipped.".to_string()
                    },
                )
            }
            Label::Personal => (
                "Your files".to_string(),
                "Your own files. Only you know if you still need them.".to_string(),
            ),
            Label::Unknown => (
                "Not recognised".to_string(),
                "LostByte does not know what this is, so it makes no promise either way.".to_string(),
            ),
        };
        Info {
            label,
            title,
            detail,
            owner_root: owner.map(|(r, _)| r),
            owner: owner.map(|(_, o)| o.clone()),
            settings,
        }
    }
}

/// The text of a file on this PC, unless it is bigger than `max` bytes.
fn read_up_to(path: &std::path::Path, max: u64) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > max {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Names of everything directly in a folder on this PC; empty when it cannot be read.
fn file_names(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

/// Whether `path` is somewhere a user should never be offered a bulk clean-up or shrink:
/// Windows, programs and their data, shared tools. Works on a path alone, without a scan
/// (the label rules are matched along the path; installed programs and shared tools found on
/// disk are not known here, so program folders outside the standard places are not caught).
pub fn path_label(path: &std::path::Path, places: &Places) -> Label {
    let (rules, _) = Rules::compile(rules::BUILT_IN, places);
    path_label_with(&rules, path)
}

/// [`path_label`] for this PC, with the rules compiled once per process.
pub fn path_label_here(path: &std::path::Path) -> Label {
    static RULES: std::sync::OnceLock<Rules> = std::sync::OnceLock::new();
    path_label_with(RULES.get_or_init(|| Rules::compile(rules::BUILT_IN, &Places::this_pc()).0), path)
}

/// Whether a label marks something a bulk clean-up or shrink must leave alone: Windows, a
/// program or its data, or a shared tool.
pub fn is_kept(label: Label) -> bool {
    matches!(label, Label::Windows | Label::Program | Label::Runtime)
}

/// [`path_label`] with rules compiled once.
pub fn path_label_with(rules: &Rules, path: &std::path::Path) -> Label {
    let s = path.to_string_lossy();
    let comps = rules::components(&s);
    let mut at = vec![rules.root()];
    let mut next = Vec::new();
    let mut label = Label::Unknown;
    for (i, c) in comps.iter().enumerate() {
        if let Some(l) = rules.name_rule(c) {
            label = l;
        }
        rules.step(&at, c, &mut next);
        std::mem::swap(&mut at, &mut next);
        if let Some(h) = rules.hit(&at) {
            label = h.label;
        }
        if i == 1 && comps[0].ends_with(':') && c.starts_with('$') && i + 1 == comps.len() {
            label = Label::Windows;
        }
    }
    label
}

/// The parent of `id`, if any (for callers walking up without the tree's iterator).
pub fn parent(tree: &Tree, id: NodeId) -> Option<NodeId> {
    let p = tree.node(id).parent;
    (p != NO_PARENT).then_some(p)
}

#[cfg(test)]
mod tests;
