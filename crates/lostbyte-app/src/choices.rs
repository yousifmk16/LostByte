//! What only the person can decide (old games, big old files), and the largest things of a scan
//! by name, for the Free up page. Nothing here counts in the total of what can be freed.

use lostbyte_core::classify::{Label, Labels, OwnerKind};
use lostbyte_core::tree::{NO_PARENT, NodeId, Tree};

use crate::finder;

const DAY: i64 = 86_400;
/// Games that nothing changed in for half a year.
pub const GAME_DAYS: i64 = 182;
const GAME_SIZE: u64 = 100 << 20;
/// The person's own files over 1 GB that did not change for a year.
pub const FILE_DAYS: i64 = 365;
const FILE_SIZE: u64 = 1 << 30;
const AT_MOST: usize = 500;
/// The row of the largest things: how many, and the smallest share of the scan that gets a tile.
const TILES: usize = 7;
const SHARE: f64 = 0.04;

/// The first day FAT and zip files know, which they also give when they know none.
const NO_DATE: i64 = 315_619_200;

fn is_old(modified: i64, now: i64, days: i64) -> bool {
    modified > NO_DATE && now - modified >= days * DAY
}

/// Folders of games that did not change for a long time, largest first.
pub fn games(tree: &Tree, labels: &Labels, now: i64) -> Vec<NodeId> {
    if !labels.fits(tree) {
        return Vec::new();
    }
    let is_game = |id: &NodeId| labels.anchors().get(id).is_some_and(|&o| labels.owners[o as usize].kind == OwnerKind::Game);
    let mut out: Vec<NodeId> = labels
        .anchors()
        .keys()
        .copied()
        .filter(|id| is_game(id) && !tree.ancestors(*id).any(|a| is_game(&a)))
        .filter(|&id| tree.node(id).size >= GAME_SIZE && is_old(tree.node(id).modified, now, GAME_DAYS))
        .collect();
    out.sort_by_key(|&id| (std::cmp::Reverse(tree.node(id).size), id));
    out.truncate(AT_MOST);
    out
}

/// Big files that did not change for a long time and belong to no program, largest first.
pub fn old_files(tree: &Tree, labels: &Labels, now: i64, show_hidden: bool) -> Vec<NodeId> {
    if !labels.fits(tree) {
        return Vec::new();
    }
    finder::biggest_where(tree, AT_MOST, show_hidden, |id, n| {
        !n.is_dir
            && n.size >= FILE_SIZE
            && is_old(n.modified, now, FILE_DAYS)
            && matches!(labels.label(tree, id), Label::Personal | Label::Unknown)
            && labels.owner(tree, id).is_none()
    })
}

/// The largest things of the scan. A folder is opened when what is worth a tile in it has names
/// of its own: a game, a program, or another sort of files.
pub fn largest(tree: &Tree, labels: &Labels, show_hidden: bool) -> Vec<NodeId> {
    if tree.is_empty() || tree.node(tree.root()).size == 0 {
        return Vec::new();
    }
    let least = (tree.node(tree.root()).size as f64 * SHARE) as u64;
    let big = |id: NodeId| tree.node(id).size >= least.max(1);
    // Every folder around something big that has an owner.
    let around: std::collections::HashSet<NodeId> =
        if labels.fits(tree) { labels.anchors().keys().filter(|&&id| big(id)).flat_map(|&id| tree.ancestors(id)).collect() } else { Default::default() };
    let sort = |id| if labels.fits(tree) { labels.label(tree, id) } else { Label::Unknown };
    let (mut open, mut out) = (vec![tree.root()], Vec::new());
    while let Some(id) = open.pop() {
        let children: Vec<NodeId> = tree.shown_children(id, show_hidden).filter(|&c| big(c)).collect();
        let place = id == tree.root() || tree.path_buf(id).parent().is_none();
        let mixed = around.contains(&id) || children.iter().any(|&c| sort(c) != sort(id));
        if !children.is_empty() && (place || mixed) {
            open.extend(children);
        } else if id != tree.root() && tree.node(id).parent != NO_PARENT {
            out.push(id);
        }
    }
    out.sort_by_key(|&id| (std::cmp::Reverse(tree.node(id).size), id));
    out.truncate(TILES);
    out
}

