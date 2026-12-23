//! Free and total space of the volume holding a path, for the plan's free-space bar.
//! (The pipeline does its own check before each file; this is display only.)

use std::path::Path;

/// `(free, total)` bytes of the volume holding `path` (or the sum across `;`-separated
/// paths such as `"C:\; D:\"`), if they can be read.
pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
    if let Some(text) = path.to_str()
        && text.contains(';')
    {
        return sum_parts(text, imp::free_and_total);
    }
    imp::free_and_total(path)
}

/// Adds up `read` over the `;`-separated paths of `text`; unreadable ones are left out.
fn sum_parts(text: &str, read: impl Fn(&Path) -> Option<(u64, u64)>) -> Option<(u64, u64)> {
    text.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| read(Path::new(p)))
        .reduce(|(f, t), (f2, t2)| (f.saturating_add(f2), t.saturating_add(t2)))
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }

    pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated and the out pointers point at live u64s.
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        (ok != 0).then_some((avail, total))
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    /// Asks POSIX `df` (no libc dependency in this crate).
    pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
        let out = std::process::Command::new("df")
            .arg("-Pk")
            .arg(path)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().nth(1)?;
        let cols: Vec<&str> = line.split_whitespace().collect();
        let total: u64 = cols.get(1)?.parse().ok()?;
        let avail: u64 = cols.get(3)?.parse().ok()?;
        Some((avail * 1024, total * 1024))
    }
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
