//! File metadata helpers: carry timestamps and attributes over to the replacement, fsync,
//! and attribute checks. Windows-only parts sit behind `cfg(windows)`.

use std::fs::{self, FileTimes, Metadata, OpenOptions};
use std::io;
use std::path::Path;

/// Flushes `candidate` to disk and gives it `original`'s modified/accessed (and on Windows
/// created) times and its read-only/hidden/system attributes (unix: permission bits).
/// Times are set last among data writes, attributes after that, so nothing bumps them.
pub fn copy_metadata(original: &Path, candidate: &Path) -> io::Result<()> {
    let src = fs::metadata(original)?;
    {
        // Write access is needed both for FlushFileBuffers and for SetFileTime on Windows.
        let f = OpenOptions::new().write(true).open(candidate)?;
        f.sync_all()?;
        f.set_times(times_of(&src)?)?;
    }
    copy_attributes(&src, candidate)
}

fn times_of(m: &Metadata) -> io::Result<FileTimes> {
    let t = FileTimes::new().set_modified(m.modified()?).set_accessed(m.accessed()?);
    #[cfg(windows)]
    let t = {
        use std::os::windows::fs::FileTimesExt;
        t.set_created(m.created()?)
    };
    Ok(t)
}

#[cfg(unix)]
fn copy_attributes(src: &Metadata, candidate: &Path) -> io::Result<()> {
    fs::set_permissions(candidate, src.permissions())
}

#[cfg(windows)]
fn copy_attributes(src: &Metadata, candidate: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
    };
    let keep = FILE_ATTRIBUTE_READONLY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
    let mut attrs = src.file_attributes() & keep;
    if attrs == 0 {
        attrs = FILE_ATTRIBUTE_NORMAL;
    }
    let wide = wide(candidate);
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
    if unsafe { SetFileAttributesW(wide.as_ptr(), attrs) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn copy_attributes(_src: &Metadata, _candidate: &Path) -> io::Result<()> {
    Ok(())
}

/// NUL-terminated UTF-16 copy of a path for Win32 calls.
#[cfg(windows)]
pub(crate) fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Deletes a file, clearing read-only first (Windows refuses to delete read-only files).
pub fn remove_file_force(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_symlink() {
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                fs::set_permissions(path, perms)?;
            }
        }
    }
    fs::remove_file(path)
}

/// Renames `from` over an existing `to`, clearing read-only on `to` first (Windows refuses to
/// replace a read-only file).
pub fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if let Ok(meta) = fs::symlink_metadata(to)
        && !meta.file_type().is_symlink()
    {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(to, perms)?;
        }
    }
    fs::rename(from, to)
}

/// Makes renames in `dir` durable (unix); NTFS journals metadata itself, so a no-op on Windows.
pub fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Why a file must not be read by the pipeline (cloud placeholder that reading would
/// download, offline file), or `None` if it is fine.
pub fn unsafe_to_read(meta: &Metadata) -> Option<&'static str> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        };
        let a = meta.file_attributes();
        if a & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN) != 0 {
            return Some("cloud placeholder (OneDrive or similar); reading it would download it");
        }
        if a & FILE_ATTRIBUTE_OFFLINE != 0 {
            return Some("offline file");
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    None
}

/// Same file as when we looked before (size and modified time)?
pub fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    before.len() == now.len() && before.modified().ok() == now.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn copies_times_and_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"aaaa").unwrap();
        fs::write(&b, b"bb").unwrap();
        let old = SystemTime::now() - Duration::from_secs(86_400 * 400);
        fs::File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old).set_accessed(old))
            .unwrap();
        let mut p = fs::metadata(&a).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(&a, p).unwrap();

        copy_metadata(&a, &b).unwrap();
        let mb = fs::metadata(&b).unwrap();
        assert_eq!(mb.modified().unwrap(), fs::metadata(&a).unwrap().modified().unwrap());
        assert!(mb.permissions().readonly());
    }
}
