//! Brings a saved folder walk up to date by listing again only the folders in which something
//! changed.
//!
//! Without administrator rights the change journal tells which folder an item lies in, but not
//! the item's name. That is enough: [`apply`] lists each of those folders again and corrects
//! the saved records. A folder that moved keeps its contents, because they point at its record
//! number; a folder that was not known is listed with everything in it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

use super::changes::ApplyStats;
use super::records::{FileRecord, RecordTable};

/// Another name of a file that is already in the table (a hard link). When the place in the
/// table goes away, the file lives on here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Link {
    pub number: u64,
    pub parent: u64,
    pub name: Box<str>,
}

/// One entry of a folder listed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub number: u64,
    pub name: Box<str>,
    pub size: u64,
    pub is_dir: bool,
    pub hidden: bool,
    pub modified: i64,
}

pub enum Listed {
    Items { modified: i64, items: Vec<Item> },
    /// No such folder there, or another one than the one asked for.
    Gone,
    /// It is there but cannot be read: what is known about it stays.
    Denied,
}

/// The parent of a record that lost its place and may get another one.
const LOOSE: u64 = u64::MAX;

/// Lists the folders `dirty` (record numbers) with `list(path, number)` and brings `table` and
/// `links` up to date. `None` when `cancel` was set; both are then half way and of no use.
pub fn apply(
    table: &mut RecordTable,
    links: &mut Vec<Link>,
    dirty: &HashSet<u64>,
    list: &(dyn Fn(&str, u64) -> Listed + Sync),
    cancel: &AtomicBool,
) -> Option<ApplyStats> {
    let mut pass = Pass::new(table, std::mem::take(links), dirty);
    let mut queue: Vec<u64> = dirty.iter().copied().filter(|&n| pass.table.get(n).is_some_and(|r| r.is_dir)).collect();
    queue.sort_unstable();
    // A folder is found by its path, and the path is only right once the folders above it are:
    // what is not found in one round is looked for again in the next.
    while !queue.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let paths: Vec<(u64, Option<String>)> = queue.iter().map(|&n| (n, path(pass.table, n))).collect();
        let listed: Vec<(u64, Listed)> =
            paths.into_par_iter().map(|(n, p)| (n, p.map_or(Listed::Gone, |p| list(&p, n)))).collect();
        let mut again = Vec::new();
        let mut progress = false;
        for (n, l) in listed {
            match l {
                Listed::Gone => again.push(n),
                Listed::Denied => progress = true,
                Listed::Items { modified, items } => {
                    progress = true;
                    pass.folder(n, modified, items, &mut again);
                }
            }
        }
        if !progress {
            break;
        }
        queue = again;
    }
    pass.finish(links)
}

/// The path of record `number`, `None` when it does not hang under the root.
fn path(table: &RecordTable, number: u64) -> Option<String> {
    let mut names: Vec<&str> = Vec::new();
    let mut at = number;
    while at != table.root() {
        let r = table.get(at)?;
        names.push(&r.name);
        at = r.parent;
        if names.len() > 4096 {
            return None;
        }
    }
    let mut out = table.get(at)?.name.to_string();
    for n in names.iter().rev() {
        if !out.ends_with(['\\', '/']) {
            out.push(std::path::MAIN_SEPARATOR);
        }
        out.push_str(n);
    }
    Some(out)
}

/// What the folders listed in a pass say about a file.
#[derive(Default)]
struct Seen {
    /// In how many places it was seen.
    places: usize,
    /// The largest size: NTFS only updates the size at the place last written through.
    size: u64,
    modified: i64,
    hidden: bool,
}

struct Pass<'a> {
    table: &'a mut RecordTable,
    /// What lies in each folder to list, before anything changed.
    kids: HashMap<u64, Vec<u64>>,
    /// The other places of files with several names.
    extra: HashMap<u64, Vec<(u64, Box<str>)>>,
    /// Files with another place in each folder to list.
    extra_in: HashMap<u64, Vec<u64>>,
    /// The files seen in this pass.
    seen: HashMap<u64, Seen>,
    lost: bool,
    stats: ApplyStats,
}

