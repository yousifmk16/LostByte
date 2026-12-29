//! Windows temporary-file locations for the Free up page: where they are, how much they
//! hold, and deleting their contents safely. No UI.
//!
//! Rules for every clean: only what is inside the folder goes, never the folder itself;
//! links (symlinks, junctions, other reparse points) are left alone and never followed, also
//! when a folder is swapped for one during the clean (see [`lostbyte_core::safe_dir`]);
//! files in use or locked are skipped; in the two temp folders anything changed in the last
//! 24 hours is kept (installers may still need it). Files are deleted directly, not moved to
//! the Recycle Bin: they are temporary by definition.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use lostbyte_core::safe_dir::{Dir, Freed, is_link};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// One of the locations: the temp folders, Recent and Prefetch, then the graphics shader
/// caches Deep scan knows (shown only when the folder exists on this PC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Place {
    UserTemp,
    WindowsTemp,
    Recent,
    Prefetch,
    NvidiaDx,
    NvidiaDxLow,
    NvidiaGl,
    NvidiaNv,
    NvidiaNvShared,
    AmdDx,
    AmdDxc,
    AmdVk,
    AmdGl,
    IntelShader,
    D3dShader,
    SteamShader,
}

/// The note every shader cache gets.
pub const SHADER_NOTE: &str = "Safe to delete; it rebuilds itself. Games may stutter on first launch while it does.";

/// How long a temp file must be left untouched before it is deleted.
pub const KEEP_NEWER_THAN: Duration = Duration::from_secs(24 * 3600);

impl Place {
    pub const ALL: [Place; 16] = [
        Place::UserTemp,
        Place::WindowsTemp,
        Place::Recent,
        Place::Prefetch,
        Place::NvidiaDx,
        Place::NvidiaDxLow,
        Place::NvidiaGl,
        Place::NvidiaNv,
        Place::NvidiaNvShared,
        Place::AmdDx,
        Place::AmdDxc,
        Place::AmdVk,
        Place::AmdGl,
        Place::IntelShader,
        Place::D3dShader,
        Place::SteamShader,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Place::UserTemp => "Your temporary files (%TEMP%)",
            Place::WindowsTemp => "Windows temporary files",
            Place::Recent => "Recent items",
            Place::Prefetch => "Prefetch",
            Place::NvidiaDx => "NVIDIA DirectX shader cache",
            Place::NvidiaDxLow => "NVIDIA DirectX shader cache (LocalLow)",
            Place::NvidiaGl => "NVIDIA OpenGL shader cache",
            Place::NvidiaNv => "NVIDIA shader cache (NV_Cache)",
            Place::NvidiaNvShared => "NVIDIA shader cache for all users",
            Place::AmdDx => "AMD DirectX shader cache",
            Place::AmdDxc => "AMD DirectX 12 shader cache",
            Place::AmdVk => "AMD Vulkan shader cache",
            Place::AmdGl => "AMD OpenGL shader cache",
            Place::IntelShader => "Intel shader cache",
            Place::D3dShader => "DirectX shader cache (Windows)",
            Place::SteamShader => "Steam shader cache",
        }
    }

    /// A graphics shader cache: shown only when its folder exists.
    pub fn is_shader_cache(self) -> bool {
        !matches!(self, Place::UserTemp | Place::WindowsTemp | Place::Recent | Place::Prefetch)
    }

    /// One line under the name.
    pub fn note(self) -> &'static str {
        match self {
            Place::UserTemp => "Left behind by programs. Files changed in the last 24 hours are kept.",
            Place::WindowsTemp => "Left behind by Windows and installers. Files changed in the last 24 hours are kept.",
            Place::Recent => "Clearing this empties the recent-files lists and jump lists.",
            Place::Prefetch => "Apps start slower for a while, until Windows rebuilds it.",
            _ => SHADER_NOTE,
        }
    }

    /// Counts in the total of what can be freed without a tick. The other two cost something:
    /// the lists of recent files, and slower starts.
    pub fn suggested(self) -> bool {
        !matches!(self, Place::Recent | Place::Prefetch)
    }

    pub fn ticked_by_default(self) -> bool {
        matches!(self, Place::UserTemp | Place::WindowsTemp)
    }

    /// Only an administrator can read or clean it.
    pub fn needs_admin(self) -> bool {
        matches!(self, Place::WindowsTemp | Place::Prefetch | Place::NvidiaNvShared)
    }

    /// Files changed more recently than this are kept.
    pub fn keep_newer_than(self) -> Option<Duration> {
        match self {
            Place::UserTemp | Place::WindowsTemp => Some(KEEP_NEWER_THAN),
            _ => None,
        }
    }
}

