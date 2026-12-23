//! Where replaced originals go: the Recycle Bin by default, a plain folder in tests.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Moves replaced originals somewhere recoverable, and back again.
///
/// Every method is keyed by the path the file had when it was recycled (the backup name the
/// pipeline gave it), because that is what the journal records.
pub trait Recycler: Send + Sync + fmt::Debug {
    /// Moves `path` into the bin.
    fn recycle(&self, path: &Path) -> io::Result<()>;
    /// Puts the item recycled from `path` back at `path`.
    fn restore(&self, path: &Path) -> io::Result<()>;
    /// Deletes the item recycled from `path` for good, freeing its space.
    /// Returns `NotFound` if it is no longer in the bin.
    fn purge(&self, path: &Path) -> io::Result<()>;
    /// [`Recycler::purge`] for a batch: one result per path, in order. The default calls
    /// `purge` for each; [`TrashRecycler`] lists the Recycle Bin only once for the whole batch.
    fn purge_many(&self, paths: &[&Path]) -> Vec<io::Result<()>> {
        paths.iter().map(|p| self.purge(p)).collect()
    }
    /// [`Recycler::restore`] for a batch: one result per path, in order. The default calls
    /// `restore` for each; [`TrashRecycler`] lists the Recycle Bin once and moves the whole
    /// batch in one go.
    fn restore_many(&self, paths: &[&Path]) -> Vec<io::Result<()>> {
        paths.iter().map(|p| self.restore(p)).collect()
    }
}

/// The system Recycle Bin (Windows) or freedesktop Trash (Linux), via the `trash` crate.
/// On other systems only `recycle` works.
#[derive(Debug, Default, Clone, Copy)]
pub struct TrashRecycler;

impl Recycler for TrashRecycler {
    fn recycle(&self, path: &Path) -> io::Result<()> {
        trash::delete(path).map_err(trash_err)
    }

    #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
    fn restore(&self, path: &Path) -> io::Result<()> {
        let item = find_trash_item(path)?;
        trash::os_limited::restore_all([item]).map_err(trash_err)
    }

    #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
    fn purge(&self, path: &Path) -> io::Result<()> {
        let item = find_trash_item(path)?;
        trash::os_limited::purge_all([item]).map_err(trash_err)
    }

    #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
    fn purge_many(&self, paths: &[&Path]) -> Vec<io::Result<()>> {
        if paths.is_empty() {
            return Vec::new();
        }
        let listed = match trash::os_limited::list() {
            Ok(l) => l,
            Err(e) => {
                let msg = trash_err(e).to_string();
                return paths.iter().map(|_| Err(io::Error::other(msg.clone()))).collect();
            }
        };
        let picks = pick_items(listed, paths);
        let batch: Vec<trash::TrashItem> = picks.iter().flatten().cloned().collect();
        let purged = if batch.is_empty() { Ok(()) } else { trash::os_limited::purge_all(batch).map_err(trash_err) };
        let purge_msg = purged.err().map(|e| e.to_string());
        paths
            .iter()
            .zip(picks)
            .map(|(p, pick)| match (pick, &purge_msg) {
                (None, _) => Err(not_in_bin(p)),
                (Some(_), None) => Ok(()),
                (Some(_), Some(msg)) => Err(io::Error::other(msg.clone())),
            })
            .collect()
    }

    #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
    fn restore_many(&self, paths: &[&Path]) -> Vec<io::Result<()>> {
        if paths.is_empty() {
            return Vec::new();
        }
        let listed = match trash::os_limited::list() {
            Ok(l) => l,
            Err(e) => {
                let msg = trash_err(e).to_string();
                return paths.iter().map(|_| Err(io::Error::other(msg.clone()))).collect();
            }
        };
        let picks = pick_items(listed, paths);
        let there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        // Something already at a path would make the whole batch fail: it gets its own error below.
        let blocked: Vec<bool> = paths.iter().map(|p| there(p)).collect();
        let batch: Vec<trash::TrashItem> =
            picks.iter().zip(&blocked).filter(|(_, b)| !**b).filter_map(|(i, _)| i.clone()).collect();
        if !batch.is_empty() {
            // One bad item stops the batch part-way, so its result says little: look at the
            // disk instead, and try what is missing one by one.
            let _ = trash::os_limited::restore_all(batch);
        }
        paths
            .iter()
            .zip(picks)
            .zip(blocked)
            .map(|((p, pick), blocked)| match pick {
                None => Err(not_in_bin(p)),
                Some(_) if !blocked && there(p) => Ok(()),
                Some(item) => trash::os_limited::restore_all([item]).map_err(trash_err),
            })
            .collect()
    }