impl<'a> Pass<'a> {
    fn new(table: &'a mut RecordTable, links: Vec<Link>, dirty: &HashSet<u64>) -> Pass<'a> {
        let mut kids: HashMap<u64, Vec<u64>> = HashMap::new();
        for (n, r) in table.iter() {
            if dirty.contains(&r.parent) && n != table.root() {
                kids.entry(r.parent).or_default().push(n);
            }
        }
        let mut extra: HashMap<u64, Vec<(u64, Box<str>)>> = HashMap::new();
        let mut extra_in: HashMap<u64, Vec<u64>> = HashMap::new();
        for l in links {
            if dirty.contains(&l.parent) {
                extra_in.entry(l.parent).or_default().push(l.number);
            }
            extra.entry(l.number).or_default().push((l.parent, l.name));
        }
        Pass { table, kids, extra, extra_in, seen: HashMap::new(), lost: false, stats: ApplyStats::default() }
    }

    /// Takes in what folder `at` holds now. Folders to list as well go to `next`.
    fn folder(&mut self, at: u64, modified: i64, items: Vec<Item>, next: &mut Vec<u64>) {
        if let Some(r) = self.table.get_mut(at)
            && modified != 0
        {
            r.modified = modified;
        }
        for n in self.extra_in.remove(&at).unwrap_or_default() {
            if let Some(places) = self.extra.get_mut(&n) {
                places.retain(|(p, _)| *p != at);
                if places.is_empty() {
                    self.extra.remove(&n);
                }
            }
        }
        let mut here: HashSet<u64> = HashSet::with_capacity(items.len());
        for i in items {
            self.stats.records += 1;
            let again = !here.insert(i.number);
            if i.number == self.table.root() {
                continue;
            }
            if !i.is_dir {
                let s = self.seen.entry(i.number).or_default();
                *s = Seen { places: s.places + 1, size: s.size.max(i.size), modified: i.modified, hidden: i.hidden };
            }
            let Some(r) = self.table.get_mut(i.number) else {
                let (number, is_dir) = (i.number, i.is_dir);
                let record = FileRecord { name: i.name, parent: at, size: i.size, is_dir, hidden: i.hidden, modified: i.modified };
                if self.table.insert(number, record).is_ok() {
                    self.stats.created += 1;
                    if is_dir {
                        next.push(number);
                    }
                }
                continue;
            };
            let takes = i.is_dir || r.is_dir || r.parent == LOOSE || (r.parent == at && !again);
            if !takes {
                // The file has its place in another folder. If that is where it was moved away
                // from, this one takes over when that folder is listed.
                self.extra.entry(i.number).or_default().push((at, i.name));
                continue;
            }
            if r.parent != at || r.name != i.name {
                self.stats.moved += 1;
                r.parent = at;
                r.name = i.name;
            }
            if i.is_dir && !r.is_dir {
                next.push(i.number);
            }
            // A deleted folder whose number went to a file: what was in it is gone too.
            self.lost |= r.is_dir && !i.is_dir;
            if i.is_dir || r.is_dir || !self.extra.contains_key(&i.number) {
                if !i.is_dir && (r.size != i.size || r.modified != i.modified) {
                    self.stats.refreshed += 1;
                }
                (r.size, r.is_dir, r.hidden, r.modified) = (i.size, i.is_dir, i.hidden, i.modified);
            }
        }
        for n in self.kids.remove(&at).unwrap_or_default() {
            if !here.contains(&n) && self.table.get(n).is_some_and(|r| r.parent == at) {
                self.lose(n);
            }
        }
    }

    /// Record `n` is not in its folder any more: it moves to another place it has, if any.
    fn lose(&mut self, n: u64) {
        let place = self.extra.get_mut(&n).and_then(Vec::pop);
        if self.extra.get(&n).is_some_and(Vec::is_empty) {
            self.extra.remove(&n);
        }
        let Some(r) = self.table.get_mut(n) else { return };
        match place {
            Some((parent, name)) => {
                (r.parent, r.name) = (parent, name);
                self.stats.moved += 1;
                // If that folder is still to be listed, it has to look for the file too.
                self.kids.entry(parent).or_default().push(n);
            }
            None => {
                r.parent = LOOSE;
                self.lost = true;
            }
        }
    }

    /// Removes what does not hang under the root any more.
    fn finish(mut self, links: &mut Vec<Link>) -> Option<ApplyStats> {
        if self.lost {
            let mut under = Under::new(self.table);
            let off: Vec<u64> = under.all_off(self.table);
            let mut gone = Vec::new();
            for n in off {
                // A file in a deleted folder may have another name elsewhere.
                let place = self.extra.get_mut(&n).and_then(|places| {
                    let i = places.iter().position(|(p, _)| under.root(self.table, *p))?;
                    Some(places.swap_remove(i))
                });
                match (place, self.table.get_mut(n)) {
                    (Some((parent, name)), Some(r)) => (r.parent, r.name) = (parent, name),
                    _ => gone.push(n),
                }
            }
            for n in gone {
                if self.table.remove(n).is_some() {
                    self.stats.deleted += 1;
                }
            }
        }
        let extra = &self.extra;
        for (n, s) in &self.seen {
            let Some(r) = self.table.get_mut(*n).filter(|r| !r.is_dir) else { continue };
            // Places that were not listed only count with the size known from before.
            let all = s.places > extra.get(n).map_or(0, Vec::len);
            r.size = if all { s.size } else { r.size.max(s.size) };
            (r.modified, r.hidden) = (s.modified, s.hidden);
        }
        links.extend(
            self.extra
                .into_iter()
                .filter(|(n, _)| self.table.get(*n).is_some_and(|r| !r.is_dir))
                .flat_map(|(number, places)| places.into_iter().map(move |(parent, name)| Link { number, parent, name }))
                .filter(|l| self.table.get(l.parent).is_some_and(|r| r.is_dir)),
        );
        links.par_sort_unstable();
        Some(self.stats)
    }
}

/// Remembers which records hang under the root.
struct Under(Vec<Option<bool>>);

impl Under {
    fn new(table: &RecordTable) -> Under {
        let last = table.iter().last().map_or(0, |(n, _)| n as usize);
        let mut known = vec![None; last + 1];
        known[table.root() as usize] = Some(true);
        Under(known)
    }

