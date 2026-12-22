//! Free and total space of volumes, and the list of drives for the drive picker.
//!
//! - [`volume_space`]: total, free and caller-available bytes of the volume holding a path
//!   (`GetDiskFreeSpaceExW` on Windows, `statvfs` elsewhere).
//! - [`list_volumes`]: every mounted volume with its label, file system and kind, so the picker
//!   can draw used/free bars and offer the MFT fast scan only where it works
//!   ([`Volume::supports_mft_scan`]).
//! - [`size_on_disk`]: bytes one file really occupies (less than its size when Windows
//!   compressed it).

use std::io;
use std::path::{Path, PathBuf};

/// Sizes of one volume, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VolumeSpace {
    /// Capacity of the volume.
    pub total: u64,
    /// Free bytes on the volume, including any reserved for administrators or root.
    pub free: u64,
    /// Free bytes this user may actually write (quotas and root reserve taken off).
    /// This is the number to show as "free" and to plan shrinks against.
    pub available_to_user: u64,
}

impl VolumeSpace {
    /// Bytes in use (`total - free`).
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    /// Share of the volume in use, 0.0 to 1.0 (0.0 for an empty or unknown volume).
    pub fn used_fraction(&self) -> f64 {
        if self.total == 0 { 0.0 } else { self.used() as f64 / self.total as f64 }
    }
}

/// What kind of drive a volume is on (`GetDriveTypeW` on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    CdRom,
    RamDisk,
    Unknown,
}

/// One mounted volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Root to scan: `C:\` on Windows, the mount point elsewhere.
    pub root: PathBuf,
    /// Drive letter, upper case (Windows only).
    pub letter: Option<char>,
    /// Volume label ("Windows", "Data"); empty when it has none or cannot be read.
    pub label: String,
    /// File system name as Windows reports it (`NTFS`, `FAT32`, `exFAT`, `ReFS`) or the mount
    /// type elsewhere (`ext4`, `btrfs`); empty when unknown (for example no disc in a drive).
    pub file_system: String,
    pub kind: DriveKind,
    /// `None` when the space cannot be read (no media, network share offline).
    pub space: Option<VolumeSpace>,
}

impl Volume {
    /// True when the MFT fast scan can read this volume: a local NTFS drive with a letter
    /// (it still needs admin rights; see [`crate::elevation`]).
    pub fn supports_mft_scan(&self) -> bool {
        self.letter.is_some()
            && self.file_system.eq_ignore_ascii_case("NTFS")
            && matches!(self.kind, DriveKind::Fixed | DriveKind::Removable)
    }
}

/// Total, free and caller-available bytes of the volume holding `path`.
///
/// `path` may be a file or not exist yet: the nearest existing folder above it is asked, so
/// "will this output fit?" can be answered before the output is created.
pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
    imp::volume_space(&existing_dir(path))
}

/// Mounted volumes, in drive-letter order on Windows and mount order elsewhere.
pub fn list_volumes() -> io::Result<Vec<Volume>> {
    imp::list_volumes()
}

/// Bytes the file actually occupies on disk (`GetCompressedFileSizeW` on Windows,
/// allocated blocks on unix).
pub fn size_on_disk(path: &Path) -> io::Result<u64> {
    imp::size_on_disk(path)
}

/// `path` if it is a folder, else its nearest existing ancestor folder; `path` itself when
/// nothing above it exists (the OS call then reports the error).
fn existing_dir(path: &Path) -> PathBuf {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.is_dir() {
            return p.to_path_buf();
        }
        cur = p.parent().filter(|q| !q.as_os_str().is_empty());
    }
    path.to_path_buf()
}

#[cfg(windows)]
mod imp {
    use super::{DriveKind, Volume, VolumeSpace};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::SetLastError;
    use windows_sys::Win32::Storage::FileSystem::{
        GetCompressedFileSizeW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
        INVALID_FILE_SIZE,
    };

