//! What the map lights up: how much of every block can be freed, or the files of one kind.
//! Everything else goes unlit.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_core::treemap::Nested;

use crate::analyze_lists::norm_path;
use crate::filetype::Bucket;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lens {
    /// The whole map in its colors.
    #[default]
    None,
    Shrink,
    Builds,
    Temp,
    /// Lights nothing: the Recycle Bin is not on the map.
    Bin,
    Kind(Bucket),
}

impl Lens {
    /// Which of the three parts that lie on the map this is. The map then holds nothing else.
    pub fn part(self) -> Option<usize> {
        match self {
            Lens::Shrink => Some(0),
            Lens::Builds => Some(1),
            Lens::Temp => Some(2),
            _ => None,
        }
    }

    /// Number of the row's tile, from 1.
    pub fn of_tile(n: i32) -> Lens {
        match n {
            1 => Lens::Shrink,
            2 => Lens::Builds,
            3 => Lens::Temp,
            4 => Lens::Bin,
            _ => Lens::None,
        }
    }

    pub fn tile(self) -> i32 {
        match self {
            Lens::Shrink => 1,
            Lens::Builds => 2,
            Lens::Temp => 3,
            Lens::Bin => 4,
            Lens::None | Lens::Kind(_) => 0,
        }
    }
}

/// Where one part of the total lies in a scan.
#[derive(Debug, Default)]
pub struct Light {
    /// What each piece gives back.
    pieces: HashMap<NodeId, u64>,
    /// The same, added up for every folder around it.
    sums: HashMap<NodeId, u64>,
    /// What stays in a folder that goes, for these files and every folder around them.
    kept: HashMap<NodeId, u64>,
}

impl Light {
    /// `pieces` must not lie in each other. What is not in the scan is left out.
    pub fn of(tree: &Tree, pieces: &[(PathBuf, u64)]) -> Light {
        let mut light = Light::default();
        if tree.is_empty() {
            return light;
        }
        let mut finder = Finder::new(tree);
        for (path, bytes) in pieces {
            let Some(id) = finder.find(&norm_path(path)) else { continue };
            let bytes = (*bytes).min(tree.node(id).size);
            *light.pieces.entry(id).or_default() += bytes;
            for a in std::iter::once(id).chain(tree.ancestors(id)) {
                *light.sums.entry(a).or_default() += bytes;
            }
        }
        light
    }

    /// Leaves out `files`, which stay although the folder around them goes.
    pub fn without<'a>(mut self, tree: &Tree, files: impl Iterator<Item = &'a (PathBuf, u64)>) -> Light {
        if self.pieces.is_empty() {
            return self;
        }
        let mut finder = Finder::new(tree);
        for (path, _) in files {
            let path = norm_path(path);
            // A file newer than the scan counts for the folders around it that are in there.
            let Some(id) = path.ancestors().find_map(|p| finder.find(p)) else { continue };
            let bytes = if finder.find(&path).is_some() { tree.node(id).size } else { 0 };
            for a in std::iter::once(id).chain(tree.ancestors(id)) {
                *self.kept.entry(a).or_default() += bytes;
            }
        }
        self
    }

    /// Lights whole items: what the search found.
    pub fn whole(tree: &Tree, ids: &[NodeId]) -> Light {
        let mut light = Light::default();
        for &id in ids {
            // Something empty counts too.
            let bytes = tree.node(id).size.max(1);
            light.pieces.insert(id, bytes);
            for a in std::iter::once(id).chain(tree.ancestors(id)) {
                let sum = light.sums.entry(a).or_default();
                *sum = sum.saturating_add(bytes);
            }
        }
        light
    }

    /// How much of `id` can be freed.
    pub fn within(&self, tree: &Tree, id: NodeId) -> u64 {
        let own = tree.node(id).size;
        if let Some(&sum) = self.sums.get(&id) {
            return sum.min(own);
        }
        // In a folder that goes: its share of what the folder gives back.
        let goes = |id: NodeId| tree.node(id).size.saturating_sub(self.kept.get(&id).copied().unwrap_or(0));
        let own = goes(id);
        tree.ancestors(id)
            .find_map(|a| self.pieces.get(&a).map(|&b| (b, goes(a))))
            .map_or(0, |(bytes, whole)| if whole == 0 { 0 } else { (u128::from(own) * u128::from(bytes.min(whole)) / u128::from(whole)) as u64 })
    }

    /// Which of `paths` belong here with everything in them: they, or a folder around them, go as a
    /// whole, and nothing inside stays. What is not in the scan does not belong here.
    pub fn holds_all_of(&self, tree: &Tree, paths: &[&Path]) -> Vec<bool> {
        if tree.is_empty() {
            return vec![false; paths.len()];
        }
        let mut finder = Finder::new(tree);
        let goes = |id: NodeId| std::iter::once(id).chain(tree.ancestors(id)).any(|a| self.pieces.contains_key(&a));
        paths.iter().map(|p| finder.find(&norm_path(p)).is_some_and(|id| goes(id) && !self.kept.contains_key(&id))).collect()
    }

    /// How much of block `b` can be freed. `shown` holds the items with a block of their own.
    pub fn in_block(&self, tree: &Tree, b: &Nested, shown: &HashSet<NodeId>) -> u64 {
        if b.rest == 0 {
            return self.within(tree, b.node);
        }
        if self.within(tree, b.node) == 0 {
            return 0;
        }
        let small = tree.children(b.node).filter(|c| !shown.contains(c));
        small.map(|c| self.within(tree, c)).fold(0, u64::saturating_add).min(b.size)
    }
}

