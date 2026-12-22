//! The location rules (`rules.txt`) and installed-program folders compiled into one
//! component trie, plus the folder-name rules.

use std::collections::HashMap;

use super::{Label, NO_OWNER};

/// Where the placeholders in `rules.txt` point on this PC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places {
    pub windir: Option<String>,
    pub program_files: Option<String>,
    pub program_files_x86: Option<String>,
    pub program_data: Option<String>,
    pub users: Option<String>,
}

impl Places {
    /// From the environment of this process (`SystemRoot`, `ProgramFiles`, ...). Empty off Windows.
    pub fn this_pc() -> Places {
        if !cfg!(windows) {
            return Places::default();
        }
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let users = var("PUBLIC")
            .or_else(|| var("USERPROFILE"))
            .and_then(|p| std::path::Path::new(&p).parent().map(|u| u.display().to_string()));
        Places {
            windir: var("SystemRoot").or_else(|| var("windir")),
            program_files: var("ProgramW6432").or_else(|| var("ProgramFiles")),
            program_files_x86: var("ProgramFiles(x86)"),
            program_data: var("ProgramData"),
            users,
        }
    }

    /// The usual layout of a Windows installed on `drive` (for tests and as a fallback).
    pub fn standard(drive: char) -> Places {
        let d = |s: &str| Some(format!("{drive}:\\{s}"));
        Places {
            windir: d("Windows"),
            program_files: d("Program Files"),
            program_files_x86: d("Program Files (x86)"),
            program_data: d("ProgramData"),
            users: d("Users"),
        }
    }

    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "windir" => self.windir.as_deref(),
            "programfiles" => self.program_files.as_deref(),
            "programfilesx86" => self.program_files_x86.as_deref(),
            "programdata" => self.program_data.as_deref(),
            "users" => self.users.as_deref(),
            _ => None,
        }
    }
}

/// The built-in rules file.
pub const BUILT_IN: &str = include_str!("rules.txt");

/// Lower-case path components; a leading drive (`C:`) is the first one. Both separators count.
pub fn components(path: &str) -> Vec<String> {
    path.split(['\\', '/']).filter(|c| !c.is_empty() && *c != ".").map(|c| c.to_lowercase()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hit {
    pub label: Label,
    pub owner: u32,
    /// Reached through no `*`: wins over a wildcard rule on the same folder.
    pub exact: bool,
}

#[derive(Debug, Default)]
struct TNode {
    kids: HashMap<Box<str>, u32>,
    star: Option<u32>,
    hit: Option<Hit>,
}

/// Every path rule in one trie, and the name rules in a map.
#[derive(Debug)]
pub struct Rules {
    nodes: Vec<TNode>,
    names: HashMap<Box<str>, Label>,
}

/// A rule line that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadRule {
    pub line: usize,
    pub text: String,
}

impl Rules {
    /// Compiles `text` (the `rules.txt` format). Rules whose placeholder is unknown on this PC are
    /// left out; malformed lines are returned.
    pub fn compile(text: &str, places: &Places) -> (Rules, Vec<BadRule>) {
        let mut rules = Rules { nodes: vec![TNode::default()], names: HashMap::new() };
        let mut bad = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let rest = rest.trim();
            let (Some(label), false) = (Label::from_word(word), rest.is_empty()) else {
                bad.push(BadRule { line: i + 1, text: raw.to_string() });
                continue;
            };
            if let Some(after) = rest.strip_prefix('{') {
                let Some((key, tail)) = after.split_once('}') else {
                    bad.push(BadRule { line: i + 1, text: raw.to_string() });
                    continue;
                };
                if let Some(base) = places.get(key) {
                    rules.add_path(&format!("{base}\\{tail}"), label, NO_OWNER);
                } else if !matches!(key, "windir" | "programfiles" | "programfilesx86" | "programdata" | "users") {
                    bad.push(BadRule { line: i + 1, text: raw.to_string() });
                }
            } else if rest.starts_with(['\\', '/']) {
                rules.add_path(&format!("*{rest}"), label, NO_OWNER);
            } else {
                rules.names.insert(rest.to_lowercase().into(), label);
            }
        }
        (rules, bad)
    }

    /// Adds one absolute path (`*` allowed as a component) with its label and owner.
    pub fn add_path(&mut self, path: &str, label: Label, owner: u32) {
        let comps = components(path);
        if comps.is_empty() {
            return;
        }
        let mut at = 0u32;
        let mut exact = true;
        for c in comps {
            let next = self.nodes.len() as u32;
            if c == "*" {
                exact = false;
                at = match self.nodes[at as usize].star {
                    Some(s) => s,
                    None => {
                        self.nodes.push(TNode::default());
                        self.nodes[at as usize].star = Some(next);
                        next
                    }
                };
            } else {
                let node = &mut self.nodes[at as usize];
                at = *node.kids.entry(c.into_boxed_str()).or_insert(next);
                if at == next {
                    self.nodes.push(TNode::default());
                }
            }
        }
        let slot = &mut self.nodes[at as usize].hit;
        let new = Hit { label, owner, exact };
        // An installed program's folder (it has an owner) wins over a plain rule on the same path;
        // when two programs name the same folder, the first one listed keeps it.
        if slot.is_none_or(|old| old.owner == NO_OWNER) {
            *slot = Some(new);
        }
    }

    pub(crate) fn root(&self) -> u32 {
        0
    }

    /// Positions reached from `from` by one component `lower` (already lower case).
    pub(crate) fn step(&self, from: &[u32], lower: &str, out: &mut Vec<u32>) {
        out.clear();
        for &p in from {
            let n = &self.nodes[p as usize];
            if let Some(&k) = n.kids.get(lower) {
                out.push(k);
            }
            if let Some(s) = n.star {
                out.push(s);
            }
        }
    }

    /// Whether any position can still match something deeper.
    pub(crate) fn live(&self, at: &[u32]) -> bool {
        at.iter().any(|&p| {
            let n = &self.nodes[p as usize];
            !n.kids.is_empty() || n.star.is_some()
        })
    }

    /// The best rule ending at one of `at`: one with an owner, then an exact one.
    pub(crate) fn hit(&self, at: &[u32]) -> Option<Hit> {
        at.iter()
            .filter_map(|&p| self.nodes[p as usize].hit)
            .max_by_key(|h| (h.owner != NO_OWNER, h.exact))
    }

    pub(crate) fn name_rule(&self, lower: &str) -> Option<Label> {
        self.names.get(lower).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_rules_all_parse() {
        let (_, bad) = Rules::compile(BUILT_IN, &Places::standard('C'));
        assert!(bad.is_empty(), "{bad:?}");
        let (_, bad) = Rules::compile(BUILT_IN, &Places::default());
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[test]
    fn bad_lines_are_reported() {
        let (_, bad) = Rules::compile("cache\nfoo \\x\nwindows {nope}\\x\ncache {users", &Places::standard('C'));
        assert_eq!(bad.iter().map(|b| b.line).collect::<Vec<_>>(), [1, 2, 3, 4]);
    }

    #[test]
    fn components_lower_and_split_both_ways() {
        assert_eq!(components(r"C:\Program Files/App\"), ["c:", "program files", "app"]);
        assert!(components("").is_empty());
    }
}
