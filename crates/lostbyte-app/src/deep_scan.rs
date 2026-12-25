//! Deep scan in the app: the "What is this?" line for the selected item, the warning the
//! delete dialog shows, and running a program's own uninstaller. The labels themselves come
//! from `lostbyte_core::classify`.

use lostbyte_core::classify::runtimes::{Breaks, Probe, what_breaks};
use lostbyte_core::classify::{Fix, Info, Label, Labels};
use lostbyte_core::tree::{NodeId, Tree};

use crate::temp_files_view::Warning;

/// What the Analyze bar shows about one item.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    pub tag: String,
    /// Label number for the tag color (0 = none).
    pub tag_kind: i32,
    pub what: String,
    /// "Used by" lines for a shared tool, worked out now.
    pub breaks: String,
    /// The owner's name and uninstall command, when it can be uninstalled.
    pub uninstall: Option<(String, String)>,
    pub fix: Option<Fix>,
}

fn breaks_text(b: &Breaks) -> String {
    let mut lines: Vec<String> = b.items.clone();
    if let Some(n) = &b.note {
        lines.push(n.clone());
    }
    lines.join("\n")
}

/// Fast description without probing disk/registry; returns `(selection, needs_breaks)`.
pub fn selection_fast(tree: &Tree, labels: &Labels, id: NodeId) -> (Selection, bool) {
    if !labels.fits(tree) {
        return (Selection::default(), false);
    }
    let info = labels.describe(tree, id);
    let needs_breaks = info.label == Label::Runtime;
    (from_info(&info, String::new()), needs_breaks)
}

/// Computes the "Used by" lines for a shared tool (reads `pyvenv.cfg`, PATH, etc. — run off UI thread).
pub fn breaks_for(tree: &Tree, labels: &Labels, id: NodeId) -> String {
    if !labels.fits(tree) {
        return String::new();
    }
    Probe::this_pc(|p| what_breaks(tree, labels, id, p))
        .map(|b| breaks_text(&b))
        .unwrap_or_default()
}

/// The item's description, plus for a shared tool what uses it.
#[cfg(test)]
pub fn selection(tree: &Tree, labels: &Labels, id: NodeId) -> Selection {
    let (mut sel, needs_breaks) = selection_fast(tree, labels, id);
    if needs_breaks {
        sel.breaks = breaks_for(tree, labels, id);
    }
    sel
}

pub fn from_info(info: &Info, breaks: String) -> Selection {
    let tag = match &info.owner {
        Some(o) if o.kind == lostbyte_core::classify::OwnerKind::Game => "Game",
        _ => info.label.tag(),
    };
    Selection {
        tag: tag.to_string(),
        tag_kind: if info.label == Label::Unknown { 0 } else { info.label as i32 },
        what: format!("{}. {}", info.title, info.detail),
        breaks,
        uninstall: info.owner.as_ref().filter(|_| info.label == Label::Program).and_then(|o| o.uninstall.clone().map(|u| (o.name.clone(), u))),
        fix: info.settings,
    }
}

/// Whether anything inside folder `id` (itself included) is labelled `label`.
fn holds(tree: &Tree, labels: &Labels, id: NodeId, label: Label) -> bool {
    let mut stack = vec![id];
    while let Some(d) = stack.pop() {
        if labels.label(tree, d) == label {
            return true;
        }
        stack.extend(tree.children(d).filter(|&c| tree.node(c).is_dir));
    }
    false
}