/// Where `place` is on this PC, from the Windows known-folder and temp-path APIs (with the
/// environment as a fallback). `None` when it cannot be found or is not a safe folder to
/// empty (see [`safe_to_empty`]).
pub fn path_of(place: Place) -> Option<PathBuf> {
    let p = match place {
        Place::UserTemp => Some(std::env::temp_dir()).filter(|p| is_for_temp(p)),
        Place::WindowsTemp => windows_dir().map(|w| w.join("Temp")),
        Place::Prefetch => windows_dir().map(|w| w.join("Prefetch")),
        Place::Recent => recent_dir(),
        _ => return shader_cache_dir(place).filter(|p| p.is_dir() && safe_to_empty(p)),
    }?;
    safe_to_empty(&p).then_some(p)
}

/// Where a shader cache lives, from `%LOCALAPPDATA%`, `%ProgramData%` and Steam's folder.
fn shader_cache_dir(place: Place) -> Option<PathBuf> {
    let local = || std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let join = |base: Option<PathBuf>, parts: &[&str]| base.map(|b| parts.iter().fold(b, |p, x| p.join(x)));
    match place {
        Place::NvidiaDx => join(local(), &["NVIDIA", "DXCache"]),
        Place::NvidiaDxLow => join(local().and_then(|l| l.parent().map(|p| p.join("LocalLow"))), &["NVIDIA", "DXCache"]),
        Place::NvidiaGl => join(local(), &["NVIDIA", "GLCache"]),
        Place::NvidiaNv => join(local(), &["NVIDIA Corporation", "NV_Cache"]),
        Place::NvidiaNvShared => join(std::env::var_os("ProgramData").map(PathBuf::from), &["NVIDIA Corporation", "NV_Cache"]),
        Place::AmdDx => join(local(), &["AMD", "DxCache"]),
        Place::AmdDxc => join(local(), &["AMD", "DxcCache"]),
        Place::AmdVk => join(local(), &["AMD", "VkCache"]),
        Place::AmdGl => join(local(), &["AMD", "GLCache"]),
        Place::IntelShader => join(local().and_then(|l| l.parent().map(|p| p.join("LocalLow"))), &["Intel", "ShaderCache"]),
        Place::D3dShader => join(local(), &["D3DSCache"]),
        Place::SteamShader => join(lostbyte_core::classify::installed::steam_dir(), &["steamapps", "shadercache"]),
        Place::UserTemp | Place::WindowsTemp | Place::Recent | Place::Prefetch => None,
    }
}

/// Whether the folder that `TEMP` names is one for temporary files. The setting can be anything,
/// and a wrong one (`C:\Users\Ann`, `C:\Windows\System32`) must not get that folder emptied. So
/// its own name has to say it, or it is a session's number inside such a folder (`Temp\2`), and
/// nobody's profile counts, whatever their name.
fn is_for_temp(p: &Path) -> bool {
    const NAMES: [&str; 5] = ["temp", "tmp", "temporary", "temp files", "temporary files"];
    let (Some(name), Some(folder)) = (p.file_name(), p.parent()) else { return false };
    let name = name.to_string_lossy().to_lowercase();
    if name.bytes().all(|c| c.is_ascii_digit()) {
        return is_for_temp(folder);
    }
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    let users = std::env::var_os("USERPROFILE").map(PathBuf::from).and_then(|u| u.parent().map(Path::to_path_buf));
    let profile = folder.file_name().is_some_and(|n| n.eq_ignore_ascii_case("users")) || users.is_some_and(|u| same(&u, folder));
    NAMES.contains(&name.as_str())
        && !profile
        && lostbyte_core::classify::path_label_here(p) != lostbyte_core::classify::Label::Windows
}

/// Refuses drive roots and very short paths, so a strange `TEMP=C:\` can never empty a drive.
pub fn safe_to_empty(p: &Path) -> bool {
    p.is_absolute() && p.components().filter(|c| matches!(c, Component::Normal(_))).count() >= 2
}

