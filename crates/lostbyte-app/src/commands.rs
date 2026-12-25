//! Commands typed in the search box: a verb and what it acts on, like `delete *.tmp`,
//! `erase old.iso` or `compress *.psd >50mb`. A plain name acts on the highlighted result, a
//! pattern or a size on every file that fits. Everything else typed there is a search.

use lostbyte_core::classify::{Label, Labels};
use lostbyte_core::format;
use lostbyte_core::tree::{NO_PARENT, NodeId, Tree};

use crate::finder;

/// More files than this at once is more likely a slip than a wish.
pub const AT_MOST: usize = 5000;

pub const HINT: &str = "Type a name to find it, or a command: delete, erase, shrink, encode, compress, preview, open, show, copy, scan. For example: delete *.tmp, or compress *.psd >50mb";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Preview,
    Open,
    Explorer,
    Copy,
    CopyName,
    Properties,
    Recycle,
    Erase,
    Shrink,
    Encode,
    Compress,
    Uncompress,
    Scan,
}

/// The words for each verb; the longer ones first, as "delete forever" starts with "delete".
const WORDS: &[(&str, Verb)] = &[
    ("delete permanently", Verb::Erase),
    ("delete forever", Verb::Erase),
    ("copy name", Verb::CopyName),
    ("copy path", Verb::Copy),
    ("show in folder", Verb::Explorer),
    ("permadelete", Verb::Erase),
    ("erase", Verb::Erase),
    ("delete", Verb::Recycle),
    ("remove", Verb::Recycle),
    ("recycle", Verb::Recycle),
    ("trash", Verb::Recycle),
    ("del", Verb::Recycle),
    ("rm", Verb::Recycle),
    ("shrink", Verb::Shrink),
    ("encode", Verb::Encode),
    ("compress", Verb::Compress),
    ("uncompress", Verb::Uncompress),
    ("decompress", Verb::Uncompress),
    ("preview", Verb::Preview),
    ("view", Verb::Preview),
    ("play", Verb::Preview),
    ("open", Verb::Open),
    ("show", Verb::Explorer),
    ("explorer", Verb::Explorer),
    ("copy", Verb::Copy),
    ("properties", Verb::Properties),
    ("props", Verb::Properties),
    ("scan", Verb::Scan),
];

impl Verb {
    /// The right-click menu's action that does the same.
    pub fn action(self) -> &'static str {
        match self {
            Verb::Preview => "preview",
            Verb::Open => "open",
            Verb::Explorer => "explorer",
            Verb::Copy => "copy",
            Verb::CopyName => "name",
            Verb::Properties => "properties",
            Verb::Recycle => "recycle",
            Verb::Erase => "erase",
            Verb::Shrink => "shrink-list",
            Verb::Encode => "encode",
            Verb::Compress => "compress-any",
            Verb::Uncompress => "unpack",
            Verb::Scan => "scan",
        }
    }

    /// "Move {what} to the Recycle Bin".
    fn says(self, what: &str) -> String {
        match self {
            Verb::Preview => format!("Preview {what}"),
            Verb::Open => format!("Open {what}"),
            Verb::Explorer => format!("Show {what} in Explorer"),
            Verb::Copy => format!("Copy the path of {what}"),
            Verb::CopyName => format!("Copy the name of {what}"),
            Verb::Properties => format!("Show the properties of {what}"),
            Verb::Recycle => format!("Move {what} to the Recycle Bin"),
            Verb::Erase => format!("Delete {what} permanently, after a question"),
            Verb::Shrink => format!("Add {what} to the Shrink list"),
            Verb::Encode => format!("Encode {what} now"),
            Verb::Compress => format!("Compress {what} now"),
            Verb::Uncompress => format!("Undo Windows compression of {what}"),
            Verb::Scan => format!("Scan {what}"),
        }
    }
}

/// What a command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `this`: what is selected in the list.
    Selection,
    /// A name or a whole path: one of the results.
    One(String),
    /// Every file that fits the pattern (lowercase; empty for any name) and the sizes.
    All { pattern: String, over: Option<u64>, under: Option<u64> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub verb: Verb,
    pub target: Target,
}