/// The folder or file at `path`.
pub fn at(tree: &Tree, path: &Path) -> Option<NodeId> {
    if tree.is_empty() { None } else { Finder::new(tree).find(&norm_path(path)) }
}

/// When each of `paths` last changed, from the scan; 0 when it is not in there.
pub fn changed(tree: &Tree, paths: &[&Path]) -> Vec<i64> {
    if tree.is_empty() {
        return vec![0; paths.len()];
    }
    let mut finder = Finder::new(tree);
    paths.iter().map(|p| finder.find(&norm_path(p)).map_or(0, |id| tree.node(id).modified)).collect()
}

/// Finds paths in a scan. Every folder on the way is looked up once.
struct Finder<'a> {
    tree: &'a Tree,
    folders: HashMap<PathBuf, Option<NodeId>>,
    names: HashMap<NodeId, HashMap<PathBuf, NodeId>>,
}

impl<'a> Finder<'a> {
    fn new(tree: &'a Tree) -> Finder<'a> {
        let root = tree.root();
        let tops: Vec<NodeId> = if tree.is_virtual() { tree.children(root).collect() } else { vec![root] };
        let folders = tops.into_iter().map(|t| (norm_path(&tree.path_buf(t)), Some(t))).collect();
        Finder { tree, folders, names: HashMap::new() }
    }

    fn find(&mut self, path: &Path) -> Option<NodeId> {
        if let Some(&known) = self.folders.get(path) {
            return known;
        }
        let folder = self.folder(path.parent()?)?;
        self.child(folder, path)
    }

    fn folder(&mut self, path: &Path) -> Option<NodeId> {
        if let Some(&known) = self.folders.get(path) {
            return known;
        }
        let id = path.parent().and_then(|p| self.folder(p)).and_then(|f| self.child(f, path));
        self.folders.insert(path.to_path_buf(), id);
        id
    }

    fn child(&mut self, folder: NodeId, path: &Path) -> Option<NodeId> {
        let tree = self.tree;
        let names = self.names.entry(folder).or_insert_with(|| {
            tree.children(folder).map(|c| (norm_path(Path::new(tree.name(c).as_ref())), c)).collect()
        });
        names.get(Path::new(path.file_name()?)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::tests::entry;
    use lostbyte_core::tree::NO_PARENT;

    fn tree() -> Tree {
        let v = vec![
            entry("C:\\", NO_PARENT, 0, true, false),
            entry("Videos", 0, 0, true, false),
            entry("app", 0, 0, true, false),
            entry("target", 2, 0, true, false),
            entry("a.mp4", 1, 500, false, false),
            entry("b.mp4", 1, 300, false, false),
            entry("x.o", 3, 400, false, false),
            entry("y.o", 3, 200, false, false),
            entry("main.rs", 2, 50, false, false),
        ];
        Tree::build(v, 0)
    }

    fn id(t: &Tree, name: &str) -> NodeId {
        (0..t.len() as NodeId).find(|&i| t.name(i) == name).unwrap()
    }

    fn under(t: &Tree, rel: &[&str]) -> PathBuf {
        rel.iter().fold(t.path_buf(t.root()), |p, n| p.join(n))
    }

    #[test]
    fn files_and_whole_folders() {
        let t = tree();
        let l = Light::of(&t, &[(under(&t, &["Videos", "a.mp4"]), 350), (under(&t, &["app", "target"]), 600), (under(&t, &["gone.mp4"]), 9)]);
        let free = |name| l.within(&t, id(&t, name));
        assert_eq!((free("a.mp4"), free("b.mp4"), free("Videos")), (350, 0, 350));
        assert_eq!((free("x.o"), free("target"), free("app"), free("main.rs")), (400, 600, 600, 0));
        assert_eq!(l.within(&t, t.root()), 950);
    }

    #[test]
    fn a_folder_that_goes_in_part_lights_in_part() {
        let t = tree();
        let l = Light::of(&t, &[(under(&t, &["app", "target"]), 300)]);
        assert_eq!(l.within(&t, id(&t, "x.o")), 200);
        assert_eq!(l.within(&t, id(&t, "y.o")), 100);
        // Never more than there is: the file grew smaller after it was estimated.
        let l = Light::of(&t, &[(under(&t, &["Videos", "b.mp4"]), 9000)]);
        assert_eq!(l.within(&t, id(&t, "b.mp4")), 300);
    }

    #[test]
    fn files_that_stay_have_no_part_in_what_goes() {
        let t = tree();
        let stays = [(under(&t, &["app", "target", "x.o"]), 400)];
        let l = Light::of(&t, &[(under(&t, &["app", "target"]), 200)]).without(&t, stays.iter());
        let free = |name| l.within(&t, id(&t, name));
        assert_eq!((free("x.o"), free("y.o"), free("target"), free("app")), (0, 200, 200, 200));
    }

    #[test]
    fn only_what_goes_with_everything_in_it_is_held_as_a_whole() {
        let t = tree();
        let paths = [under(&t, &["app"]), under(&t, &["app", "target"]), under(&t, &["app", "target", "x.o"]), under(&t, &["app", "target", "y.o"]), under(&t, &["Videos"]), under(&t, &["gone"])];
        let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let part = || Light::of(&t, &[(under(&t, &["app", "target"]), 600)]);
        assert_eq!(part().holds_all_of(&t, &paths), [false, true, true, true, false, false]);
        let stays = [(under(&t, &["app", "target", "x.o"]), 400)];
        assert_eq!(part().without(&t, stays.iter()).holds_all_of(&t, &paths), [false, false, false, true, false, false]);
        // A file that stays and is newer than the scan, also in a folder newer than it.
        for new in [&["app", "target", "new.o"][..], &["app", "target", "new", "deep", "new.o"]] {
            let l = part().without(&t, [(under(&t, new), 0)].iter());
            assert_eq!(l.holds_all_of(&t, &paths), [false, false, true, true, false, false]);
            assert_eq!(l.within(&t, id(&t, "target")), 600);
        }
    }

    #[test]
    fn small_items_add_up_what_is_among_them() {
        let t = tree();
        let l = Light::of(&t, &[(under(&t, &["Videos", "a.mp4"]), 100), (under(&t, &["Videos", "b.mp4"]), 30)]);
        let b = Nested {
            rect: lostbyte_core::treemap::Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
            node: id(&t, "Videos"),
            end: id(&t, "Videos"),
            depth: 0,
            head: None,
            rest: 1,
            size: 300,
        };
        assert_eq!(l.in_block(&t, &b, &HashSet::from([id(&t, "a.mp4")])), 30);
        assert_eq!(Light::default().in_block(&t, &b, &HashSet::new()), 0);
    }

    #[test]
    fn a_hundred_thousand_files_are_found_quickly() {
        let mut v = vec![entry("C:\\", NO_PARENT, 0, true, false)];
        v.extend((0..200).map(|i| entry(&format!("d{i}"), 0, 0, true, false)));
        v.extend((0..100_000u32).map(|i| entry(&format!("{i}.jpg"), 1 + i % 200, 10, false, false)));
        let t = Tree::build(v, 0);
        let pieces: Vec<_> = (0..100_000u32).map(|i| (under(&t, &[&format!("d{}", i % 200), &format!("{i}.jpg")]), 4)).collect();
        let at = std::time::Instant::now();
        assert_eq!(Light::of(&t, &pieces).within(&t, t.root()), 400_000);
        assert!(at.elapsed() < std::time::Duration::from_secs(3), "{:?}", at.elapsed());
        eprintln!("100,000 files: {:?}", at.elapsed());
    }
}