#[cfg(windows)]
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: `raw` receives a CoTaskMem string that is freed below on every path.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw) };
    let out = if hr >= 0 && !raw.is_null() {
        // SAFETY: on success `raw` is a NUL-terminated UTF-16 string.
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        let wide = unsafe { std::slice::from_raw_parts(raw, len) };
        Some(PathBuf::from(std::ffi::OsString::from_wide(wide)))
    } else {
        None
    };
    // SAFETY: freeing null is allowed.
    unsafe { CoTaskMemFree(raw as *const _) };
    out.filter(|p| p.is_absolute())
}

#[cfg(windows)]
fn windows_dir() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Windows)
        .or_else(|| std::env::var_os("SystemRoot").map(PathBuf::from))
}

#[cfg(windows)]
fn recent_dir() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Recent).or_else(|| {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Microsoft").join("Windows").join("Recent"))
    })
}

#[cfg(not(windows))]
fn windows_dir() -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
fn recent_dir() -> Option<PathBuf> {
    None
}

/// Changed or created within `keep`. The creation time matters because an installer unpacks
/// its files with their build date, so a file it needs right now can look years old.
fn is_recent(meta: &fs::Metadata, keep: Option<Duration>, now: SystemTime) -> bool {
    let Some(keep) = keep else { return false };
    // A time in the future counts as recent too.
    let within = |t: SystemTime| now.duration_since(t).map_or(true, |age| age < keep);
    meta.modified().is_ok_and(within) || (cfg!(windows) && meta.created().is_ok_and(within))
}

/// What a folder holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub files: u64,
    pub bytes: u64,
    /// Files kept because they changed recently (included in `files` / `bytes`).
    pub recent_files: u64,
    pub recent_bytes: u64,
}

impl Stats {
    /// What a clean could free at most.
    pub fn removable_bytes(&self) -> u64 {
        self.bytes.saturating_sub(self.recent_bytes)
    }
}

/// Counts the files under `dir` (links are not followed), and lists those that a clean would keep
/// because they changed recently, with their sizes. Fails when `dir` itself cannot be read, for
/// example without administrator rights.
pub fn measure(dir: &Path, keep: Option<Duration>, now: SystemTime) -> io::Result<(Stats, Vec<(PathBuf, u64)>)> {
    let kept = Mutex::new(Vec::new());
    let note = |path: PathBuf, size| kept.lock().unwrap_or_else(PoisonError::into_inner).push((path, size));
    let stats = measure_dir(dir, keep, now, true, &note)?;
    let mut kept = kept.into_inner().unwrap_or_else(PoisonError::into_inner);
    // The threads finish in any order.
    kept.sort_unstable();
    Ok((stats, kept))
}

fn measure_dir(dir: &Path, keep: Option<Duration>, now: SystemTime, root: bool, kept: &(impl Fn(PathBuf, u64) + Sync)) -> io::Result<Stats> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if root => return Err(e),
        Err(_) => return Ok(Stats::default()),
    };
    let mut stats = Stats::default();
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if is_link(&meta) {
            continue;
        }
        if meta.is_dir() {
            subdirs.push(entry.path());
        } else {
            stats.files += 1;
            stats.bytes += meta.len();
            if is_recent(&meta, keep, now) {
                stats.recent_files += 1;
                stats.recent_bytes += meta.len();
                kept(entry.path(), meta.len());
            }
        }
    }
    if subdirs.len() >= 2 {
        let sub_stats: Vec<Stats> = subdirs
            .par_iter()
            .filter_map(|p| measure_dir(p, keep, now, false, kept).ok())
            .collect();
        for s in sub_stats {
            stats.files += s.files;
            stats.bytes += s.bytes;
            stats.recent_files += s.recent_files;
            stats.recent_bytes += s.recent_bytes;
        }
    } else {
        for p in subdirs {
            if let Ok(s) = measure_dir(&p, keep, now, false, kept) {
                stats.files += s.files;
                stats.bytes += s.bytes;
                stats.recent_files += s.recent_files;
                stats.recent_bytes += s.recent_bytes;
            }
        }
    }
    Ok(stats)
}