/// The command in `text`, or `None` when it is a search: no verb, a verb with nothing after it,
/// or anything in quotes.
pub fn parse(text: &str) -> Option<Command> {
    let text = text.trim();
    let (verb, rest) = WORDS.iter().find_map(|&(word, verb)| {
        let head = text.get(..word.len())?;
        let rest = &text[word.len()..];
        (head.eq_ignore_ascii_case(word) && rest.starts_with(char::is_whitespace)).then_some((verb, rest.trim()))
    })?;
    if rest.is_empty() {
        return None;
    }
    if ["this", "selected", "selection"].iter().any(|w| rest.eq_ignore_ascii_case(w)) {
        return Some(Command { verb, target: Target::Selection });
    }
    // A name in quotes is taken as it is; sizes may follow it.
    let (quoted, mut rest) = match rest.strip_prefix('"').and_then(|r| r.split_once('"')) {
        Some((name, after)) => (Some(name), after),
        None => (None, rest),
    };
    let (mut over, mut under, mut name) = (None::<u64>, None::<u64>, String::new());
    while !rest.is_empty() {
        // One word with the spaces before it, which belong to the name as they are.
        let start = rest.find(|c: char| !c.is_whitespace()).unwrap_or(rest.len());
        let end = rest[start..].find(char::is_whitespace).map_or(rest.len(), |at| start + at);
        let word = &rest[start..end];
        let limit = word.chars().next().filter(|c| matches!(c, '>' | '<')).and_then(|sign| Some((sign, size(&rest[start + 1..])?)));
        if let Some((sign, (b, len))) = limit {
            // Of two limits the same way, a file must fit both.
            if sign == '>' {
                over = Some(over.map_or(b, |o| o.max(b)));
            } else {
                under = Some(under.map_or(b, |u| u.min(b)));
            }
            rest = &rest[start + 1 + len..];
            continue;
        }
        name.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    let name = match quoted {
        Some(q) if name.trim().is_empty() => q,
        // Something else follows the quotes.
        Some(_) => return None,
        None => name.trim().trim_matches('"'),
    };
    let many = over.is_some() || under.is_some() || name.contains(['*', '?']);
    let target = if many {
        // A name without a pattern next to a size may be anywhere in the file's name.
        let pattern = if name.is_empty() || name.contains(['*', '?']) { name.to_string() } else { format!("*{name}*") };
        Target::All { pattern: pattern.to_lowercase(), over, under }
    } else {
        Target::One(name.to_string())
    };
    Some(Command { verb, target })
}

/// The size `text` starts with, as "50mb" or with spaces like " 1.5 GB", and how long it is.
fn size(text: &str) -> Option<(u64, usize)> {
    // The next word of `text` after `from`: where it starts and ends.
    let word = |from: usize| {
        let start = text[from..].find(|c: char| !c.is_whitespace()).map_or(text.len(), |at| from + at);
        let end = text[start..].find(char::is_whitespace).map_or(text.len(), |at| start + at);
        (start, end)
    };
    let (start, end) = word(0);
    let number = &text[start..end];
    let (unit, unit_end) = word(end);
    let unit = &text[unit..unit_end];
    if number.chars().all(|c| c.is_ascii_digit() || c == '.')
        && unit.starts_with(|c: char| c.is_ascii_alphabetic())
        && let Some(b) = bytes(&format!("{number}{unit}"))
    {
        return Some((b, unit_end));
    }
    Some((bytes(number)?, end))
}

/// "50mb", "1.5GB", "700k" or plain bytes.
fn bytes(text: &str) -> Option<u64> {
    let text = text.to_ascii_lowercase();
    let digits = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let unit: u64 = match &text[digits..] {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    let n: f64 = text[..digits].parse().ok()?;
    Some((n * unit as f64) as u64)
}

/// `name` fits `pattern`, where `*` is any text and `?` any one character. Both lowercase.
fn fits(name: &str, pattern: &str) -> bool {
    let (name, pattern): (Vec<char>, Vec<char>) = (name.chars().collect(), pattern.chars().collect());
    let (mut n, mut p, mut star) = (0, 0, None);
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if let Some((at, from)) = star {
            // The last star takes one character more.
            star = Some((at, from + 1));
            p = at + 1;
            n = from + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// What a command found, and what to say about it above the results.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub ids: Vec<NodeId>,
    /// The command acts on all of them, not on the highlighted one.
    pub all: bool,
    pub note: String,
}

/// Looks up what `cmd` acts on. `selected`: the list's selection.
pub fn look(tree: &Tree, labels: &Labels, cmd: &Command, selected: Vec<NodeId>, show_hidden: bool) -> Found {
    let none = |note: String| Found { note, ..Found::default() };
    // A drive, or the whole scan, is never deleted.
    let deletes = matches!(cmd.verb, Verb::Recycle | Verb::Erase);
    let allowed = |id: &NodeId| !deletes || (*id != tree.root() && tree.path_buf(*id).parent().is_some());
    match &cmd.target {
        Target::Selection if selected.is_empty() => none("Nothing is selected in the list.".into()),
        Target::Selection if !selected.iter().all(allowed) => none("A drive or the whole scan cannot be deleted.".into()),
        Target::Selection => {
            let what = if selected.len() == 1 { "the selected item".into() } else { format!("the {} selected items", selected.len()) };
            Found { ids: selected, all: true, note: format!("Enter: {}.", cmd.verb.says(&what)) }
        }
        Target::One(name) => {
            let ids: Vec<NodeId> = one(tree, name, show_hidden).into_iter().filter(allowed).collect();
            if ids.is_empty() {
                return none(format!("Nothing in this scan is called “{name}”."));
            }
            let choose = if ids.len() > 1 { " ↑ and ↓ choose another." } else { "" };
            Found { ids, all: false, note: format!("Enter: {}.{choose}", cmd.verb.says("the highlighted item")) }
        }
        Target::All { pattern, over, under } => {
            if over.is_none() && under.is_none() && pattern.chars().all(|c| matches!(c, '*' | '?' | '.')) {
                return none("That means every file. Say which ones, for example *.tmp or >1gb.".into());
            }
            let labelled = labels.fits(tree);
            let ids = finder::biggest_where(tree, AT_MOST + 1, show_hidden, |id, n| {
                !n.is_dir
                    && over.is_none_or(|b| n.size > b)
                    && under.is_none_or(|b| n.size < b)
                    && (pattern.is_empty() || tree.with_name(id, |name| fits(&name.to_lowercase(), pattern)))
                    // Parts of Windows are never swept up by a pattern.
                    && !(labelled && labels.label(tree, id) == Label::Windows)
            });
            if ids.is_empty() {
                return none("No file in this scan fits that. Files of Windows itself are left out.".into());
            }
            if ids.len() > AT_MOST {
                return none(format!("More than {} files fit that. Narrow it down.", format::count(AT_MOST as u64)));
            }
            let size = ids.iter().map(|&id| tree.node(id).size).sum();
            let files = if ids.len() == 1 { "file" } else { "files" };
            let what = format!("{} {files} ({})", format::count(ids.len() as u64), format::bytes(size));
            Found { ids, all: true, note: format!("Enter: {}.", cmd.verb.says(&what)) }
        }
    }
}

/// Results for a name or a whole path: what is called exactly that comes first.
fn one(tree: &Tree, name: &str, show_hidden: bool) -> Vec<NodeId> {
    if name.contains(['\\', '/']) {
        let path = std::path::PathBuf::from(name.replace('/', "\\"));
        return lostbyte_core::deleted::locate(tree, &[path]).into_iter().filter(|&id| tree.node(id).parent != NO_PARENT).collect();
    }
    let lower = name.to_lowercase();
    let is = |id: NodeId| tree.with_name(id, |n| n.to_lowercase() == lower);
    let mut ids = finder::biggest_where(tree, finder::MATCHES, show_hidden, |id, n| n.parent != NO_PARENT && is(id));
    for id in finder::search(tree, name, finder::MATCHES, show_hidden) {
        if ids.len() < finder::MATCHES && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::tests::entry;

    fn all(pattern: &str, over: Option<u64>, under: Option<u64>) -> Target {
        Target::All { pattern: pattern.into(), over, under }
    }

    #[test]
    fn commands_and_searches() {
        let is = |text: &str, verb: Verb, target: Target| assert_eq!(parse(text), Some(Command { verb, target }), "{text}");
        is("delete old.iso", Verb::Recycle, Target::One("old.iso".into()));
        is("  DELETE  My File.txt ", Verb::Recycle, Target::One("My File.txt".into()));
        is("delete forever old.iso", Verb::Erase, Target::One("old.iso".into()));
        is("erase *.TMP", Verb::Erase, all("*.tmp", None, None));
        is("compress *.psd >50mb", Verb::Compress, all("*.psd", Some(50 << 20), None));
        is("encode holiday >1.5gb <4gb", Verb::Encode, all("*holiday*", Some(3 << 29), Some(4 << 30)));
        is("erase \"my  notes.txt\"", Verb::Erase, Target::One("my  notes.txt".into()));
        is("erase my  notes.txt", Verb::Erase, Target::One("my  notes.txt".into()));
        is("delete \"old  *\" >1kb", Verb::Recycle, all("old  *", Some(1 << 10), None));
        is("delete >1gb", Verb::Recycle, all("", Some(1 << 30), None));
        // Sizes as people write them: ">1 gb" must not mean "over one byte, with gb in the name".
        is("delete >1 gb", Verb::Recycle, all("", Some(1 << 30), None));
        is("delete *.iso > 1.5 GB", Verb::Recycle, all("*.iso", Some(3 << 29), None));
        is("erase > 50mb < 2 gb *.mp4", Verb::Erase, all("*.mp4", Some(50 << 20), Some(2 << 30)));
        is("delete >5 b notes", Verb::Recycle, all("*notes*", Some(5), None));
        is("delete >100 notes", Verb::Recycle, all("*notes*", Some(100), None));
        is("delete this", Verb::Recycle, Target::Selection);
        is("copy name a.txt", Verb::CopyName, Target::One("a.txt".into()));
        for search in ["delete", "delete ", "deleted files", "openssl", "holiday", "\"delete notes\"", "", "ünder"] {
            assert_eq!(parse(search), None, "{search}");
        }
    }

    /// Puts commands together from every choice of up to four words and checks what comes out
    /// against what the words say.
    #[test]
    fn every_mix_of_names_and_limits() {
        const KB: u64 = 1 << 10;
        // As typed, the limit it is (over?, bytes), or the name it is.
        type Word = (&'static str, Option<(bool, u64)>);
        const WORDS: [Word; 13] = [
            (">1kb", Some((true, KB))),
            (">1 KB", Some((true, KB))),
            ("> 2kb", Some((true, 2 * KB))),
            (">  1.5  kb", Some((true, KB + 512))),
            (">3", Some((true, 3))),
            ("<4kb", Some((false, 4 * KB))),
            ("< 5 b", Some((false, 5))),
            ("<1 gb", Some((false, 1 << 30))),
            ("a", None),
            ("*.Tmp", None),
            ("x?.log", None),
            // Not sizes: they stay in the name, which then fits no file (no name holds < or >).
            (">1xb", None),
            ("<1.2.3kb", None),
        ];
        let mut cases = 0;
        let mut check = |words: &[Word]| {
            cases += 1;
            // "> 3" followed by a name could only be told apart by its unit: none of the names is one.
            let text = format!("erase {}", words.iter().map(|w| w.0).collect::<Vec<_>>().join(" "));
            let limits: Vec<(bool, u64)> = words.iter().filter_map(|w| w.1).collect();
            let name = words.iter().filter(|w| w.1.is_none()).map(|w| w.0).collect::<Vec<_>>().join(" ");
            let cmd = parse(&text).unwrap();
            assert_eq!(cmd.verb, Verb::Erase);
            match cmd.target {
                Target::One(one) => assert_eq!((one, limits.len(), name.contains(['*', '?'])), (name, 0, false), "{text}"),
                Target::All { pattern, over, under } => {
                    assert!(!limits.is_empty() || name.contains(['*', '?']), "{text}");
                    let plain = pattern.trim_matches('*');
                    assert!(pattern == name.to_lowercase() || plain == name.to_lowercase(), "{text}: {pattern}");
                    // A file of any size is taken exactly when it fits every limit.
                    for size in [0, 1, 3, 4, 5, 6, KB, KB + 1, KB + 512, KB + 513, 2 * KB, 2 * KB + 1, 4 * KB - 1, 4 * KB, 1 << 30, u64::MAX] {
                        let taken = over.is_none_or(|b| size > b) && under.is_none_or(|b| size < b);
                        let wanted = limits.iter().all(|&(more, b)| if more { size > b } else { size < b });
                        assert_eq!(taken, wanted, "{text}: a file of {size}");
                    }
                }
                Target::Selection => panic!("{text}"),
            }
        };
        for a in WORDS {
            check(&[a]);
            for b in WORDS {
                check(&[a, b]);
                for c in WORDS {
                    check(&[a, b, c]);
                    for d in WORDS {
                        check(&[a, b, c, d]);
                    }
                }
            }
        }
        assert_eq!(cases, 13 + 13 * 13 + 13 * 13 * 13 + 13 * 13 * 13 * 13);
    }

    /// Every whole size a person can type, in every unit, is exactly that many bytes.
    #[test]
    fn whole_sizes_are_exact() {
        for (unit, shift) in [("", 0), ("b", 0), ("k", 10), ("kb", 10), ("m", 20), ("mb", 20), ("g", 30), ("gb", 30), ("t", 40), ("tb", 40)] {
            for n in 0..=10_000u64 {
                assert_eq!(bytes(&format!("{n}{unit}")), Some(n << shift), "{n}{unit}");
            }
        }
    }

    /// Whatever is typed, a drive or the whole scan is never among what a delete acts on, and a
    /// pattern never takes a folder, a hidden file or one that does not fit.
    #[test]
    fn no_delete_reaches_a_drive() {
        let e = entry;
        let drive = |name: &str| {
            Tree::build(
                vec![
                    e(name, NO_PARENT, 0, true, false),
                    e("a.tmp", 0, 10, false, false),
                    e("c", 0, 0, true, false),
                    e("c.tmp", 2, 2000, false, false),
                    e("h.tmp", 2, 3000, false, true),
                    e("d.tmp", 0, 0, true, false),
                ],
                0,
            )
        };
        let trees = [drive(r"C:\"), Tree::combine(r"C:\; D:\", vec![drive(r"C:\"), drive(r"D:\")])];
        let names = ["c", "c:", r"c:\", "c:/", "C", "d:", ":", r"\", "/", ";", r"C:\; D:\", "*", "?", "??", "???", "*:*", "c*", "*.tmp", "c:*", "this", "\"c:\"", "\"*\""];
        for t in &trees {
            let drives: Vec<NodeId> = (0..t.len() as NodeId).filter(|&id| id == t.root() || t.path_buf(id).parent().is_none()).collect();
            assert!(!drives.is_empty());
            for word in ["delete", "erase", "del", "rm", "remove", "trash", "recycle", "delete forever", "delete permanently", "permadelete"] {
                for name in names {
                    for limit in ["", " >0", " <1gb", " >100", " >100 <2500"] {
                        for hidden in [false, true] {
                            for selected in std::iter::once(Vec::new()).chain((0..t.len() as NodeId).map(|id| vec![id, 1])) {
                                let text = format!("{word} {name}{limit}");
                                let Some(cmd) = parse(&text) else { continue };
                                let found = look(t, &Labels::default(), &cmd, selected, hidden);
                                assert!(!found.ids.iter().any(|id| drives.contains(id)), "{text}: {found:?}");
                                if matches!(cmd.target, Target::All { .. }) {
                                    for &id in &found.ids {
                                        let n = t.node(id);
                                        assert!(!n.is_dir && (hidden || !n.hidden), "{text}");
                                        assert!(!limit.contains(">100") || n.size > 100, "{text}");
                                        assert!(!limit.contains("<2500") || n.size < 2500, "{text}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn patterns() {
        for (name, pattern) in [("a.tmp", "*.tmp"), ("a.tmp", "?.tmp"), ("aab.x", "*ab*"), ("ab", "ab**"), ("é.tmp", "?.tmp")] {
            assert!(fits(name, pattern), "{name} {pattern}");
        }
        for (name, pattern) in [("a.tmpx", "*.tmp"), ("ab.tmp", "?.tmp"), ("", "?"), ("abc", "ab")] {
            assert!(!fits(name, pattern), "{name} {pattern}");
        }
    }

    #[test]
    fn a_drive_of_an_all_drives_scan_is_not_deleted() {
        let e = entry;
        let drive = |name: &str| Tree::build(vec![e(name, NO_PARENT, 0, true, false), e("a.txt", 0, 10, false, false)], 0);
        let t = Tree::combine(r"C:\; D:\", vec![drive(r"C:\"), drive(r"D:\")]);
        let ids = |text: &str| look(&t, &Labels::default(), &parse(text).unwrap(), Vec::new(), false).ids;
        assert!(ids("erase C:").is_empty());
        assert_eq!(ids("copy C:").len(), 1);
        assert_eq!(ids("erase a.txt").len(), 2);
    }

    fn tree() -> Tree {
        let e = entry;
        Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true, false),
                e("notes.txt", 0, 10, false, false),
                e("my notes.txt", 0, 900, false, false),
                e("a.tmp", 0, 5 << 20, false, false),
                e("b.tmp", 0, 1 << 20, false, false),
                e("c.tmp", 0, 7 << 20, false, true),
                e("d.tmp", 0, 0, true, false),
            ],
            0,
        )
    }

    fn found(text: &str) -> (Vec<String>, bool, String) {
        let t = tree();
        let f = look(&t, &Labels::default(), &parse(text).unwrap(), Vec::new(), false);
        (f.ids.iter().map(|&id| t.name(id).to_string()).collect(), f.all, f.note)
    }

    #[test]
    fn a_name_acts_on_one_and_the_exact_name_comes_first() {
        let (names, all, note) = found("delete notes.txt");
        assert_eq!((names, all), (vec!["notes.txt".to_string(), "my notes.txt".into()], false));
        assert!(note.starts_with("Enter: Move the highlighted item to the Recycle Bin."), "{note}");
        assert_eq!(found(r"delete C:\a.tmp").0, ["a.tmp"]);
        assert!(found(r"delete C:\").0.is_empty(), "never the drive itself");
    }

    #[test]
    fn a_pattern_acts_on_all_shown_files_but_never_on_everything() {
        let (names, all, note) = found("erase *.tmp");
        assert_eq!((names, all), (vec!["a.tmp".to_string(), "b.tmp".into()], true), "no hidden file, no folder");
        assert_eq!(note, "Enter: Delete 2 files (6.0 MB) permanently, after a question.");
        assert_eq!(found("delete *.tmp >2mb").0, ["a.tmp"]);
        for everything in ["delete *", "erase *.*", "erase **"] {
            assert!(found(everything).0.is_empty(), "{everything}");
        }
        assert_eq!(found("delete this").2, "Nothing is selected in the list.");
        let t = tree();
        let this = |text: &str, id| look(&t, &Labels::default(), &parse(text).unwrap(), vec![id], false);
        assert_eq!(this("delete this", 0), Found { note: "A drive or the whole scan cannot be deleted.".into(), ..Found::default() });
        assert_eq!(this("copy this", 0).ids, [0]);
        assert_eq!(this("erase this", 1).ids, [1]);
    }
}