/// The warning the delete dialog shows for `id`, or `None` when nothing needs it.
pub fn warning(tree: &Tree, labels: &Labels, id: NodeId) -> Option<Warning> {
    if !labels.fits(tree) {
        return None;
    }
    let info = labels.describe(tree, id);
    let is_dir = tree.node(id).is_dir;
    if info.label == Label::Windows || (is_dir && holds(tree, labels, id, Label::Windows)) {
        let inside = if info.label == Label::Windows { "This is part of Windows." } else { "This folder holds parts of Windows." };
        let extra = match info.settings {
            Some(Fix::PageFile) => " Windows makes the page file again at startup; set its size in Performance Options instead.",
            Some(Fix::Storage) => " Windows removes it safely in Settings > System > Storage > Temporary files.",
            None => "",
        };
        return Some(Warning {
            text: format!("{inside} Deleting it can stop Windows or its apps from working, or from starting at all. Only go on if you know exactly what it is.{extra}"),
            danger: true,
            ack: "I understand this can break Windows".into(),
        });
    }
    match info.label {
        Label::Runtime => {
            let b = Probe::this_pc(|p| what_breaks(tree, labels, id, p));
            let tool = info.owner.as_ref().map_or("this tool", |o| o.name.as_str());
            let list = b.as_ref().map(breaks_text).unwrap_or_default();
            Some(Warning {
                text: format!("{tool} is a shared tool. Deleting it can break what uses it:\n{list}"),
                danger: false,
                ack: String::new(),
            })
        }
        Label::Program => {
            let o = info.owner.as_ref()?;
            let how = if o.uninstall.is_some() { " Use Uninstall in Analyze instead, so Windows forgets it cleanly." } else { "" };
            Some(Warning {
                text: format!("This is part of {}. Deleting it leaves {} broken.{how}", o.name, o.name),
                danger: false,
                ack: String::new(),
            })
        }
        _ => None,
    }
}

/// Splits an uninstall command line into the program and its arguments: a quoted program,
/// a path up to `.exe`, or the first word. A link (`steam://...`) is the program itself.
pub fn split_command(cmd: &str) -> (String, String) {
    let cmd = cmd.trim();
    if cmd.contains("://") && !cmd.contains(' ') {
        return (cmd.to_string(), String::new());
    }
    if let Some(rest) = cmd.strip_prefix('"')
        && let Some(end) = rest.find('"')
    {
        return (rest[..end].to_string(), rest[end + 1..].trim().to_string());
    }
    let lower = cmd.to_ascii_lowercase();
    if let Some(at) = lower.find(".exe")
        && lower[at + 4..].chars().next().is_none_or(char::is_whitespace)
    {
        return (cmd[..at + 4].to_string(), cmd[at + 4..].trim().to_string());
    }
    match cmd.split_once(char::is_whitespace) {
        Some((a, b)) => (a.to_string(), b.trim().to_string()),
        None => (cmd.to_string(), String::new()),
    }
}

/// Opens a program, settings page or link through the shell (which asks for administrator
/// rights when the program needs them).
#[cfg(windows)]
pub fn shell_open(file: &str, args: &str) -> std::io::Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (verb, file_w, args_w) = (w("open"), w(file), w(args));
    // SAFETY: all strings are NUL-terminated and live across the call.
    let h = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            if args.is_empty() { std::ptr::null() } else { args_w.as_ptr() },
            std::ptr::null(),
            1,
        )
    };
    if h as isize > 32 { Ok(()) } else { Err(std::io::Error::other(format!("Windows could not start {file} (code {})", h as isize))) }
}

#[cfg(not(windows))]
pub fn shell_open(file: &str, _args: &str) -> std::io::Result<()> {
    Err(std::io::Error::other(format!("opening {file} is only supported on Windows")))
}

/// Opens Windows' Properties window of a file or folder.
#[cfg(windows)]
pub fn show_properties(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHOP_FILEPATH, SHObjectProperties};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated; no owner window and no page name are given.
    let shown = unsafe { SHObjectProperties(std::ptr::null_mut(), SHOP_FILEPATH as u32, wide.as_ptr(), std::ptr::null()) };
    if shown != 0 { Ok(()) } else { Err(std::io::Error::other(format!("Windows could not show the properties of {}", path.display()))) }
}

#[cfg(not(windows))]
pub fn show_properties(_path: &std::path::Path) -> std::io::Result<()> {
    Err(std::io::Error::other("properties are only supported on Windows"))
}

