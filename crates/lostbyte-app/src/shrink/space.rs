//! Free and total space of the volume holding a path, for the plan's free-space bar.
//! (The pipeline does its own check before each file; this is display only.)

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf, Prefix};

/// `(free, total)` bytes of the volume holding `path` (or the sum across `;`-separated
/// paths such as `"C:\; D:\"`), if they can be read.
pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
    if let Some(text) = path.to_str()
        && lostbyte_core::scan::place_texts(text).len() > 1
    {
        return sum_parts(text, read);
    }
    read(path)
}

/// The drive or network share of `path`, the same for every folder on it.
fn volume(path: &Path) -> String {
    match path.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => char::from(d.to_ascii_uppercase()).to_string(),
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                format!("{}\\{}", server.to_string_lossy(), share.to_string_lossy()).to_uppercase()
            }
            _ => path.to_string_lossy().into_owned(),
        },
        _ => path.to_string_lossy().into_owned(),
    }
}

/// Adds up `read` over the `;`-separated paths of `text`, each drive once; unreadable ones are left out.
fn sum_parts(text: &str, read: impl Fn(&Path) -> Option<(u64, u64)>) -> Option<(u64, u64)> {
    let mut seen = HashSet::new();
    lostbyte_core::scan::place_texts(text)
        .into_iter()
        .map(Path::new)
        // A folder that cannot be read does not stand for its drive.
        .filter_map(|p| read(p).filter(|_| seen.insert(volume(p))))
        .reduce(|(f, t), (f2, t2)| (f.saturating_add(f2), t.saturating_add(t2)))
}

/// The drives of `path` as text, "C: and D:" for `"C:\; D:\"`; the path itself when it has none.
pub fn drives(path: Option<&PathBuf>) -> String {
    let text = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let mut found = BTreeMap::new();
    lostbyte_core::scan::place_texts(&text).into_iter().for_each(|p| crate::cleanup::add_to_drive(&mut found, Path::new(p), 0));
    let names: Vec<String> = found.keys().map(|d| d.display().to_string().trim_end_matches('\\').to_string()).collect();
    if names.is_empty() { text } else { names.join(" and ") }
}

/// What the current user can write, and the capacity. `None` for a drive that is not there.
fn read(path: &Path) -> Option<(u64, u64)> {
    path.exists().then(|| lostbyte_core::space::volume_space(path).ok()).flatten().map(|s| (s.available_to_user, s.total))
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_temp_volume() {
        let (free, total) = super::free_and_total(&std::env::temp_dir()).expect("free space");
        assert!(total > 0 && free <= total);
    }

    #[test]
    fn names_the_drives_and_not_the_folder() {
        let text = |p: &str| super::drives(Some(&p.into()));
        assert_eq!(text(r"d:\Videos\2026"), "D:");
        assert_eq!(text(r"C:\; D:\"), "C: and D:");
        assert_eq!(text(r"\\server\share"), r"\\server\share");
        assert_eq!(super::drives(None), "");
    }

    #[test]
    fn sums_semicolon_separated_paths() {
        // Fixed numbers: the real free space can change between two reads.
        let read = |p: &std::path::Path| match p.to_str() {
            Some("C:\\") => Some((10, 100)),
            Some("D:\\") => Some((5, 50)),
            _ => None,
        };
        assert_eq!(super::sum_parts("C:\\; D:\\; X:\\;", read), Some((15, 150)));
        assert_eq!(super::sum_parts("X:\\; ;", read), None);
    }

    #[cfg(windows)]
    #[test]
    fn two_folders_of_one_drive_count_once() {
        let read = |p: &std::path::Path| (!p.ends_with("gone")).then_some((10, 100));
        for (places, times) in [
            (r"D:\one; D:\two", 1),
            (r"D:\one; d:\two; \\?\D:\three", 1),
            (r"D:\gone; D:\two", 1),
            (r"C:\one; D:\two; D:\", 2),
            (r"\\pc\films\a; \\PC\Films\b; \\pc\music", 2),
        ] {
            assert_eq!(super::sum_parts(places, read), Some((10 * times, 100 * times)), "{places}");
        }
    }
}
