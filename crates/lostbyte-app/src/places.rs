//! The Analyze scan picker: what its list offers (All drives, each drive, saved folders) and how
//! the typed text becomes the places to scan.

use std::path::{Path, PathBuf};

use lostbyte_core::format;
use lostbyte_core::space::{DriveKind, Volume};

pub const ALL_DRIVES: &str = "All drives";
pub const MAX_SAVED: usize = 10;

#[derive(Clone, Debug, PartialEq)]
pub enum Pick {
    AllDrives,
    Drive(PathBuf),
    Folder(String),
    Choose,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub title: String,
    pub detail: String,
    pub pick: Pick,
}

impl Entry {
    pub fn value(&self) -> String {
        match &self.pick {
            Pick::AllDrives => ALL_DRIVES.into(),
            Pick::Drive(p) => p.display().to_string(),
            Pick::Folder(f) => f.clone(),
            Pick::Choose => String::new(),
        }
    }
}

pub fn is_all_drives(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case(ALL_DRIVES)
}

/// Drives "All drives" scans: local and removable ones with readable space. Network shares and
/// discs are left out (slow, or not part of this PC), but stay in the list to pick one by one.
pub fn all_drive_roots(vols: &[Volume]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vols
        .iter()
        .filter(|v| v.space.is_some_and(|s| s.total > 0))
        .filter(|v| !matches!(v.kind, DriveKind::Network | DriveKind::CdRom))
        .map(|v| v.root.clone())
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// The typed text with every "All drives" part replaced by the drive roots, joined with `; `.
/// `drives` is only called when the text asks for all drives.
pub fn expand(text: &str, drives: impl FnOnce() -> Vec<PathBuf>) -> String {
    let parts = lostbyte_core::scan::place_texts(text);
    if !parts.iter().any(|p| is_all_drives(p)) {
        return parts.iter().map(|p| lostbyte_core::scan::whole_drive(p)).collect::<Vec<_>>().join("; ");
    }
    let mut drives = Some(drives);
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        let more = if is_all_drives(p) {
            drives.take().map(|f| f()).unwrap_or_default().iter().map(|r| r.display().to_string()).collect()
        } else {
            vec![lostbyte_core::scan::whole_drive(p).into_owned()]
        };
        for m in more {
            if !out.iter().any(|o| same_place(o, &m)) {
                out.push(m);
            }
        }
    }
    out.join("; ")
}

/// Several places for the title: "C: and D:". Empty for a single one.
pub fn in_words(text: &str) -> String {
    let all: Vec<&str> = lostbyte_core::scan::place_texts(text).into_iter().map(|p| p.trim_end_matches(['\\', '/'])).filter(|p| !p.is_empty()).collect();
    match all.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => String::new(),
    }
}

fn same_place(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

fn drive_name(v: &Volume) -> String {
    if !v.label.is_empty() {
        return v.label.clone();
    }
    match v.kind {
        DriveKind::Network => "Network drive",
        DriveKind::Removable => "Removable drive",
        DriveKind::CdRom => "CD/DVD drive",
        DriveKind::RamDisk => "RAM disk",
        _ => "Local disk",
    }
    .into()
}

fn space_text(v: &Volume) -> String {
    match v.space {
        Some(s) if s.total > 0 => format!("{} free of {}", format::bytes(s.free), format::bytes(s.total)),
        _ => String::new(),
    }
}

/// The picker's list: All drives, each drive (label and size), saved folders, Choose a folder….
pub fn entries(vols: &[Volume], saved: &[String]) -> Vec<Entry> {
    let mut drives: Vec<&Volume> = vols.iter().filter(|v| v.space.is_some_and(|s| s.total > 0)).collect();
    drives.sort_by_key(|v| (matches!(v.kind, DriveKind::Network), v.root.clone()));
    let all = all_drive_roots(vols);
    let (total, free) = vols
        .iter()
        .filter(|v| all.contains(&v.root))
        .filter_map(|v| v.space)
        .fold((0u64, 0u64), |(t, f), s| (t + s.total, f + s.free));
    let mut out = vec![Entry {
        title: ALL_DRIVES.into(),
        detail: match all.len() {
            0 => "No drives found yet".into(),
            n => format!(
                "{} {} · {} free of {}",
                n,
                if n == 1 { "drive" } else { "drives" },
                format::bytes(free),
                format::bytes(total)
            ),
        },
        pick: Pick::AllDrives,
    }];
    out.extend(drives.into_iter().map(|v| Entry {
        title: format!("{}  {}", v.root.display(), drive_name(v)),
        detail: space_text(v),
        pick: Pick::Drive(v.root.clone()),
    }));
    out.extend(saved.iter().map(|f| Entry {
        title: folder_title(f),
        detail: f.clone(),
        pick: Pick::Folder(f.clone()),
    }));
    out.push(Entry { title: "Choose a folder…".into(), detail: String::new(), pick: Pick::Choose });
    out
}

fn folder_title(f: &str) -> String {
    Path::new(f)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| f.to_string())
}

