//! Free and total space of the volume holding a path, for the plan's free-space bar.
//! (The pipeline does its own check before each file; this is display only.)

use std::path::Path;

/// `(free, total)` bytes of the volume holding `path` (or the sum across `;`-separated
/// paths such as `"C:\; D:\"`), if they can be read.
pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
    if let Some(text) = path.to_str()
        && text.contains(';')
    {
        return sum_parts(text, read);
    }
    read(path)
}

/// Adds up `read` over the `;`-separated paths of `text`; unreadable ones are left out.
fn sum_parts(text: &str, read: impl Fn(&Path) -> Option<(u64, u64)>) -> Option<(u64, u64)> {
    text.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| read(Path::new(p)))
        .reduce(|(f, t), (f2, t2)| (f.saturating_add(f2), t.saturating_add(t2)))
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
}