/// Starts a program's own uninstaller.
pub fn run_uninstaller(cmd: &str) -> std::io::Result<()> {
    let (file, args) = split_command(cmd);
    shell_open(&file, &args)
}

/// Opens the Windows page that frees the space properly.
pub fn open_fix(fix: Fix) -> std::io::Result<()> {
    match fix {
        Fix::PageFile => shell_open("SystemPropertiesPerformance.exe", ""),
        Fix::Storage => shell_open("ms-settings:storagesense", ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::classify::{Context, Installed, Places, label_tree};
    use lostbyte_core::tree::{NO_PARENT, RawEntry};
    use std::path::PathBuf;

    fn e(name: &str, parent: u32, size: u64, is_dir: bool) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified: 0 }
    }

    fn sample() -> (Tree, Labels) {
        let t = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true),
                e("Windows", 0, 0, true),
                e("x.dll", 1, 10, false),
                e("Program Files", 0, 0, true),
                e("Acme", 3, 0, true),
                e("acme.exe", 4, 10, false),
                e("ProgramData", 0, 0, true),
                e("Microsoft", 6, 0, true),
                e("a", 7, 1, false),
                e("Data", 0, 0, true),
                e("b.txt", 9, 1, false),
            ],
            0,
        );
        let ctx = Context {
            places: Places::standard('C'),
            installed: vec![Installed {
                name: "Acme".into(),
                publisher: String::new(),
                location: PathBuf::from(r"C:\Program Files\Acme"),
                uninstall: Some(r#""C:\Program Files\Acme\unins000.exe" /x"#.into()),
                game: false,
                source: "Windows",
            }],
        };
        let l = label_tree(&t, &ctx);
        (t, l)
    }

    fn id(t: &Tree, name: &str) -> NodeId {
        (0..t.len() as u32).find(|&i| t.name(i) == name).unwrap()
    }

    #[test]
    fn windows_items_and_folders_holding_them_get_the_strong_warning() {
        let (t, l) = sample();
        let w = warning(&t, &l, id(&t, "Windows")).unwrap();
        assert!(w.danger && !w.ack.is_empty());
        let w = warning(&t, &l, id(&t, "ProgramData")).unwrap();
        assert!(w.danger && w.text.contains("holds parts of Windows"), "{}", w.text);
        assert!(warning(&t, &l, id(&t, "Data")).is_none());
        let w = warning(&t, &l, id(&t, "Acme")).unwrap();
        assert!(!w.danger && w.text.contains("Uninstall"));
    }

    #[test]
    fn selection_offers_uninstall_for_programs() {
        let (t, l) = sample();
        let s = selection(&t, &l, id(&t, "acme.exe"));
        assert_eq!(s.tag, "Program");
        assert!(s.what.starts_with("Part of Acme."), "{}", s.what);
        assert_eq!(s.uninstall.unwrap().0, "Acme");
        assert!(selection(&t, &l, id(&t, "Windows")).uninstall.is_none());
        assert_eq!(selection(&t, &l, id(&t, "b.txt")).tag_kind, 0);
    }

    #[test]
    fn uninstall_commands_split_into_program_and_arguments() {
        assert_eq!(split_command(r#""C:\A B\u.exe" /S"#), (r"C:\A B\u.exe".into(), "/S".into()));
        assert_eq!(split_command(r"C:\A B\uninstall.exe --x=1"), (r"C:\A B\uninstall.exe".into(), "--x=1".into()));
        assert_eq!(split_command("MsiExec.exe /X{123}"), ("MsiExec.exe".into(), "/X{123}".into()));
        assert_eq!(split_command("steam://uninstall/42"), ("steam://uninstall/42".into(), String::new()));
        assert_eq!(split_command(r"C:\x\un.exe"), (r"C:\x\un.exe".into(), String::new()));
    }
}