    // From Win32_System_WindowsProgramming; spelled out so no extra feature is needed.
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub fn size_on_disk(path: &Path) -> io::Result<u64> {
        let w = wide(path);
        let mut high = 0u32;
        // SAFETY: clearing thread error state before calling GetCompressedFileSizeW; `w` is NUL-terminated.
        let low = unsafe {
            SetLastError(0);
            GetCompressedFileSizeW(w.as_ptr(), &mut high)
        };
        if low == INVALID_FILE_SIZE {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(0) {
                return Err(e);
            }
        }
        Ok((u64::from(high) << 32) | u64::from(low))
    }

    fn space_of(root_w: &[u16]) -> io::Result<VolumeSpace> {
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: `root_w` is NUL-terminated and the out pointers point at live u64s.
        let ok = unsafe { GetDiskFreeSpaceExW(root_w.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(VolumeSpace { total, free, available_to_user: avail })
    }

    pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
        space_of(&wide(path))
    }

    pub fn list_volumes() -> io::Result<Vec<Volume>> {
        // "A:\\\0C:\\\0...\0\0"; ask for the size first, retrying if drives appear between calls.
        let mut need = unsafe { GetLogicalDriveStringsW(0, std::ptr::null_mut()) };
        if need == 0 {
            return Err(io::Error::last_os_error());
        }
        for _ in 0..4 {
            let mut buf = vec![0u16; need as usize + 1];
            // SAFETY: `buf` holds `buf.len()` u16s.
            let got = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) };
            if got == 0 {
                return Err(io::Error::last_os_error());
            }
            if (got as usize) < buf.len() {
                buf.truncate(got as usize);
                return Ok(buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(volume_at).collect());
            }
            need = got;
        }
        Err(io::Error::other("drive list kept growing"))
    }

    /// One drive root such as `C:\` (UTF-16 without the terminator).
    fn volume_at(root: &[u16]) -> Volume {
        let root_w: Vec<u16> = root.iter().copied().chain(Some(0)).collect();
        let root_s = String::from_utf16_lossy(root);
        let letter = root_s.chars().next().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase());

        // SAFETY: `root_w` is NUL-terminated.
        let kind = match unsafe { GetDriveTypeW(root_w.as_ptr()) } {
            DRIVE_FIXED => DriveKind::Fixed,
            DRIVE_REMOVABLE => DriveKind::Removable,
            DRIVE_REMOTE => DriveKind::Network,
            DRIVE_CDROM => DriveKind::CdRom,
            DRIVE_RAMDISK => DriveKind::RamDisk,
            _ => DriveKind::Unknown,
        };

        let mut label = [0u16; 261];
        let mut fs = [0u16; 261];
        // SAFETY: both buffers are as long as the sizes passed; the optional outs are null.
        let ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        let text = |b: &[u16]| {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            String::from_utf16_lossy(&b[..end])
        };
        let (label, file_system) = if ok != 0 { (text(&label), text(&fs)) } else { (String::new(), String::new()) };

        Volume {
            root: PathBuf::from(root_s),
            letter,
            label,
            file_system,
            kind,
            space: space_of(&root_w).ok(),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{DriveKind, Volume, VolumeSpace};
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    pub fn size_on_disk(path: &Path) -> io::Result<u64> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(std::fs::metadata(path)?.blocks() * 512)
        }
        #[cfg(not(unix))]
        Ok(std::fs::metadata(path)?.len())
    }

    pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
        let c = CString::new(path.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: an all-zero statvfs is a valid value to be overwritten.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is NUL-terminated and `st` is a live statvfs.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The field types differ between Unixes (u32 or u64), hence the casts.
        #[allow(clippy::unnecessary_cast)]
        let (frsize, blocks, bfree, bavail) = (st.f_frsize as u64, st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64);
        Ok(VolumeSpace {
            total: blocks.saturating_mul(frsize),
            free: bfree.saturating_mul(frsize),
            available_to_user: bavail.saturating_mul(frsize),
        })
    }

    /// Real (device-backed) mounts from `/proc/self/mounts`; just `/` where that is missing.
    pub fn list_volumes() -> io::Result<Vec<Volume>> {
        let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
            return Ok(vec![volume("/".into(), String::new())]);
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for line in text.lines() {
            let mut cols = line.split_whitespace();
            let (Some(src), Some(dir), Some(fs)) = (cols.next(), cols.next(), cols.next()) else { continue };
            if !src.starts_with("/dev/") || src.starts_with("/dev/loop") {
                continue;
            }
            let dir = unescape_mount(dir);
            if seen.insert(dir.clone()) {
                out.push(volume(dir, fs.to_string()));
            }
        }
        if out.is_empty() {
            out.push(volume("/".into(), String::new()));
        }
        Ok(out)
    }

    fn volume(root: PathBuf, file_system: String) -> Volume {
        let kind = if matches!(file_system.as_str(), "nfs" | "nfs4" | "cifs" | "smb3" | "sshfs") {
            DriveKind::Network
        } else {
            DriveKind::Fixed
        };
        let space = volume_space(&root).ok();
        Volume { root, letter: None, label: String::new(), file_system, kind, space }
    }

    /// `/proc/mounts` writes space, tab, newline and backslash as `\040`-style octal escapes.
    pub(super) fn unescape_mount(s: &str) -> PathBuf {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\'
                && i + 3 < b.len()
                && (b'0'..=b'3').contains(&b[i + 1])
                && b[i + 2..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
            {
                out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
                i += 4;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        PathBuf::from(std::ffi::OsStr::from_bytes(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_on_disk_of_a_file() {
        let f = std::env::temp_dir().join(format!("lostbyte-size-on-disk-{}", std::process::id()));
        std::fs::write(&f, vec![7u8; 100_000]).unwrap();
        let n = size_on_disk(&f).unwrap();
        let _ = std::fs::remove_file(&f);
        assert!(n > 0 && n < 1 << 20, "{n}");
        assert!(size_on_disk(&f).is_err());
    }

    #[test]
    fn reads_temp_volume() {
        let dir = std::env::temp_dir();
        let s = volume_space(&dir).expect("space of the temp folder");
        assert!(s.total > 0);
        assert!(s.free <= s.total);
        assert!(s.available_to_user <= s.free);
        assert_eq!(s.used(), s.total - s.free);
        assert!((0.0..=1.0).contains(&s.used_fraction()));
    }

    #[test]
    fn missing_paths_use_the_nearest_existing_folder() {
        let dir = std::env::temp_dir();
        let missing = dir.join("lostbyte-no-such-folder").join("nor-this.bin");
        let a = volume_space(&missing).expect("falls back to the temp folder");
        let b = volume_space(&dir).unwrap();
        assert_eq!(a.total, b.total);
    }

    #[test]
    fn files_use_their_folder() {
        let file = std::env::temp_dir().join(format!("lostbyte-space-{}.tmp", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let r = volume_space(&file);
        std::fs::remove_file(&file).unwrap();
        assert!(r.unwrap().total > 0);
    }

    #[test]
    fn lists_at_least_one_volume() {
        let v = list_volumes().unwrap();
        assert!(!v.is_empty());
        assert!(v.iter().any(|v| v.space.is_some_and(|s| s.total > 0)));
    }

    #[test]
    fn mft_support_needs_local_ntfs_with_a_letter() {
        let mut v = Volume {
            root: "C:\\".into(),
            letter: Some('C'),
            label: "Windows".into(),
            file_system: "NTFS".into(),
            kind: DriveKind::Fixed,
            space: None,
        };
        assert!(v.supports_mft_scan());
        v.kind = DriveKind::Network;
        assert!(!v.supports_mft_scan());
        v.kind = DriveKind::Removable;
        v.file_system = "exFAT".into();
        assert!(!v.supports_mft_scan());
        v.file_system = "ntfs".into();
        v.letter = None;
        assert!(!v.supports_mft_scan());
    }

    #[test]
    fn empty_space_is_zero_used() {
        assert_eq!(VolumeSpace::default().used_fraction(), 0.0);
    }

    #[cfg(not(windows))]
    #[test]
    fn unescapes_mount_points() {
        assert_eq!(imp::unescape_mount("/mnt/my\\040disk"), Path::new("/mnt/my disk"));
        assert_eq!(imp::unescape_mount("/a\\134b"), Path::new("/a\\b"));
        assert_eq!(imp::unescape_mount("/x\\0"), Path::new("/x\\0"));
    }
}