/// What to call `id`: the game or program that starts there, or the name of the folder.
pub fn name(tree: &Tree, labels: &Labels, id: NodeId) -> String {
    let owner = labels.fits(tree).then(|| labels.anchors().get(&id)).flatten();
    owner.map_or_else(|| tree.name(id).to_string(), |&o| labels.owners[o as usize].name.clone())
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use lostbyte_core::classify::{Context, Installed, Places, label_tree};
    use lostbyte_core::tree::RawEntry;

    use super::*;

    const GB: u64 = 1 << 30;
    pub const NOW: i64 = 1_800_000_000;

    /// `(path below the root, size, days since it changed)`; folders are made as needed.
    pub fn tree_of(root: &str, files: &[(&str, u64, i64)]) -> Tree {
        let entry = |name: &str, parent, size, is_dir, modified| RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified };
        let mut entries = vec![entry(root, NO_PARENT, 0, true, 0)];
        let mut dirs = std::collections::HashMap::new();
        for (path, size, days) in files {
            let (mut parent, mut key) = (0, String::new());
            let parts: Vec<&str> = path.split('\\').collect();
            for p in &parts[..parts.len() - 1] {
                key = format!("{key}\\{p}");
                parent = *dirs.entry(key.clone()).or_insert_with(|| {
                    entries.push(entry(p, parent, 0, true, 0));
                    entries.len() as u32 - 1
                });
            }
            entries.push(entry(parts[parts.len() - 1], parent, *size, false, NOW - days * DAY));
        }
        Tree::build(entries, 0)
    }

    pub fn game(name: &str, location: &str, uninstall: Option<&str>) -> Installed {
        Installed { name: name.into(), publisher: String::new(), location: PathBuf::from(location), uninstall: uninstall.map(Into::into), game: true, source: "Steam" }
    }

    pub fn labels(tree: &Tree, installed: Vec<Installed>) -> Labels {
        label_tree(tree, &Context { places: Places::standard('C'), installed })
    }

    fn names(tree: &Tree, ids: &[NodeId]) -> Vec<String> {
        ids.iter().map(|&id| tree.name(id).to_string()).collect()
    }

    #[test]
    fn only_games_that_did_not_change_for_months() {
        let t = tree_of(
            "D:\\",
            &[
                (r"Games\Old One\a.pak", 3 * GB, 400),
                (r"Games\New One\a.pak", 5 * GB, 400),
                (r"Games\New One\save.dat", 1, 3),
                (r"Games\Tiny\a.pak", 1000, 400),
                (r"Games\Undated\a.pak", 2 * GB, NOW / DAY),
            ],
        );
        let games = ["Old One", "New One", "Tiny", "Undated"].map(|n| game(n, &format!(r"D:\Games\{n}"), None));
        let l = labels(&t, games.into());
        assert_eq!(names(&t, &super::games(&t, &l, NOW)), ["Old One"]);
        assert!(super::games(&t, &Labels::default(), NOW).is_empty(), "names of another scan");
    }

    #[test]
    fn only_big_old_files_that_belong_to_no_program() {
        let t = tree_of(
            "C:\\",
            &[
                (r"Users\Sam\Videos\wedding.mov", 4 * GB, 900),
                (r"Users\Sam\Videos\new.mov", 4 * GB, 20),
                (r"Users\Sam\Videos\small.mov", GB - 1, 900),
                (r"Backups\phone.zip", 2 * GB, 366),
                (r"Windows\big.wim", 6 * GB, 900),
                (r"Games\Old One\a.pak", 9 * GB, 900),
            ],
        );
        let l = labels(&t, vec![game("Old One", r"C:\Games\Old One", None)]);
        assert_eq!(names(&t, &old_files(&t, &l, NOW, false)), ["wedding.mov", "phone.zip"]);
    }

    #[test]
    fn largest_things_have_names_and_do_not_lie_in_each_other() {
        let t = tree_of(
            "D:\\",
            &[
                (r"SteamLibrary\steamapps\common\One\a.pak", 30 * GB, 9),
                (r"SteamLibrary\steamapps\common\Two\a.pak", 20 * GB, 9),
                (r"Backups\2023\a.zip", 25 * GB, 9),
                (r"Backups\2024\b.zip", 15 * GB, 9),
                (r"small.txt", GB, 9),
            ],
        );
        let common = r"D:\SteamLibrary\steamapps\common";
        let l = labels(&t, vec![game("The First", &format!(r"{common}\One"), None), game("The Second", &format!(r"{common}\Two"), None)]);
        let ids = largest(&t, &l, true);
        let shown: Vec<String> = ids.iter().map(|&id| name(&t, &l, id)).collect();
        assert_eq!(shown, ["Backups", "The First", "The Second"]);
        for &id in &ids {
            assert!(!tree_has(&t, id, &ids));
        }
        assert!(largest(&tree_of("D:\\", &[]), &Labels::default(), true).is_empty());
    }

    fn tree_has(t: &Tree, id: NodeId, ids: &[NodeId]) -> bool {
        t.ancestors(id).any(|a| ids.contains(&a))
    }
}