    #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
    fn restore(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "restoring from the trash is not supported here"))
    }

    #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
    fn purge(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "purging the trash is not supported here"))
    }
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
fn find_trash_item(path: &Path) -> io::Result<trash::TrashItem> {
    let want = path_key(path);
    trash::os_limited::list()
        .map_err(trash_err)?
        .into_iter()
        .filter(|item| path_key(&item.original_path()) == want)
        .max_by_key(|item| item.time_deleted)
        .ok_or_else(|| not_in_bin(path))
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
/// For each path, the newest bin item recycled from it (each item used once).
fn pick_items(listed: Vec<trash::TrashItem>, paths: &[&Path]) -> Vec<Option<trash::TrashItem>> {
    let mut by_path: std::collections::HashMap<String, Vec<trash::TrashItem>> = std::collections::HashMap::new();
    for item in listed {
        by_path.entry(path_key(&item.original_path())).or_default().push(item);
    }
    for items in by_path.values_mut() {
        items.sort_by_key(|i| i.time_deleted);
    }
    paths.iter().map(|p| by_path.get_mut(&path_key(p))?.pop()).collect()
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
fn not_in_bin(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{} is not in the Recycle Bin", path.display()))
}

/// Paths compare case-insensitively on Windows, without verbatim prefixes or slash differences.
#[cfg(windows)]
fn path_key(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\")
            .or_else(|| s.strip_prefix(r"\\.\"))
            .unwrap_or(&s)
            .to_string()
    }
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))]
fn path_key(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn trash_err(e: trash::Error) -> io::Error {
    io::Error::other(format!("recycle bin: {e}"))
}

/// Moves files into a plain folder. Used by tests, and usable where no Recycle Bin exists.
/// Items are renamed into the folder, or copied and removed when it is on another volume.
#[derive(Debug, Clone)]
pub struct FolderRecycler {
    dir: PathBuf,
}

impl FolderRecycler {
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<FolderRecycler> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(FolderRecycler { dir })
    }

    /// Where the item recycled from `path` is kept.
    pub fn slot(&self, path: &Path) -> PathBuf {
        let name: String = path
            .to_string_lossy()
            .chars()
            .map(|c| if matches!(c, '/' | '\\' | ':') { '%' } else { c })
            .collect();
        self.dir.join(name)
    }
}

impl Recycler for FolderRecycler {
    fn recycle(&self, path: &Path) -> io::Result<()> {
        move_file(path, &self.slot(path))
    }
    fn restore(&self, path: &Path) -> io::Result<()> {
        if path.exists() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "restore target exists"));
        }
        move_file(&self.slot(path), path)
    }
    fn purge(&self, path: &Path) -> io::Result<()> {
        super::meta::remove_file_force(&self.slot(path))
    }
}

fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            std::fs::copy(from, to)?;
            super::meta::remove_file_force(from).inspect_err(|_| {
                let _ = super::meta::remove_file_force(to);
            })
        }
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses the real system trash; run with `--ignored` on a desktop machine.
    #[test]
    #[ignore = "touches the real Recycle Bin / Trash"]
    fn trash_roundtrip() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let f = std::path::absolute(dir.path().join(".x.lostbyte-orig-test")).unwrap();
        std::fs::write(&f, b"hello").unwrap();
        let r = TrashRecycler;
        r.recycle(&f).unwrap();
        assert!(!f.exists());
        r.restore(&f).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"hello");
        r.recycle(&f).unwrap();
        r.purge(&f).unwrap();
        assert_eq!(r.purge(&f).unwrap_err().kind(), io::ErrorKind::NotFound);
        // Batch purge: one listing, results in order, missing ones NotFound.
        let g = std::path::absolute(dir.path().join(".y.lostbyte-orig-test")).unwrap();
        std::fs::write(&f, b"1").unwrap();
        std::fs::write(&g, b"2").unwrap();
        r.recycle(&f).unwrap();
        r.recycle(&g).unwrap();
        let res = r.purge_many(&[&f, &dir.path().join("never-there"), &g]);
        assert!(res[0].is_ok() && res[2].is_ok(), "{res:?}");
        assert_eq!(res[1].as_ref().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(r.purge(&g).unwrap_err().kind(), io::ErrorKind::NotFound);
        // Batch restore: a taken path and a missing item fail alone, the rest come back.
        let h = std::path::absolute(dir.path().join(".z.lostbyte-orig-test")).unwrap();
        for (p, text) in [(&f, "1"), (&g, "2"), (&h, "3")] {
            std::fs::write(p, text).unwrap();
            r.recycle(p).unwrap();
        }
        std::fs::write(&g, b"in the way").unwrap();
        let res = r.restore_many(&[&f, &g, &dir.path().join("never-there"), &h]);
        assert!(res[0].is_ok() && res[3].is_ok(), "{res:?}");
        assert!(res[1].is_err());
        assert_eq!(res[2].as_ref().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(&f).unwrap(), b"1");
        assert_eq!(std::fs::read(&g).unwrap(), b"in the way");
        assert_eq!(std::fs::read(&h).unwrap(), b"3");
        r.purge(&g).unwrap();
    }

    #[test]
    #[ignore = "touches the real Recycle Bin / Trash; prints timings"]
    fn trash_batch_restore_timing() {
        let dir = tempfile::tempdir().unwrap();
        let r = TrashRecycler;
        let make = |tag: &str| -> Vec<PathBuf> {
            let files: Vec<PathBuf> = (0..100)
                .map(|i| std::path::absolute(dir.path().join(format!(".{tag}{i}.lostbyte-orig-1"))).unwrap())
                .collect();
            for f in &files {
                std::fs::write(f, vec![1u8; 20_000]).unwrap();
            }
            trash::delete_all(&files).unwrap();
            files
        };
        let (one, many) = (make("a"), make("b"));
        let t = std::time::Instant::now();
        assert!(one.iter().all(|f| r.restore(f).is_ok()));
        eprintln!("one by one: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let refs: Vec<&Path> = many.iter().map(PathBuf::as_path).collect();
        assert!(r.restore_many(&refs).iter().all(Result::is_ok));
        eprintln!("batch: {:?}", t.elapsed());
        assert!(one.iter().chain(&many).all(|f| f.exists()));
    }

    #[test]
    fn default_purge_many_loops_over_purge() {
        let dir = tempfile::tempdir().unwrap();
        let r = FolderRecycler::new(dir.path().join("bin")).unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"x").unwrap();
        r.recycle(&a).unwrap();
        let res = r.purge_many(&[&a, &b]);
        assert!(res[0].is_ok());
        assert!(res[1].is_err());
        assert!(!r.slot(&a).exists());
        assert!(r.purge_many(&[]).is_empty());
    }

    #[test]
    fn folder_recycler_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let r = FolderRecycler::new(dir.path().join("bin")).unwrap();
        let f = dir.path().join("a");
        std::fs::write(&f, b"x").unwrap();
        r.recycle(&f).unwrap();
        assert!(!f.exists());
        r.restore(&f).unwrap();
        assert!(f.exists());
        r.recycle(&f).unwrap();
        r.purge(&f).unwrap();
        assert!(r.purge(&f).is_err());
    }

    #[test]
    fn folder_recycler_purges_readonly_file() {
        let dir = tempfile::tempdir().unwrap();
        let r = FolderRecycler::new(dir.path().join("bin")).unwrap();
        let f = dir.path().join("ro.txt");
        std::fs::write(&f, b"locked").unwrap();
        let mut p = std::fs::metadata(&f).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&f, p).unwrap();
        r.recycle(&f).unwrap();
        r.purge(&f).unwrap();
        assert!(!r.slot(&f).exists());
    }

    #[cfg(windows)]
    #[test]
    fn path_key_normalizes_prefixes_slashes_and_case() {
        assert_eq!(path_key(Path::new(r"\\?\C:\Foo/Bar.TXT")), path_key(Path::new(r"c:\foo\bar.txt")));
        assert_eq!(path_key(Path::new(r"\\.\D:\A/B")), path_key(Path::new(r"D:\a\b")));
        assert_eq!(path_key(Path::new(r"\\?\UNC\Server\Share/a.png")), path_key(Path::new(r"\\server\share\a.png")));
    }
}