    fn root(&mut self, table: &RecordTable, number: u64) -> bool {
        let mut way = Vec::new();
        let mut at = number;
        let found = loop {
            // Only folders hold something.
            let Some(r) = table.get(at).filter(|r| r.is_dir || at == number) else { break false };
            match self.0.get(at as usize) {
                None => break false,
                Some(Some(k)) => break *k,
                Some(None) => {}
            }
            // Marked while on the way, so that a loop ends here.
            self.0[at as usize] = Some(false);
            way.push(at);
            at = r.parent;
        };
        for n in way {
            self.0[n as usize] = Some(found);
        }
        found
    }

    fn all_off(&mut self, table: &RecordTable) -> Vec<u64> {
        table.iter().map(|(n, _)| n).filter(|&n| !self.root(table, n)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::changes::tests::shape;
    use crate::scan::records::tests::rec;

    /// A pretend drive: folders by number with what is in them.
    #[derive(Clone, Default)]
    struct Drive(HashMap<u64, Vec<Item>>);

    fn item(number: u64, name: &str, size: u64, is_dir: bool) -> Item {
        Item { number, name: name.into(), size, is_dir, hidden: false, modified: 7 }
    }

    impl Drive {
        fn at(&self, path: &str) -> Option<u64> {
            path.strip_prefix("X:\\")?.split('\\').filter(|p| !p.is_empty()).try_fold(5, |at, part| {
                self.0.get(&at)?.iter().find(|i| i.is_dir && &*i.name == part).map(|i| i.number)
            })
        }

        fn list(&self, path: &str, number: u64) -> Listed {
            match self.at(path) {
                Some(n) if n == number => Listed::Items { modified: 9, items: self.0[&n].clone() },
                _ => Listed::Gone,
            }
        }

        /// What a full walk finds: the first name of each file, the others as links.
        fn walk(&self) -> (RecordTable, Vec<Link>) {
            let (mut t, mut links, mut todo) = (RecordTable::new(5, "X:\\"), Vec::new(), vec![5]);
            while let Some(at) = todo.pop() {
                for i in &self.0[&at] {
                    if t.get(i.number).is_some() {
                        links.push(Link { number: i.number, parent: at, name: i.name.clone() });
                        continue;
                    }
                    let _ = t.insert(i.number, FileRecord { modified: 7, ..rec(&i.name, at, i.size, i.is_dir) });
                    if i.is_dir {
                        todo.push(i.number);
                    }
                }
            }
            (t, links)
        }

        fn take(&mut self, from: u64, number: u64) -> Item {
            let v = self.0.get_mut(&from).unwrap();
            let at = v.iter().position(|i| i.number == number).unwrap();
            v.remove(at)
        }
    }

    /// X:\ holds docs (30) and temp (31); docs holds deep (32) and a.txt; deep holds b.txt.
    fn drive() -> Drive {
        Drive(HashMap::from([
            (5, vec![item(30, "docs", 0, true), item(31, "temp", 0, true), item(40, "top.txt", 5, false)]),
            (30, vec![item(32, "deep", 0, true), item(41, "a.txt", 10, false)]),
            (31, vec![item(43, "t.tmp", 1, false)]),
            (32, vec![item(42, "b.txt", 20, false)]),
        ]))
    }

    fn total(t: &RecordTable) -> (u64, u64) {
        let b = t.build();
        (b.tree.node(0).size, u64::from(b.tree.node(0).files))
    }

    /// Lists `dirty` on `now` and checks that the result is what a walk of `now` gives.
    fn follow(before: &Drive, now: &Drive, dirty: &[u64]) -> (RecordTable, Vec<Link>, ApplyStats) {
        let (mut t, mut links) = before.walk();
        let stats = apply(&mut t, &mut links, &dirty.iter().copied().collect(), &|p, n| now.list(p, n), &AtomicBool::new(false)).unwrap();
        let (want, want_links) = now.walk();
        assert_eq!(total(&t), total(&want));
        assert_eq!((t.len(), links.len()), (want.len(), want_links.len()));
        assert_eq!(t.build().skipped, 0);
        if want_links.is_empty() {
            assert_eq!(shape(&t.build().tree), shape(&want.build().tree));
        }
        (t, links, stats)
    }

    /// Every name of every item, with its number, folder and size.
    fn names(t: &RecordTable, links: &[Link]) -> Vec<(u64, u64, String, u64, bool)> {
        let main = t.iter().map(|(n, r)| (n, r.parent, r.name.to_string(), r.size, r.is_dir));
        let other = links.iter().map(|l| (l.number, l.parent, l.name.to_string(), t.get(l.number).unwrap().size, false));
        let mut all: Vec<_> = main.chain(other).collect();
        all.sort();
        all
    }

    #[test]
    fn files_come_go_and_grow() {
        let before = drive();
        let mut now = drive();
        now.take(30, 41);
        now.0.get_mut(&32).unwrap()[0].size = 500;
        now.0.get_mut(&31).unwrap().push(item(50, "new.tmp", 9, false));
        let (_, _, s) = follow(&before, &now, &[30, 31, 32]);
        assert_eq!((s.created, s.deleted, s.refreshed, s.moved), (1, 1, 1, 0));
    }

    #[test]
    fn a_folder_moves_with_what_is_in_it() {
        let before = drive();
        // docs\deep goes to temp\inner and gets a file there; the order of the folders must not matter.
        let mut now = drive();
        let mut deep = now.take(30, 32);
        deep.name = "inner".into();
        now.0.get_mut(&31).unwrap().push(deep);
        now.0.get_mut(&32).unwrap().push(item(51, "late.txt", 3, false));
        follow(&before, &now, &[30, 31, 32]);
        // The folder it goes to is itself moved into a new one.
        let temp = now.take(5, 31);
        now.0.get_mut(&5).unwrap().push(item(60, "new", 0, true));
        now.0.insert(60, vec![temp]);
        follow(&before, &now, &[5, 30, 31, 32, 60]);
    }

    #[test]
    fn a_deleted_folder_takes_everything_along_and_its_number_is_used_again() {
        let before = drive();
        let mut now = drive();
        now.take(5, 30);
        now.0.remove(&30);
        now.0.remove(&32);
        let (_, _, s) = follow(&before, &now, &[5, 30, 32]);
        assert_eq!(s.deleted, 4);
        now.0.get_mut(&31).unwrap().push(item(30, "other", 0, true));
        now.0.insert(30, vec![item(41, "again.txt", 77, false)]);
        follow(&before, &now, &[5, 30, 31, 32]);
        // The number of a file goes to a folder.
        now.take(31, 43);
        now.0.get_mut(&5).unwrap().push(item(43, "box", 0, true));
        now.0.insert(43, vec![item(70, "in.txt", 4, false)]);
        follow(&before, &now, &[5, 30, 31, 32]);
    }

    #[test]
    fn a_file_with_two_names_counts_once_and_lives_until_both_are_gone() {
        let mut two = drive();
        two.0.get_mut(&31).unwrap().push(item(41, "same.txt", 10, false));
        let one = drive();
        follow(&one, &two, &[31]);
        follow(&two, &one, &[31]);
        for first in [30, 31] {
            let mut left = two.clone();
            left.take(first, 41);
            let (t, links, _) = follow(&two, &left, &[first]);
            assert!(links.is_empty() && t.get(41).is_some());
        }
        // Both names in one folder, and one of them in a folder that is deleted.
        let mut beside = drive();
        beside.0.get_mut(&30).unwrap().push(item(41, "copy.txt", 10, false));
        follow(&drive(), &beside, &[30]);
        follow(&beside, &drive(), &[30]);
        let mut left = two.clone();
        left.take(5, 30);
        left.0.remove(&30);
        left.0.remove(&32);
        follow(&two, &left, &[5, 30, 32]);
        let mut left = two.clone();
        left.take(5, 31);
        left.0.remove(&31);
        follow(&two, &left, &[5, 31]);
    }

    #[test]
    fn a_folder_that_cannot_be_read_stays_as_it_was() {
        let (mut t, mut links) = drive().walk();
        let before = shape(&t.build().tree);
        apply(&mut t, &mut links, &HashSet::from([30, 999]), &|_, _| Listed::Denied, &AtomicBool::new(false)).unwrap();
        assert_eq!(shape(&t.build().tree), before);
        assert!(apply(&mut t, &mut links, &HashSet::from([30]), &|_, _| Listed::Denied, &AtomicBool::new(true)).is_none());
    }

    /// Random changes, one after the other, always end at what a full walk finds.
    #[test]
    fn many_changes_end_where_a_walk_does() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut roll = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n.max(1) as u64) as usize
        };
        let mut now = drive();
        let mut last = 100;
        // Brought up to date again and again, as in real use.
        let (mut kept, mut kept_links) = now.walk();
        for round in 0..3000 {
            let before = now.clone();
            let mut dirty: HashSet<u64> = HashSet::new();
            let used = |d: &Drive| -> HashSet<u64> { d.0.values().flatten().map(|i| i.number).collect() };
            for _ in 0..1 + roll(6) {
                let mut dirs: Vec<u64> = now.0.keys().copied().collect();
                dirs.sort_unstable();
                let at = dirs[roll(dirs.len())];
                dirty.insert(at);
                last += 1;
                let name = format!("n{last}");
                // Often the number of something deleted, as Windows does.
                let in_use = used(&now);
                let free = (100..last).find(|n| !in_use.contains(n));
                let number = free.filter(|_| roll(3) > 0).unwrap_or(last);
                let count = now.0[&at].len();
                match roll(6) {
                    0 => now.0.get_mut(&at).unwrap().push(item(number, &name, roll(1000) as u64, false)),
                    1 => {
                        now.0.get_mut(&at).unwrap().push(item(number, &name, 0, true));
                        now.0.insert(number, Vec::new());
                    }
                    2 if count > 0 => {
                        let i = now.0.get_mut(&at).unwrap().remove(roll(count));
                        let mut out = vec![i];
                        while let Some(i) = out.pop() {
                            if i.is_dir {
                                dirty.insert(i.number);
                                out.extend(now.0.remove(&i.number).unwrap());
                            }
                        }
                    }
                    3 if count > 0 => {
                        // Moves to a folder that is not inside it.
                        let mut i = now.0.get_mut(&at).unwrap().remove(roll(count));
                        let mut inside = vec![i.number];
                        let mut k = 0;
                        while k < inside.len() {
                            inside.extend(now.0.get(&inside[k]).into_iter().flatten().filter(|c| c.is_dir).map(|c| c.number));
                            k += 1;
                        }
                        dirs.retain(|d| !i.is_dir || !inside.contains(d));
                        let to = dirs[roll(dirs.len())];
                        i.name = name.into();
                        now.0.get_mut(&to).unwrap().push(i);
                        dirty.insert(to);
                    }
                    4 if count > 0 => {
                        let i = now.0[&at][roll(count)].clone();
                        if !i.is_dir {
                            let to = dirs[roll(dirs.len())];
                            now.0.get_mut(&to).unwrap().push(Item { name: name.into(), ..i });
                            dirty.insert(to);
                        }
                    }
                    5 if count > 0 && !now.0[&at][0].is_dir => {
                        let gone = now.0[&at][0].number;
                        for (&d, items) in &mut now.0 {
                            let before = items.len();
                            items.retain(|i| i.number != gone);
                            if items.len() < before {
                                dirty.insert(d);
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut dirty: Vec<u64> = dirty.into_iter().collect();
            dirty.sort_unstable();
            println!("round {round}: {dirty:?}");
            let (t, links, _) = follow(&before, &now, &dirty);
            let (want, want_links) = now.walk();
            assert_eq!(names(&t, &links), names(&want, &want_links));
            let list = |p: &str, n: u64| now.list(p, n);
            apply(&mut kept, &mut kept_links, &dirty.iter().copied().collect(), &list, &AtomicBool::new(false)).unwrap();
            assert_eq!(names(&kept, &kept_links), names(&want, &want_links));
        }
    }
}
