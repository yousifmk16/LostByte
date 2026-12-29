//! The files Windows needs to run, by where they are: the same rules as the Windows label, without
//! what an update leaves behind. They stay out of sight together with what Windows marks hidden.

use std::path::Path;
use std::sync::OnceLock;

use super::rules::{BUILT_IN, components};
use super::{Label, Places, Rules};
use crate::tree::{NodeId, Tree};

/// Old versions of Windows. They are large, and Windows runs without them.
const LEFT_BEHIND: [&str; 4] = ["windows.old", "$windows.~bt", "$windows.~ws", "$sysreset"];

#[derive(Debug)]
pub struct Needed {
    rules: Rules,
}

/// How far the rules reach along a path. Empty when no rule goes deeper.
pub type Reach = Vec<u32>;

impl Needed {
    pub fn new(places: &Places) -> Needed {
        Needed { rules: Rules::compile(BUILT_IN, places).0 }
    }

    /// For this PC, made once.
    pub fn here() -> &'static Needed {
        static HERE: OnceLock<Needed> = OnceLock::new();
        HERE.get_or_init(|| Needed::new(&Places::this_pc()))
    }

    /// Where a scan of `path` starts. What the person chose to scan is shown, also inside Windows.
    pub fn start(&self, path: &Path) -> Reach {
        let (mut at, mut next) = (vec![self.rules.root()], Vec::new());
        for c in components(&path.to_string_lossy()) {
            self.rules.step(&at, &c, &mut next);
            std::mem::swap(&mut at, &mut next);
        }
        at
    }

    /// Goes on to `name` in a folder at `at`; `None` when Windows needs it.
    pub fn step(&self, at: &[u32], name: &str) -> Option<Reach> {
        if at.is_empty() {
            return Some(Vec::new());
        }
        let (lower, mut next) = (name.to_lowercase(), Vec::new());
        self.rules.step(at, &lower, &mut next);
        let needed = self.rules.hit(&next).is_some_and(|h| h.label == Label::Windows) && !LEFT_BEHIND.contains(&lower.as_str());
        (!needed).then_some(next)
    }

    /// The files and folders of `tree` that Windows needs; what is inside them is not listed.
    pub fn in_tree(&self, tree: &Tree) -> Vec<NodeId> {
        let mut out = Vec::new();
        if tree.is_empty() {
            return out;
        }
        let root = tree.root();
        let tops: Vec<NodeId> = if tree.is_virtual() { tree.children(root).collect() } else { vec![root] };
        let mut open: Vec<(NodeId, Reach)> = tops.into_iter().map(|t| (t, self.start(&tree.path_buf(t)))).collect();
        while let Some((folder, at)) = open.pop() {
            for c in tree.children(folder) {
                match tree.with_name(c, |name| self.step(&at, name)) {
                    None => out.push(c),
                    Some(next) if tree.node(c).is_dir && self.rules.live(&next) => open.push((c, next)),
                    _ => {}
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NO_PARENT, RawEntry};
    #[cfg(windows)]
    use std::path::PathBuf;

    fn tree(root: &str, paths: &[&str]) -> Tree {
        let entry = |name: &str, parent, is_dir| RawEntry { name: name.into(), parent, size: 10, is_dir, hidden: false, modified: 0 };
        let mut v = vec![entry(root, NO_PARENT, true)];
        for p in paths {
            let mut at = 0;
            let parts: Vec<&str> = p.split('\\').collect();
            for (i, part) in parts.iter().enumerate() {
                let file = i + 1 == parts.len();
                let known = v.iter().position(|e| e.parent == at && *e.name == **part);
                at = known.unwrap_or_else(|| {
                    v.push(entry(part, at, !file));
                    v.len() - 1
                }) as NodeId;
            }
        }
        Tree::build(v, 0)
    }

    /// A proof by trying everything: all ways to put these folders into each other, up to five deep.
    /// What the Windows label marks is hidden, by itself or by a folder around it, and nothing else is.
    #[cfg(windows)]
    #[test]
    fn everything_windows_needs_is_hidden_and_nothing_else() {
        const NAMES: [&str; 9] =
            ["Windows", "Users", "Ann", "AppData", "Local", "Microsoft", "ProgramData", "Program Files", "Boot"];
        let places = Places::standard('C');
        let (rules, needed) = (Rules::compile(BUILT_IN, &places).0, Needed::new(&places));
        let mut hidden = 0;
        for mut way in 0..NAMES.len().pow(5) {
            let mut path = Vec::new();
            for _ in 0..5 {
                path.push(NAMES[way % NAMES.len()]);
                way /= NAMES.len();
            }
            let path = path.join("\\");
            let tree = tree(r"C:\", &[&path]);
            let marked: Vec<PathBuf> = needed.in_tree(&tree).into_iter().map(|id| tree.path_buf(id)).collect();
            assert!(marked.len() <= 1, "only the outermost one: {marked:?}");
            let whole = Path::new(r"C:\").join(&path);
            for p in whole.ancestors().filter(|p| p.parent().is_some()) {
                let windows = crate::classify::path_label_with(&rules, p) == Label::Windows;
                if marked.iter().any(|m| p == m) {
                    assert!(windows, "{} is hidden for no reason", p.display());
                    hidden += 1;
                } else if windows {
                    assert!(marked.iter().any(|m| p.starts_with(m)), "{} is shown", p.display());
                }
            }
        }
        assert!(hidden > 6000, "{hidden}");
    }

    fn found(tree: &Tree) -> Vec<String> {
        let mut names: Vec<String> = Needed::new(&Places::standard('C')).in_tree(tree).into_iter().map(|id| tree.path(id)).collect();
        names.sort();
        names
    }

    #[cfg(windows)]
    #[test]
    fn windows_is_found_and_everything_else_is_not() {
        let c = tree(
            r"C:\",
            &[
                r"windows\System32\ntdll.dll",
                r"Windows.old\Windows\big.bin",
                r"bootmgr",
                r"Boot\BCD",
                r"Program Files\WindowsApps\Photos\a.dll",
                r"Program Files\Game\Windows\a.pak",
                r"ProgramData\Microsoft\a.bin",
                r"ProgramData\Game\a.bin",
                r"Users\Ann\Windows\a.txt",
                r"Users\Ann\AppData\Local\Microsoft\Windows\UsrClass.dat",
                r"Users\Ann\AppData\Local\Microsoft\Edge\a.bin",
                r"Users\Ann\AppData\Local\Temp\a.tmp",
                r"Games\Boot\a.bin",
            ],
        );
        let needed = [
            r"C:\Boot",
            r"C:\Program Files\WindowsApps",
            r"C:\ProgramData\Microsoft",
            r"C:\Users\Ann\AppData\Local\Microsoft\Windows",
            r"C:\bootmgr",
            r"C:\windows",
        ];
        assert_eq!(found(&c), needed);
        let d = tree(r"D:\", &[r"Games\a.pak", r"pagefile.sys"]);
        assert_eq!(found(&d), [r"D:\pagefile.sys"]);
        let both = Tree::combine(r"C:\; D:\", vec![c, d]);
        assert_eq!(found(&both).len(), needed.len() + 1);
        // The person asked for this folder.
        assert!(found(&tree(r"C:\Windows", &[r"System32\ntdll.dll", r"Boot\a", r"Windows\b"])).is_empty());
        assert_eq!(found(&tree(r"C:\Users\Ann", &[r"AppData\Local\Microsoft\Windows\x", r"a.txt"])).len(), 1);
    }
}
