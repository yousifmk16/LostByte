//! Free and total space of the volume holding a path, for the plan's free-space bar.
//! (The pipeline does its own check before each file; this is display only.)

use std::path::Path;

/// `(free, total)` bytes of the volume holding `path` (or the sum across `;`-separated
/// paths such as `"C:\; D:\"`), if they can be read.
pub fn free_and_total(path: &Path) -> Option<(u64, u64)> {
    if let Some(text) = path.to_str()
        && text.contains(';')
    {
        let mut any = false;
        let (mut free, mut total) = (0u64, 0u64);
        for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some((f, t)) = imp::free_and_total(Path::new(part)) {
                free = free.saturating_add(f);
                total = total.saturating_add(t);
                any = true;
            }
        }
        return any.then_some((free, total));
    }
    imp::free_and_total(path)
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
        let tmp = std::env::temp_dir();
        let (f1, t1) = super::free_and_total(&tmp).expect("single volume");
        let combined = format!("{}; {}", tmp.display(), tmp.display());
        let (f2, t2) = super::free_and_total(std::path::Path::new(&combined)).expect("combined volumes");
        assert_eq!((f2, t2), (f1.saturating_mul(2), t1.saturating_mul(2)));
    }
}