/// What a clean did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Bytes that came back: a file with several names (hard links) counts once, when all are gone.
    pub freed: u64,
    pub deleted: u64,
    /// Files that could not be deleted (in use, locked or no permission).
    pub in_use: u64,
    /// Files kept because they changed recently.
    pub recent: u64,
    /// Links left alone.
    pub links: u64,
}

impl Report {
    pub fn skipped(&self) -> u64 {
        self.in_use + self.recent + self.links
    }

    pub fn add(&mut self, o: &Report) {
        self.freed += o.freed;
        self.deleted += o.deleted;
        self.in_use += o.in_use;
        self.recent += o.recent;
        self.links += o.links;
    }
}

/// Deletes what is inside `dir` under the rules in the module docs. `cancel` stops between files. Fails only when `dir` cannot be read or is not a
/// safe folder to empty.
pub fn clean(
    dir: &Path,
    keep: Option<Duration>,
    now: SystemTime,
    cancel: &AtomicBool,
    freed: &Freed,
) -> io::Result<Report> {
    if !safe_to_empty(dir) {
        return Err(io::Error::other(format!("{} is not a folder LostByte empties", dir.display())));
    }
    let meta = fs::symlink_metadata(dir)?;
    if is_link(&meta) || !meta.is_dir() {
        return Err(io::Error::other(format!("{} is not a plain folder", dir.display())));
    }
    let dir = Dir::open(dir)?;
    let mut report = Report::default();
    clean_dir(&dir, keep, now, cancel, freed, &mut report)?;
    Ok(report)
}