/// `saved` with `folder` first, without a second copy, at most [`MAX_SAVED`] long.
pub fn remember(saved: &[String], folder: &str) -> Vec<String> {
    let folder = folder.trim();
    let mut out = vec![folder.to_string()];
    out.extend(saved.iter().filter(|s| !same_place(s, folder)).cloned());
    out.truncate(MAX_SAVED);
    out
}

pub fn forget(saved: &[String], folder: &str) -> Vec<String> {
    saved.iter().filter(|s| !same_place(s, folder)).cloned().collect()
}

/// Drive letters present now, one bit per letter (A = bit 0). Cheap: no disk is touched, so it
/// can be polled to notice a USB drive coming or going.
#[cfg(windows)]
pub fn drive_mask() -> u32 {
    // SAFETY: no arguments; returns a bit mask.
    unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() }
}

#[cfg(not(windows))]
pub fn drive_mask() -> u32 {
    std::fs::read_to_string("/proc/self/mounts").map_or(0, |t| {
        t.lines().fold(0u32, |h, l| h.rotate_left(5) ^ l.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b.into())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::space::VolumeSpace;

    fn vol(root: &str, label: &str, kind: DriveKind, total: u64) -> Volume {
        Volume {
            root: PathBuf::from(root),
            letter: root.chars().next(),
            label: label.into(),
            file_system: "NTFS".into(),
            kind,
            space: (total > 0).then_some(VolumeSpace { total, free: total / 4, available_to_user: total / 4 }),
        }
    }

    fn pc() -> Vec<Volume> {
        vec![
            vol("Z:\\", "", DriveKind::Network, 1 << 30),
            vol("E:\\", "", DriveKind::CdRom, 1 << 30),
            vol("F:\\", "", DriveKind::Removable, 0),
            vol("D:\\", "Data", DriveKind::Fixed, 1 << 40),
            vol("C:\\", "Windows", DriveKind::Fixed, 1 << 40),
            vol("G:\\", "USB", DriveKind::Removable, 1 << 34),
        ]
    }

    #[test]
    fn several_places_read_as_words() {
        assert_eq!(in_words(r"C:\; D:\"), "C: and D:");
        assert_eq!(in_words(r"C:\; D:\Films; E:\"), r"C:, D:\Films and E:");
        assert_eq!((in_words(r"C:\"), in_words("")), (String::new(), String::new()));
    }

    #[test]
    fn all_drives_means_local_and_usb_drives_with_space() {
        let roots: Vec<String> = all_drive_roots(&pc()).iter().map(|r| r.display().to_string()).collect();
        assert_eq!(roots, ["C:\\", "D:\\", "G:\\"]);
    }

    #[test]
    fn list_starts_with_all_drives_and_ends_with_choose() {
        let e = entries(&pc(), &["D:\\Media\\Films".into()]);
        assert_eq!(e[0].pick, Pick::AllDrives);
        assert!(e[0].detail.starts_with("3 drives · "), "{}", e[0].detail);
        let titles: Vec<&str> = e.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles[1], "C:\\  Windows");
        assert_eq!(titles[3], "E:\\  CD/DVD drive");
        assert_eq!(titles[4], "G:\\  USB");
        assert_eq!(titles[5], "Z:\\  Network drive");
        assert_eq!(titles[6], "Films");
        assert_eq!(e[6].value(), "D:\\Media\\Films");
        assert_eq!(e.last().unwrap().pick, Pick::Choose);
        assert!(e[1].detail.contains("free of"));
        assert!(!titles.iter().any(|t| t.starts_with("F:")), "a card reader with no card is left out");
    }

    #[test]
    fn expand_replaces_all_drives_and_keeps_typed_paths() {
        let drives = || vec![PathBuf::from("C:\\"), PathBuf::from("D:\\")];
        assert_eq!(expand("All drives", drives), "C:\\; D:\\");
        assert_eq!(expand(" all DRIVES ", drives), "C:\\; D:\\");
        assert_eq!(expand("all drives; \\\\nas\\share; d:", drives), "C:\\; D:\\; \\\\nas\\share");
        assert_eq!(expand("C:\\Users", || panic!("not asked")), "C:\\Users");
        #[cfg(windows)]
        assert_eq!(expand("d: ;E:\\", || panic!("not asked")), "d:\\; E:\\");
        assert_eq!(expand("All drives", Vec::new), "");
        assert_eq!(expand("C:\\Photos; 2024", || panic!("not asked")), "C:\\Photos; 2024");
        assert_eq!(in_words("C:\\Photos; 2024"), "");
    }

    #[test]
    fn remembered_folders_go_first_once() {
        let s = remember(&["C:\\A".into(), "C:\\B".into()], "c:\\b\\");
        assert_eq!(s, ["c:\\b\\", "C:\\A"]);
        let many: Vec<String> = (0..20).map(|i| format!("C:\\{i}")).collect();
        assert_eq!(remember(&many, "D:\\X").len(), MAX_SAVED);
        assert_eq!(forget(&s, "C:\\B"), ["C:\\A"]);
    }

    #[test]
    fn drive_mask_is_stable_between_calls() {
        assert_eq!(drive_mask(), drive_mask());
    }
}
