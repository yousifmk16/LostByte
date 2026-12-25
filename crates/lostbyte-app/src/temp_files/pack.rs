//! Windows' own file compression (`compact.exe`): a file stays where it is and opens as before,
//! but takes less space. For files LostByte cannot shrink itself.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// Files handed to one run of `compact.exe`, and the length of their names together: Windows
/// allows about 32 000 characters.
const FILES: usize = 100;
const CHARS: usize = 20_000;
/// Bytes in one run, unless a single file is bigger: Stop takes effect between runs, and so does
/// the progress.
const BYTES: u64 = 64 << 20;

/// The files in `items` and in the folders among them, with their sizes. Links are not followed,
/// and files that are only in the cloud stay there. `unread` gets the folders and files that
/// could not be looked at.
pub fn files(items: &[PathBuf], cancel: &AtomicBool, unread: &mut Vec<PathBuf>) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let mut left = items.to_vec();
    while let Some(path) = left.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            unread.push(path);
            continue;
        };
        if lostbyte_core::safe_dir::is_link(&meta) && meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            match std::fs::read_dir(&path).and_then(|inside| inside.map(|e| Ok(e?.path())).collect::<std::io::Result<Vec<_>>>()) {
                Ok(inside) => left.extend(inside),
                Err(_) => unread.push(path),
            }
        } else if meta.len() > 0 && !lostbyte_shrink::is_unsafe_to_read(&meta) {
            out.push((path, meta.len()));
        }
    }
    out
}

/// `files` in groups for one run each.
pub fn groups(files: &[(PathBuf, u64)]) -> Vec<&[(PathBuf, u64)]> {
    let mut out = Vec::new();
    let (mut from, mut chars, mut bytes) = (0, 0, 0);
    for (i, (path, size)) in files.iter().enumerate() {
        let len = path.as_os_str().len() + 3;
        if i > from && (i - from == FILES || chars + len > CHARS || bytes + size > BYTES) {
            out.push(&files[from..i]);
            (from, chars, bytes) = (i, 0, 0);
        }
        chars += len;
        bytes += size;
    }
    if from < files.len() {
        out.push(&files[from..]);
    }
    out
}

fn compact() -> PathBuf {
    // By its full path: a program of the same name elsewhere must not run instead.
    std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join(r"System32\compact.exe")
}

/// Compresses `files`, or takes the compression back with `undo`.
pub fn run<'a>(files: impl Iterator<Item = &'a Path>, undo: bool) -> std::io::Result<()> {
    let mut cmd = Command::new(compact());
    // LZX is the strongest; a program that writes to the file gets a plain one again.
    cmd.arg(if undo { "/u" } else { "/c" }).args(["/i", "/q", if undo { "/exe" } else { "/exe:lzx" }]).args(files);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    // Its exit code also reports single files it skipped; the sizes afterwards tell what worked.
    cmd.status().map(|_| ())
}

/// Bytes `files` take on the disk now.
pub fn on_disk(files: &[(PathBuf, u64)]) -> u64 {
    files.iter().map(|(p, size)| lostbyte_core::space::size_on_disk(p).unwrap_or(*size)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_stay_short_enough_for_one_command_line() {
        let many: Vec<(PathBuf, u64)> = (0..250).map(|i| (PathBuf::from(format!("{i}")), 1)).collect();
        assert_eq!(groups(&many).iter().map(|g| g.len()).collect::<Vec<_>>(), [100, 100, 50]);
        let long: Vec<(PathBuf, u64)> = (0..3).map(|_| (PathBuf::from("x".repeat(9_990)), 1)).collect();
        assert_eq!(groups(&long).iter().map(|g| g.len()).collect::<Vec<_>>(), [2, 1]);
        let big: Vec<(PathBuf, u64)> = [30, 30, 30, 900, 1].map(|mb| (PathBuf::from("x"), mb << 20)).into();
        assert_eq!(groups(&big).iter().map(|g| g.len()).collect::<Vec<_>>(), [2, 1, 1, 1], "Stop is never far away");
        assert!(groups(&[]).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn compresses_and_takes_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("a folder");
        std::fs::create_dir(&sub).unwrap();
        let text = "the same words again and again ".repeat(20_000);
        for f in ["one, two & 100%.txt", "b.txt"] {
            std::fs::write(sub.join(f), &text).unwrap();
        }
        let found = files(&[dir.path().to_path_buf()], &AtomicBool::new(false), &mut Vec::new());
        assert_eq!(found.len(), 2);
        let mut unread = Vec::new();
        assert!(files(&[dir.path().join("gone")], &AtomicBool::new(false), &mut unread).is_empty());
        assert_eq!(unread, [dir.path().join("gone")], "told, not left out in silence");
        let before = on_disk(&found);
        run(found.iter().map(|f| f.0.as_path()), false).unwrap();
        let after = on_disk(&found);
        if after >= before {
            eprintln!("skipped: this drive cannot compress files");
            return;
        }
        assert!(after < before / 4, "{before} {after}");
        assert_eq!(std::fs::read_to_string(&found[0].0).unwrap(), text, "reads as before");
        run(found.iter().map(|f| f.0.as_path()), true).unwrap();
        assert!(on_disk(&found) >= before);
    }
}