/// Fails when `dir` cannot be listed.
fn clean_dir(
    dir: &Dir,
    keep: Option<Duration>,
    now: SystemTime,
    cancel: &AtomicBool,
    freed: &Freed,
    r: &mut Report,
) -> io::Result<()> {
    for entry in dir.entries()? {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let name = &entry.name;
        // The entry itself, never what a link points to.
        let Ok(meta) = dir.look(name) else {
            r.in_use += 1;
            continue;
        };
        if is_link(&meta) {
            r.links += 1;
            continue;
        }
        if meta.is_dir() {
            if dir.dir(name).and_then(|inside| clean_dir(&inside, keep, now, cancel, freed, r)).is_err() {
                r.in_use += 1;
            }
            // Only goes when empty: a folder still holding kept files stays. So does a recent one,
            // which a program may have made for what it is about to write.
            if !is_recent(&meta, keep, now) {
                let _ = dir.remove_empty(name);
            }
            continue;
        }
        if is_recent(&meta, keep, now) {
            r.recent += 1;
            continue;
        }
        // Looked at again once open: it may have been swapped since.
        let plain = |m: &fs::Metadata| !is_link(m) && !m.is_dir() && !is_recent(m, keep, now);
        let deleted = match dir.item(name) {
            Ok(item) if plain(&item.meta) => freed.delete(item).ok(),
            _ => None,
        };
        if let Some(bytes) = deleted {
            r.deleted += 1;
            r.freed += bytes;
        } else {
            r.in_use += 1;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- History log

/// [`LogEntry::place`] of what was deleted for good on Analyze or in the preview, and of a build
/// folder; otherwise it names the temporary-file folder.
pub const ERASED: &str = "Deleted permanently";
pub const BUILD: &str = "Build folder";
pub const BIN: &str = "Recycle Bin";

/// One temp clean, as listed in History (cannot be undone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Unix seconds.
    pub time: u64,
    pub place: String,
    pub path: String,
    pub freed: u64,
    pub deleted: u64,
    pub skipped: u64,
}

/// The temp-clean log next to the change journal.
pub fn log_path(journal: &Path) -> PathBuf {
    journal.with_file_name("temp-cleanup.jsonl")
}

pub fn append_log(path: &Path, entry: &LogEntry) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_vec(entry).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(&line)?;
    f.sync_data()
}

/// Every logged clean, oldest first; unreadable lines are skipped.
pub fn read_log(path: &Path) -> Vec<LogEntry> {
    let Ok(f) = fs::File::open(path) else { return Vec::new() };
    io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn write(p: &Path, len: usize) {
        if let Some(d) = p.parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(p, vec![7u8; len]).unwrap();
    }

    fn age(p: &Path, by: Duration) {
        let mut open = fs::OpenOptions::new();
        // Folders open only with this flag.
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut open, windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS);
        let f = open.write(true).open(p).unwrap();
        let t = SystemTime::now() - by;
        let times = fs::FileTimes::new().set_modified(t);
        #[cfg(windows)]
        let times = std::os::windows::fs::FileTimesExt::set_created(times, t);
        f.set_times(times).unwrap();
    }

    /// Installers unpack files with the date they were built, not the date they arrived.
    #[cfg(windows)]
    #[test]
    fn keeps_a_just_created_file_with_an_old_modified_date() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        let f = dir.join("setup").join("just-unpacked.dll");
        write(&f, 10);
        fs::OpenOptions::new().write(true).open(&f).unwrap().set_modified(SystemTime::now() - OLD).unwrap();
        let meta = fs::metadata(&f).unwrap();
        let day = Some(Duration::from_secs(24 * 3600));
        assert!(is_recent(&meta, day, SystemTime::now()));
        assert!(!is_recent(&meta, None, SystemTime::now()));
        let mut r = Report::default();
        clean_dir(&Dir::open(&dir).unwrap(), day, SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0)), &mut r).unwrap();
        assert!(f.exists());
        assert_eq!((r.deleted, r.recent), (0, 1));
        age(&f, OLD);
        assert!(!is_recent(&fs::metadata(&f).unwrap(), day, SystemTime::now()));
    }

    const OLD: Duration = Duration::from_secs(3 * 24 * 3600);

    /// Makes a directory link (a junction on Windows, a symlink elsewhere). `false` if the
    /// system refused.
    fn dir_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn cleans_old_files_keeps_recent_and_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        let (a, b, c) = (dir.join("a.tmp"), dir.join("sub").join("b.log"), dir.join("fresh.msi"));
        write(&a, 100);
        write(&b, 50);
        write(&c, 30);
        age(&a, OLD);
        age(&b, OLD);
        let ro = dir.join("readonly.tmp");
        write(&ro, 10);
        age(&ro, OLD);
        let mut p = fs::metadata(&ro).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(&ro, p).unwrap();

        let now = SystemTime::now();
        let (m, kept) = measure(&dir, Some(KEEP_NEWER_THAN), now).unwrap();
        assert_eq!((m.files, m.bytes, m.recent_files, m.recent_bytes), (4, 190, 1, 30));
        assert_eq!(m.removable_bytes(), 160);
        assert_eq!(kept, [(c.clone(), 30)]);

        let freed = AtomicU64::new(0);
        let r = clean(&dir, Some(KEEP_NEWER_THAN), now, &AtomicBool::new(false), &Freed::new(&freed)).unwrap();
        assert_eq!((r.deleted, r.freed, r.recent, r.in_use), (3, 160, 1, 0));
        assert_eq!(freed.load(Ordering::Relaxed), 160);
        assert!(dir.is_dir(), "the folder itself stays");
        assert!(c.exists(), "recent file kept");
        assert!(!a.exists() && !b.exists() && !ro.exists());
        assert!(dir.join("sub").exists(), "it is as recent as the files that are kept");
        age(&dir.join("sub"), OLD);
        let gone = clean(&dir, Some(KEEP_NEWER_THAN), now, &AtomicBool::new(false), &Freed::new(&freed)).unwrap();
        assert_eq!((gone.deleted, gone.recent), (0, 1));
        assert!(!dir.join("sub").exists(), "an old empty subfolder goes");
    }

    /// Old folders go with their old files, however deep, and every recent folder stays.
    #[test]
    fn a_folder_a_program_just_made_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        let old = dir.join("old").join("deeper");
        write(&old.join("x.log"), 5);
        age(&old.join("x.log"), OLD);
        age(&old, OLD);
        age(&dir.join("old"), OLD);
        // Made just now by an installer, and nothing in it yet.
        fs::create_dir_all(dir.join("is-AB12.tmp").join("unpacked")).unwrap();
        let r = clean(&dir, Some(KEEP_NEWER_THAN), SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0))).unwrap();
        assert_eq!((r.deleted, r.in_use), (1, 0));
        assert!(dir.join("is-AB12.tmp").join("unpacked").is_dir());
        assert!(!dir.join("old").exists());
    }

    #[test]
    fn without_an_age_rule_everything_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Recent");
        write(&dir.join("x.lnk"), 5);
        write(&dir.join("AutomaticDestinations").join("y.automaticDestinations-ms"), 7);
        let r = clean(&dir, None, SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0))).unwrap();
        assert_eq!((r.deleted, r.freed, r.recent), (2, 12, 0));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn links_are_not_followed_out_of_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        let outside = tmp.path().join("precious");
        write(&outside.join("keep.doc"), 40);
        age(&outside.join("keep.doc"), OLD);
        fs::create_dir_all(&dir).unwrap();
        if !dir_link(&dir.join("link"), &outside) {
            eprintln!("skipped: could not create a directory link");
            return;
        }
        let (m, _) = measure(&dir, Some(KEEP_NEWER_THAN), SystemTime::now()).unwrap();
        assert_eq!(m.files, 0, "the link's target is not counted");
        let r = clean(&dir, Some(KEEP_NEWER_THAN), SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0)))
            .unwrap();
        assert_eq!((r.deleted, r.links), (0, 1));
        assert!(outside.join("keep.doc").exists(), "nothing outside the folder is touched");
        assert!(fs::symlink_metadata(dir.join("link")).is_ok(), "the link itself is left alone");
    }

    #[cfg(windows)]
    #[test]
    fn locked_files_are_skipped() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        let locked = dir.join("in-use.tmp");
        let free = dir.join("free.tmp");
        write(&locked, 20);
        write(&free, 10);
        age(&locked, OLD);
        age(&free, OLD);
        // No sharing: nobody else may read, write or delete it while this handle is open.
        let handle = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();
        let r = clean(&dir, Some(KEEP_NEWER_THAN), SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0)))
            .unwrap();
        assert_eq!((r.deleted, r.in_use, r.freed), (1, 1, 10));
        assert_eq!(r.skipped(), 1);
        drop(handle);
        assert!(locked.exists());
    }

    #[test]
    fn cancel_stops_between_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Temp");
        write(&dir.join("a"), 1);
        let r = clean(&dir, None, SystemTime::now(), &AtomicBool::new(true), &Freed::new(&AtomicU64::new(0))).unwrap();
        assert_eq!(r.deleted, 0);
    }

    #[test]
    fn roots_and_links_are_refused() {
        assert!(!safe_to_empty(Path::new(if cfg!(windows) { "C:\\" } else { "/" })));
        assert!(!safe_to_empty(Path::new("relative\\Temp")));
        let one = if cfg!(windows) { "C:\\Temp" } else { "/tmp" };
        assert!(!safe_to_empty(Path::new(one)));
        let tmp = tempfile::tempdir().unwrap();
        assert!(clean(Path::new(one), None, SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0))).is_err());
        let real = tmp.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("linked");
        if dir_link(&link, &real) {
            assert!(clean(&link, None, SystemTime::now(), &AtomicBool::new(false), &Freed::new(&AtomicU64::new(0))).is_err());
        }
        assert!(measure(&tmp.path().join("missing"), None, SystemTime::now()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_wrong_temp_setting_empties_nothing() {
        let win = windows_dir().unwrap();
        let system = win.ancestors().last().unwrap().to_path_buf();
        for bad in [
            "Users\\Ann",
            "Users\\Ann\\Documents",
            "Program Files\\Game",
            "Games\\Template",
            "Work\\Attempt 2",
            // Only a folder above is named so.
            "Users\\Temp\\Documents",
            "Temp Projects\\work",
            "Ann\\Temp\\work",
            "Work\\Temp Projects",
            // Somebody called Temp.
            "Users\\Temp",
            "Users\\tmp\\2",
            "Work\\2",
        ] {
            assert!(!is_for_temp(&system.join(bad)), "{bad}");
        }
        for bad in ["System32", "SysWOW64\\drivers", "WinSxS\\Temp"] {
            assert!(!is_for_temp(&win.join(bad)), "{bad}");
        }
        for good in ["Users\\Ann\\AppData\\Local\\Temp", "Users\\ANN~1\\AppData\\Local\\Temp\\2", "Users\\Temp\\AppData\\Local\\Temp", "Cache\\tmp", "Ann\\TEMP", "Ann\\Temporary files"] {
            assert!(is_for_temp(&system.join(good)), "{good}");
        }
        assert!(is_for_temp(&win.join("Temp")));
        // Wherever this PC keeps its profiles.
        let profile = PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
        assert!(!is_for_temp(&profile) && !is_for_temp(&profile.with_file_name("Temp")));
    }

    /// Folders of random shape, with links that lead out of them at every depth: a clean takes
    /// exactly the old files inside, and nothing outside changes.
    #[test]
    fn a_clean_never_leaves_its_folder() {
        let mut seed = 5u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below
        };
        let mut links = 0;
        for round in 0..40 {
            let tmp = tempfile::tempdir().unwrap();
            let (dir, outside) = (tmp.path().join("Temp"), tmp.path().join("Temp2"));
            // Next to the folder, with nearly its name, and as old as what goes.
            let precious: Vec<PathBuf> = ["a.tmp", "sub/b.tmp", "sub/deep/c.tmp"].iter().map(|f| outside.join(f)).collect();
            for f in &precious {
                write(f, 10);
                age(f, OLD);
            }
            fs::create_dir(&dir).unwrap();
            let mut folders = vec![dir.clone()];
            let (mut old, mut new, mut ours) = (Vec::new(), Vec::new(), Vec::new());
            for i in 0..25 {
                let place = folders[random(folders.len() as u64) as usize].join(format!("n{i}"));
                match random(10) {
                    0..=3 => {
                        fs::create_dir(&place).unwrap();
                        folders.push(place);
                    }
                    4..=6 => {
                        write(&place, 5);
                        age(&place, OLD);
                        old.push(place);
                    }
                    7..=8 => {
                        write(&place, 5);
                        new.push(place);
                    }
                    _ if ours.len() < 2 && dir_link(&place, &if random(2) == 0 { outside.clone() } else { outside.join("sub") }) => ours.push(place),
                    _ => {}
                }
            }
            links += ours.len();
            let freed = AtomicU64::new(0);
            let r = clean(&dir, Some(KEEP_NEWER_THAN), SystemTime::now(), &AtomicBool::new(false), &Freed::new(&freed)).unwrap();
            let counts = (r.deleted, r.recent, r.links, r.freed);
            assert_eq!(counts, (old.len() as u64, new.len() as u64, ours.len() as u64, 5 * old.len() as u64), "round {round}");
            assert!(old.iter().all(|f| !f.exists()), "round {round}: an old file stayed");
            assert!(new.iter().all(|f| f.exists()), "round {round}: a recent file went");
            assert!(ours.iter().all(|l| fs::symlink_metadata(l).is_ok()), "round {round}: a link went");
            assert!(precious.iter().all(|f| fs::read(f).is_ok_and(|d| d == [7u8; 10])), "round {round}: a file outside changed");
        }
        assert!(links > 20, "{links} links made");
    }

    #[cfg(windows)]
    #[test]
    fn places_resolve_on_windows() {
        let temp = path_of(Place::UserTemp).expect("temp");
        assert!(temp.is_absolute());
        let wt = path_of(Place::WindowsTemp).expect("windows temp");
        assert!(wt.ends_with("Temp") && wt.parent().unwrap().join("System32").is_dir());
        assert!(path_of(Place::Prefetch).unwrap().ends_with("Prefetch"));
        let recent = path_of(Place::Recent).expect("recent");
        assert!(recent.ends_with("Recent"), "{}", recent.display());
        assert!(Place::ALL.iter().filter(|p| p.ticked_by_default()).count() == 2);
        for p in Place::ALL.iter().filter(|p| p.is_shader_cache()) {
            assert!(!p.ticked_by_default(), "{p:?} must start unticked");
            assert_eq!(p.note(), SHADER_NOTE);
            assert!(p.keep_newer_than().is_none());
            if let Some(dir) = path_of(*p) {
                assert!(dir.is_dir() && safe_to_empty(&dir), "{}", dir.display());
            }
        }
        assert!(Place::WindowsTemp.needs_admin() && !Place::Recent.needs_admin());
    }

    #[test]
    fn log_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = log_path(&tmp.path().join("x").join("journal.jsonl"));
        assert!(read_log(&path).is_empty());
        let e = LogEntry { time: 5, place: "Prefetch".into(), path: "C:\\Windows\\Prefetch".into(), freed: 9, deleted: 2, skipped: 1 };
        append_log(&path, &e).unwrap();
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"garbage\n").unwrap();
        append_log(&path, &LogEntry { time: 6, ..e.clone() }).unwrap();
        let back = read_log(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0], e);
    }
}
