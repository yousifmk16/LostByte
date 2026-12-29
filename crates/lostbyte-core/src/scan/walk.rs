//! Folder-walk scanner: works on any drive and without admin rights, but is slower than
//! reading the MFT on a full NTFS drive. Folders are listed in parallel with rayon; on Windows
//! each folder is opened relative to its parent's handle and read with
//! `GetFileInformationByHandleEx` into a large buffer, which returns names, sizes, times,
//! attributes and file ids together.
//!
//! A file with several hard links is counted once, like the MFT scan: entries sharing a file
//! id keep only the first one in walk order. That is done on local NTFS and ReFS volumes only
//! (on Unix, by device and inode): a network share can span server volumes whose ids repeat.
//! Symlinks, junctions and mount points are skipped.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;

use super::live::{Seen, Spot};
use super::{Progress, ScanError, ScanResult};
use crate::tree::{FlatEntries, NO_PARENT, NodeId, Tree};

#[cfg(not(windows))]
use self::portable as sys;
#[cfg(windows)]
use self::win as sys;

/// Walks `root` and builds a tree. `progress` is bumped as entries are found; setting
/// `progress.cancel` stops the walk with [`ScanError::Cancelled`].
pub fn scan(root: &Path, progress: &Progress) -> Result<ScanResult, ScanError> {
    scan_records(root, progress).map(|(result, _)| result)
}

/// The entries a walk found, from which its cache is made.
pub struct Walked {
    /// The root first; parents by their place in this list.
    pub entries: FlatEntries,
    /// File id of each entry, 0 when unknown.
    pub ids: Vec<u128>,
    /// The other names of files with several: the entry, its folder there and its name there.
    pub links: Vec<(NodeId, NodeId, Box<str>)>,
    pub skipped: u64,
}

/// [`scan`], with the entries the tree was built from.
pub fn scan_records(root: &Path, progress: &Progress) -> Result<(ScanResult, Walked), ScanError> {
    let walked = match walk_pool() {
        Some(pool) => pool.install(|| scan_here(root, progress)),
        None => scan_here(root, progress),
    }?;
    // Listing is done: from here on more threads do help.
    let build = || finish(if sys::ids_are_unique(root) { merge_hard_links(walked) } else { walked });
    Ok(match scan_pool() {
        Some(pool) => pool.install(build),
        None => build(),
    })
}

type Pool = std::sync::OnceLock<Option<rayon::ThreadPool>>;

/// All threads that scan.
pub(crate) fn scan_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: Pool = Pool::new();
    pool(&POOL, 24, "scan")
}

/// The threads a walk starts with. Windows opens folders one after the other in part: with more
/// than about eight threads they only get in each other's way, unless they wait for the disk.
/// [`Pace`] notices that and calls in all of them.
fn walk_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: Pool = Pool::new();
    pool(&POOL, 8, "walk")
}

fn pool(at: &'static Pool, most: usize, name: &'static str) -> Option<&'static rayon::ThreadPool> {
    at.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, most);
        rayon::ThreadPoolBuilder::new().num_threads(n).thread_name(move |i| format!("lostbyte-{name}-{i}")).build().ok()
    })
    .as_ref()
}

fn scan_here(root: &Path, progress: &Progress) -> Result<Walked, ScanError> {
    let meta = fs::symlink_metadata(root).map_err(|e| ScanError::Io(root.display().to_string(), e))?;
    if meta.is_file()
        && let (Some(parent), Some(name)) = (root.parent().filter(|p| !p.as_os_str().is_empty()), root.file_name())
    {
        let pmeta = fs::metadata(parent).map_err(|e| ScanError::Io(parent.display().to_string(), e))?;
        let (folder, name) = (parent.display().to_string(), name.to_string_lossy());
        let mut entries = FlatEntries::with_capacity(2, folder.len() + name.len());
        entries.push(&folder, NO_PARENT, 0, mtime(&pmeta), true, false);
        entries.push(&name, 0, meta.len(), mtime(&meta), false, false);
        progress.found.store(2, Ordering::Relaxed);
        return Ok(Walked { ids: vec![0; entries.len()], entries, links: Vec::new(), skipped: 0 });
    }
    if !meta.is_dir() {
        return Err(ScanError::NotADirectory(root.display().to_string()));
    }
    let ctx = Ctx { progress, errors: AtomicU64::new(0), store: Store::new(), pace: Pace::new() };
    let listing = walk_dir(sys::root_path(root), progress.live.begin(root).as_ref(), &ctx);
    if progress.cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    let (entries, ids) = flatten(&root.display().to_string(), mtime(&meta), listing, &ctx.store.into_blocks());
    let skipped = ctx.errors.into_inner();
    let walked = Walked { entries, ids, links: Vec::new(), skipped };
    Ok(walked)
}

fn finish(walked: Walked) -> (ScanResult, Walked) {
    let tree = Tree::build_from(&walked.entries, 0);
    (ScanResult { tree, method: super::Method::Walk, skipped: walked.skipped }, walked)
}

struct Ctx<'a> {
    progress: &'a Progress,
    errors: AtomicU64,
    store: Store,
    pace: Pace,
}

/// Notices when the threads that list folders mostly wait for the disk.
struct Pace {
    slow: AtomicBool,
    folders: AtomicU64,
    /// Clock ticks spent listing, and those of them in which the thread was running.
    ticks: AtomicU64,
    busy: AtomicU64,
}

impl Pace {
    /// Folders listed between two looks at the clock.
    const LOOK: u64 = 1024;

    fn new() -> Pace {
        let zero = || AtomicU64::new(0);
        Pace { slow: AtomicBool::new(false), folders: zero(), ticks: zero(), busy: zero() }
    }

    fn time<T>(&self, list: impl FnOnce() -> T) -> T {
        if self.slow.load(Ordering::Relaxed) {
            return list();
        }
        let from = sys::ticks();
        let out = list();
        if let (Some(from), Some(to)) = (from, sys::ticks()) {
            self.count(to.0.saturating_sub(from.0), to.1.saturating_sub(from.1));
        }
        out
    }

    fn count(&self, ticks: u64, busy: u64) {
        self.ticks.fetch_add(ticks, Ordering::Relaxed);
        self.busy.fetch_add(busy, Ordering::Relaxed);
        if self.folders.fetch_add(1, Ordering::Relaxed) % Self::LOOK == Self::LOOK - 1 {
            let (ticks, busy) = (self.ticks.swap(0, Ordering::Relaxed), self.busy.swap(0, Ordering::Relaxed));
            if busy < ticks / 2 {
                self.slow.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Runs `walk` on all threads when the disk is slow, else on the few that walk already.
    fn run<T: Send>(&self, walk: impl FnOnce() -> T + Send) -> T {
        match scan_pool().filter(|_| self.slow.load(Ordering::Relaxed)) {
            // Does nothing on a thread that is one of them.
            Some(all) => all.install(walk),
            None => walk(),
        }
    }
}

/// One folder's contents: where its items are in the [`Store`]. `subdirs[k]` is the listing of the
/// k-th folder among them.
#[derive(Default)]
struct Listing {
    block: u32,
    first: u32,
    count: u32,
    /// Where its names start.
    names: u32,
    subdirs: Vec<Listing>,
}

/// Packed, as there are millions of them.
#[derive(Clone, Copy)]
#[repr(Rust, packed(8))]
struct Item {
    /// File id, 0 when unknown.
    id: u128,
    size: u64,
    modified: i64,
    /// Where the name ends, counted from the first name of the folder. It starts where the one
    /// before ends.
    name_end: u32,
    is_dir: bool,
    hidden: bool,
}

/// The items with their names, which lie one after the other in `names`.
fn named<'a>(items: &'a [Item], names: &'a str) -> impl Iterator<Item = (&'a str, &'a Item)> + Clone {
    items.iter().scan(0, |from, item| {
        let name = &names[*from..item.name_end as usize];
        *from = item.name_end as usize;
        Some((name, item))
    })
}

/// Many folders' items.
struct Block {
    number: u32,
    items: Vec<Item>,
    names: String,
}

impl Block {
    fn listed(&self, l: &Listing) -> impl Iterator<Item = (&str, &Item)> + Clone {
        named(&self.items[l.first as usize..][..l.count as usize], &self.names[l.names as usize..])
    }
}

/// Everything a walk found, in few large blocks: Windows takes these back at once when the walk is
/// done. Small pieces of memory would leave holes that are never given back.
struct Store {
    /// The block that each thread is filling.
    open: Vec<Mutex<Option<Block>>>,
    full: Mutex<Vec<Block>>,
    blocks: AtomicU32,
}

impl Store {
    /// Together more than a megabyte each, which is when Windows keeps memory apart from the rest.
    const ITEMS: usize = 1 << 15;
    const NAMES: usize = 1 << 20;

    fn new() -> Store {
        let open = (0..32).map(|_| Mutex::new(None)).collect();
        Store { open, full: Mutex::new(Vec::new()), blocks: AtomicU32::new(0) }
    }

    fn keep(&self, items: &[Item], names: &str) -> Listing {
        if items.is_empty() {
            return Listing::default();
        }
        // Threads of two pools can meet here; then one waits a moment.
        let at = rayon::current_thread_index().unwrap_or(0) % self.open.len();
        let mut open = lock(&self.open[at]);
        let fits = |b: &Block| b.items.len() + items.len() <= b.items.capacity() && b.names.len() + names.len() <= b.names.capacity();
        if !open.as_ref().is_some_and(fits) {
            let new = Block {
                number: self.blocks.fetch_add(1, Ordering::Relaxed),
                items: Vec::with_capacity(items.len().max(Self::ITEMS)),
                names: String::with_capacity(names.len().max(Self::NAMES)),
            };
            lock(&self.full).extend(open.replace(new));
        }
        let block = open.as_mut().expect("just made");
        let listing = Listing {
            block: block.number,
            first: block.items.len() as u32,
            count: items.len() as u32,
            names: block.names.len() as u32,
            subdirs: Vec::new(),
        };
        block.items.extend_from_slice(items);
        block.names.push_str(names);
        listing
    }

    /// All blocks, in the order of their numbers.
    fn into_blocks(self) -> Vec<Block> {
        let mut all = self.full.into_inner().unwrap_or_else(|e| e.into_inner());
        all.extend(self.open.into_iter().filter_map(|o| o.into_inner().unwrap_or_else(|e| e.into_inner())));
        all.sort_unstable_by_key(|b| b.number);
        all
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    /// Where a folder is read to, before it is put in a block.
    static READ: std::cell::RefCell<(Vec<Item>, String)> = const { std::cell::RefCell::new((Vec::new(), String::new())) };
}

/// What a platform lister reports for one entry.
struct Found<'a> {
    name: &'a str,
    size: u64,
    is_dir: bool,
    hidden: bool,
    modified: i64,
    id: u128,
}

/// `spot`: where this folder counts in [`super::live`], when somebody looks.
fn walk_dir(path: sys::DirPath, spot: Option<&Arc<Spot>>, ctx: &Ctx) -> Listing {
    if ctx.progress.cancel.load(Ordering::Relaxed) {
        return Listing::default();
    }
    let mut sub_paths = Vec::new();
    let (mut listing, spots) = READ.with_borrow_mut(|(items, names)| {
        items.clear();
        names.clear();
        let errors = ctx.pace.time(|| {
            let mut found = |f: Found| {
                names.push_str(f.name);
                let name_end = u32::try_from(names.len()).expect("the names of one folder exceeded 4 GiB");
                items.push(Item { id: f.id, size: f.size, modified: f.modified, name_end, is_dir: f.is_dir, hidden: f.hidden });
            };
            sys::list(path, &mut found, &mut sub_paths)
        });
        if errors > 0 {
            ctx.errors.fetch_add(errors, Ordering::Relaxed);
        }
        ctx.progress.found.fetch_add(items.len() as u64, Ordering::Relaxed);
        let seen = named(items, names).map(|(name, i)| Seen { name, size: i.size, is_dir: i.is_dir, hidden: i.hidden });
        let spots = spot.map(|s| ctx.progress.live.folder(s, seen)).unwrap_or_default();
        (ctx.store.keep(items, names), spots)
    });
    listing.subdirs = match sub_paths.len() {
        0 => Vec::new(),
        1 => vec![walk_dir(sub_paths.pop().unwrap(), spots.first(), ctx)],
        _ => ctx.pace.run(|| sub_paths.into_par_iter().enumerate().map(|(i, p)| walk_dir(p, spots.get(i), ctx)).collect()),
    };
    listing
}

/// Lays the listings out as one entry list (parents by index), the root called `root` first.
fn flatten(root: &str, modified: i64, listing: Listing, blocks: &[Block]) -> (FlatEntries, Vec<u128>) {
    let count = 1 + blocks.iter().map(|b| b.items.len()).sum::<usize>();
    let mut entries = FlatEntries::with_capacity(count, root.len() + blocks.iter().map(|b| b.names.len()).sum::<usize>());
    let mut ids = Vec::with_capacity(count);
    entries.push(root, NO_PARENT, 0, modified, true, false);
    ids.push(0u128);
    let mut stack = vec![(listing, 0 as NodeId)];
    while let Some((mut l, parent)) = stack.pop() {
        // Nothing in it, or not read as the scan was stopped.
        if l.count == 0 {
            continue;
        }
        let mut subs = std::mem::take(&mut l.subdirs).into_iter();
        for (name, i) in blocks[l.block as usize].listed(&l) {
            if i.is_dir {
                stack.push((subs.next().unwrap_or_default(), entries.len() as NodeId));
            }
            entries.push(name, parent, i.size, i.modified, i.is_dir, i.hidden);
            ids.push(i.id);
        }
    }
    (entries, ids)
}

/// The ids of files that may be there more than once, with their places: all that are, and a few
/// that are not. Few files have several names, so this saves sorting a list of every file.
fn maybe_repeated(ids: &[u128], is_file: impl Fn(usize) -> bool) -> Vec<(u128, NodeId)> {
    // One bit for each id by its last digits, which on an NTFS drive are the number of the file.
    let bits = (ids.len() * 8).next_power_of_two().max(64);
    let place = |id: u128| (id as usize & (bits - 1), 1u64 << (id as usize & 63));
    let (mut once, mut again) = (vec![0u64; bits / 64], vec![0u64; bits / 64]);
    let files = || ids.iter().enumerate().filter(|&(i, &id)| id != 0 && is_file(i));
    for (_, &id) in files() {
        let (at, bit) = place(id);
        again[at / 64] |= once[at / 64] & bit;
        once[at / 64] |= bit;
    }
    drop(once);
    let repeated = |id| {
        let (at, bit) = place(id);
        again[at / 64] & bit != 0
    };
    files().filter(|&(_, &id)| repeated(id)).map(|(i, &id)| (id, i as NodeId)).collect()
}

/// Drops all but the first entry of each group of files sharing a non-zero id (hard links),
/// keeping the largest size seen: NTFS only updates the size in the folder entry of the
/// link that was last written through. The dropped names go to `links`.
fn merge_hard_links(walked: Walked) -> Walked {
    let Walked { mut entries, mut ids, mut links, skipped } = walked;
    let mut keyed = maybe_repeated(&ids, |i| !entries.is_dir(i));
    keyed.par_sort_unstable();
    let mut gone = vec![false; entries.len()];
    for group in keyed.chunk_by(|a, b| a.0 == b.0).filter(|g| g.len() > 1) {
        let first = group[0].1;
        let size = group.iter().map(|&(_, i)| entries.sizes[i as usize]).max().unwrap_or(0);
        entries.sizes[first as usize] = size;
        for &(_, i) in &group[1..] {
            gone[i as usize] = true;
            links.push((first, entries.parents[i as usize], entries.name(i as usize).into()));
        }
    }
    if links.is_empty() {
        return Walked { entries, ids, links, skipped };
    }
    let mut new_index = vec![NO_PARENT; entries.len()];
    let mut next = 0 as NodeId;
    for (i, &g) in gone.iter().enumerate() {
        if !g {
            new_index[i] = next;
            next += 1;
        }
    }
    let place = |old: NodeId| new_index.get(old as usize).copied().unwrap_or(NO_PARENT);
    for (file, parent, _) in &mut links {
        (*file, *parent) = (place(*file), place(*parent));
    }
    // In place: copying more than a million entries takes longer than looking at them.
    for p in &mut entries.parents {
        *p = place(*p);
    }
    entries.remove(&gone);
    let mut left = gone.iter();
    ids.retain(|_| left.next() != Some(&true));
    Walked { entries, ids, links, skipped }
}

#[cfg(windows)]
pub(super) use self::win::{is_ntfs, list_again};

fn mtime(meta: &fs::Metadata) -> i64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::Arc;

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtOpenFile,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, ERROR_SHARING_VIOLATION, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO,
        FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileFullDirectoryInfo,
        FileIdExtdDirectoryInfo, GetDriveTypeW, GetFileInformationByHandleEx, GetVolumeInformationW, GetVolumePathNameW,
        OPEN_EXISTING, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::Threading::GetCurrentThread;
    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;

    use super::Found;
    use crate::scan::records::RECORD_NUMBER_MASK;
    use crate::scan::relist::{Item, Listed};

    /// A folder to list: the scanned root by its full path, or a folder by its name inside
    /// an open parent (which saves the kernel from parsing the whole path again).
    pub enum DirPath {
        Full(Vec<u16>),
        Child(Arc<Handle>, Box<[u16]>),
    }

    pub struct Handle(HANDLE);

    // SAFETY: a kernel handle can be used and closed from any thread.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    const BUF_BYTES: usize = 128 * 1024;
    const UNIX_EPOCH_FILETIME: i64 = 116_444_736_000_000_000;
    const NAME_SURROGATE: u32 = 0x2000_0000;
    const DRIVE_REMOTE: u32 = 4;
    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    thread_local! {
        static BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; BUF_BYTES / 8]);
        static NAME: RefCell<String> = const { RefCell::new(String::new()) };
    }

    pub fn root_path(root: &Path) -> DirPath {
        DirPath::Full(full_path(root))
    }

    /// `root` as an absolute UTF-16 path with the `\\?\` prefix and a trailing NUL.
    pub fn full_path(root: &Path) -> Vec<u16> {
        let abs = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let s = abs.to_string_lossy().replace('/', "\\");
        let full = if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
            s
        } else if let Some(unc) = s.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc}")
        } else {
            format!(r"\\?\{s}")
        };
        full.encode_utf16().chain([0]).collect()
    }

    /// Whether file ids under `root` identify files: a local NTFS or ReFS volume.
    pub fn ids_are_unique(root: &Path) -> bool {
        matches!(file_system(root).as_deref(), Some("NTFS" | "ReFS"))
    }

    pub fn is_ntfs(root: &Path) -> bool {
        file_system(root).as_deref() == Some("NTFS")
    }

    /// The file system of the local volume `root` is on.
    fn file_system(root: &Path) -> Option<String> {
        use std::os::windows::ffi::OsStrExt;
        let abs = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let wide: Vec<u16> = abs.as_os_str().encode_wide().chain([0]).collect();
        let mut volume = [0u16; 1024];
        if unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } == 0 {
            return None;
        }
        if unsafe { GetDriveTypeW(volume.as_ptr()) } == DRIVE_REMOTE {
            return None;
        }
        let mut fs = [0u16; 64];
        let ok = unsafe {
            GetVolumeInformationW(
                volume.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        let len = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
        (ok != 0).then(|| String::from_utf16_lossy(&fs[..len]))
    }

    /// Opens a folder, or tells the error code (0 when there is none).
    fn open(path: DirPath) -> Result<Handle, u32> {
        match path {
            DirPath::Full(p) => {
                let h = unsafe {
                    CreateFileW(
                        p.as_ptr(),
                        FILE_LIST_DIRECTORY,
                        SHARE_ALL,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS,
                        std::ptr::null_mut(),
                    )
                };
                if h == INVALID_HANDLE_VALUE { Err(unsafe { GetLastError() }) } else { Ok(Handle(h)) }
            }
            DirPath::Child(parent, name) => {
                let bytes = u16::try_from(name.len() * 2).map_err(|_| 0u32)?;
                let name = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: name.as_ptr().cast_mut() };
                let attrs = OBJECT_ATTRIBUTES {
                    Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                    RootDirectory: parent.0,
                    ObjectName: &name,
                    Attributes: 0,
                    SecurityDescriptor: std::ptr::null(),
                    SecurityQualityOfService: std::ptr::null(),
                };
                let mut h: HANDLE = std::ptr::null_mut();
                let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
                let status = unsafe {
                    NtOpenFile(
                        &mut h,
                        FILE_LIST_DIRECTORY | SYNCHRONIZE,
                        &attrs,
                        &mut iosb,
                        SHARE_ALL,
                        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_OPEN_REPARSE_POINT,
                    )
                };
                if status >= 0 { Ok(Handle(h)) } else { Err(0) }
            }
        }
    }

    /// Lists one folder, calling `found` for each file and folder (not `.`/`..`, not reparse
    /// points that point elsewhere) and adding its subfolders to `subdirs`. Returns how many
    /// errors were met (0 or 1).
    pub fn list(path: DirPath, found: &mut dyn FnMut(Found), subdirs: &mut Vec<DirPath>) -> u64 {
        let Ok(h) = open(path) else { return 1 };
        read(&Arc::new(h), found, subdirs, &mut None)
    }

    /// [`list`] for an open folder. The id and time of the folder itself go to `me`.
    fn read(h: &Arc<Handle>, found: &mut dyn FnMut(Found), subdirs: &mut Vec<DirPath>, me: &mut Option<(u128, i64)>) -> u64 {
        BUF.with_borrow_mut(|buf| {
            NAME.with_borrow_mut(|name| {
                let mut extended = true;
                let mut first = true;
                loop {
                    let class = if extended { FileIdExtdDirectoryInfo } else { FileFullDirectoryInfo };
                    let ok = unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr().cast(), BUF_BYTES as u32) };
                    if ok == 0 {
                        let err = unsafe { GetLastError() };
                        if err == ERROR_NO_MORE_FILES {
                            return 0;
                        }
                        if first && extended && matches!(err, ERROR_INVALID_PARAMETER | ERROR_INVALID_LEVEL | ERROR_NOT_SUPPORTED) {
                            extended = false;
                            continue;
                        }
                        return 1;
                    }
                    first = false;
                    let mut on_entry = |f: Found, units: &[u16]| {
                        if f.is_dir {
                            subdirs.push(DirPath::Child(Arc::clone(h), units.into()));
                        }
                        found(f);
                    };
                    // SAFETY: u16 is no more aligned than u64 and every bit pattern is a valid u16.
                    let words = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u16>(), buf.len() * 4) };
                    if !parse(words, extended, name, me, &mut on_entry) {
                        return 1;
                    }
                }
            })
        })
    }

    /// The processor's clock, and how many of its ticks this thread has been running.
    #[cfg(target_arch = "x86_64")]
    pub fn ticks() -> Option<(u64, u64)> {
        let mut busy = 0;
        // SAFETY: the pseudo handle of this thread is always valid; reading the clock has no effect.
        unsafe { (QueryThreadCycleTime(GetCurrentThread(), &mut busy) != 0).then(|| (std::arch::x86_64::_rdtsc(), busy)) }
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub fn ticks() -> Option<(u64, u64)> {
        None
    }

    /// Lists the folder at `path` again if it still is record `number` (`root`: of the whole
    /// drive, which does not tell its number).
    pub fn list_again(path: &Path, number: u64, root: bool) -> Listed {
        let h = match open(DirPath::Full(full_path(path))) {
            Ok(h) => Arc::new(h),
            Err(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION) => return Listed::Denied,
            Err(_) => return Listed::Gone,
        };
        let record = |id: u128| id as u64 & RECORD_NUMBER_MASK;
        let (mut items, mut me) = (Vec::new(), None);
        let mut take = |f: Found| {
            items.push(Item { number: record(f.id), name: f.name.into(), size: f.size, is_dir: f.is_dir, hidden: f.hidden, modified: f.modified });
        };
        let errors = read(&h, &mut take, &mut Vec::new(), &mut me);
        match me {
            Some((id, _)) if !root && record(id) != number => Listed::Gone,
            None if !root => Listed::Denied,
            _ if errors > 0 => Listed::Denied,
            me => Listed::Items { modified: me.map_or(0, |(_, t)| t), items },
        }
    }

    /// Walks the chain of directory records the kernel wrote into `buf`, checking every offset
    /// against the buffer. Returns false when the chain is malformed.
    pub(super) fn parse(buf: &[u16], extended: bool, name: &mut String, me: &mut Option<(u128, i64)>, found: &mut dyn FnMut(Found, &[u16])) -> bool {
        use std::mem::offset_of;
        type X = FILE_ID_EXTD_DIR_INFO;
        type F = FILE_FULL_DIR_INFO;
        let (tag_at, name_at) =
            if extended { (offset_of!(X, ReparsePointTag), offset_of!(X, FileName)) } else { (offset_of!(F, EaSize), offset_of!(F, FileName)) };
        let mut at = 0usize;
        loop {
            let fields = (
                u32_at(buf, at + offset_of!(F, NextEntryOffset)),
                u32_at(buf, at + offset_of!(F, FileAttributes)),
                u32_at(buf, at + tag_at),
                u64_at(buf, at + offset_of!(F, EndOfFile)),
                u64_at(buf, at + offset_of!(F, LastWriteTime)),
                u32_at(buf, at + offset_of!(F, FileNameLength)),
            );
            let (Some(next), Some(attrs), Some(tag), Some(size), Some(written), Some(name_len)) = fields else { return false };
            let id = if extended {
                let i = (at + offset_of!(X, FileId)) / 2;
                let Some(w) = buf.get(i..i + 8) else { return false };
                w.iter().rev().fold(0u128, |acc, &u| (acc << 16) | u128::from(u))
            } else {
                0
            };
            let start = (at + name_at) / 2;
            let Some(units) = start.checked_add(name_len as usize / 2).and_then(|end| buf.get(start..end)) else { return false };
            let dots = units == [b'.' as u16] || units == [b'.' as u16, b'.' as u16];
            let surrogate = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && tag & NAME_SURROGATE != 0;
            if units == [b'.' as u16] {
                *me = Some((id, unix_seconds(written as i64)));
            }
            if !dots && !surrogate {
                decode(units, name);
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                let f = Found {
                    name,
                    size: if is_dir { 0 } else { size },
                    is_dir,
                    hidden: attrs & FILE_ATTRIBUTE_HIDDEN != 0,
                    modified: unix_seconds(written as i64),
                    id,
                };
                found(f, units);
            }
            if next == 0 {
                return true;
            }
            if next % 8 != 0 {
                return false;
            }
            at += next as usize;
            if at >= buf.len() * 2 {
                return false;
            }
        }
    }

    fn u32_at(buf: &[u16], byte: usize) -> Option<u32> {
        let i = byte / 2;
        Some(u32::from(*buf.get(i)?) | (u32::from(*buf.get(i + 1)?) << 16))
    }

    fn u64_at(buf: &[u16], byte: usize) -> Option<u64> {
        Some(u64::from(u32_at(buf, byte)?) | (u64::from(u32_at(buf, byte + 4)?) << 32))
    }

    fn decode(units: &[u16], out: &mut String) {
        out.clear();
        if units.iter().all(|&u| u < 0x80) {
            out.extend(units.iter().map(|&u| u as u8 as char));
        } else {
            out.extend(char::decode_utf16(units.iter().copied()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
        }
    }

    pub fn unix_seconds(filetime: i64) -> i64 {
        if filetime < UNIX_EPOCH_FILETIME { 0 } else { (filetime - UNIX_EPOCH_FILETIME) / 10_000_000 }
    }
}

#[cfg(not(windows))]
mod portable {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use super::{Found, mtime};

    pub type DirPath = PathBuf;

    pub fn root_path(root: &Path) -> DirPath {
        root.to_path_buf()
    }

    pub fn ids_are_unique(_root: &Path) -> bool {
        true
    }

    pub fn ticks() -> Option<(u64, u64)> {
        None
    }

    pub fn list(path: DirPath, found: &mut dyn FnMut(Found), subdirs: &mut Vec<DirPath>) -> u64 {
        let Ok(read) = fs::read_dir(&path) else { return 1 };
        let mut errors = 0;
        for entry in read {
            let Ok(entry) = entry else {
                errors += 1;
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                errors += 1;
                continue;
            };
            if !meta.is_dir() && !meta.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if meta.is_dir() {
                subdirs.push(path.join(&*name));
            }
            let id = if meta.is_file() && meta.nlink() > 1 { (u128::from(meta.dev()) << 64) | u128::from(meta.ino()) } else { 0 };
            found(Found { name: &name, size: if meta.is_dir() { 0 } else { meta.len() }, is_dir: meta.is_dir(), hidden: false, modified: mtime(&meta), id });
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lostbyte-walk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn find(t: &Tree, parent: NodeId, name: &str) -> Option<NodeId> {
        t.children(parent).find(|&c| t.name(c) == name)
    }

    #[test]
    fn walks_a_temp_tree() {
        let dir = temp("basic");
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::create_dir_all(dir.join("c")).unwrap();
        fs::write(dir.join("a/b/one.bin"), vec![0u8; 300]).unwrap();
        fs::write(dir.join("a/two.bin"), vec![0u8; 100]).unwrap();
        fs::write(dir.join("c/three.bin"), vec![0u8; 50]).unwrap();
        fs::write(dir.join("top.txt"), vec![0u8; 7]).unwrap();

        let progress = Progress::default();
        let r = scan(&dir, &progress).unwrap();
        let t = &r.tree;
        assert_eq!(t.node(t.root()).size, 457);
        assert_eq!(t.node(t.root()).files, 4);
        assert_eq!(t.len(), 8);
        assert_eq!(progress.found.load(Ordering::Relaxed), 7);
        let names: Vec<_> = t.children(t.root()).map(|c| t.name(c)).collect();
        assert_eq!(names, ["a", "c", "top.txt"]);
        let a = t.children(t.root()).start;
        assert_eq!(t.node(a).size, 400);
        assert_eq!(t.orphans, 0);
        assert_eq!(r.skipped, 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deep_wide_and_unicode_names() {
        let dir = temp("deep");
        let mut p = dir.clone();
        for i in 0..40 {
            p = p.join(format!("level {i} ü"));
        }
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("leaf 日本.txt"), [1u8; 11]).unwrap();
        let wide = dir.join("wide");
        fs::create_dir_all(&wide).unwrap();
        for i in 0..3000 {
            fs::write(wide.join(format!("file-with-a-longish-name-{i:05}.dat")), [0u8; 3]).unwrap();
        }
        let r = scan(&dir, &Progress::default()).unwrap();
        let t = &r.tree;
        assert_eq!(t.node(t.root()).size, 11 + 9000);
        assert_eq!(t.node(t.root()).files, 3001);
        assert_eq!(t.len(), 1 + 40 + 1 + 1 + 3000);
        let mut id = find(t, t.root(), "level 0 ü").unwrap();
        for i in 1..40 {
            id = find(t, id, &format!("level {i} ü")).unwrap();
        }
        let leaf = find(t, id, "leaf 日本.txt").unwrap();
        assert_eq!(t.path_buf(leaf), p.join("leaf 日本.txt"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hard_links_count_once() {
        let dir = temp("links");
        fs::create_dir_all(dir.join("x")).unwrap();
        fs::create_dir_all(dir.join("y")).unwrap();
        fs::write(dir.join("x/big.bin"), [0u8; 1000]).unwrap();
        fs::hard_link(dir.join("x/big.bin"), dir.join("y/link.bin")).unwrap();
        fs::hard_link(dir.join("x/big.bin"), dir.join("y/link2.bin")).unwrap();
        fs::write(dir.join("y/own.bin"), [0u8; 5]).unwrap();
        let r = scan(&dir, &Progress::default()).unwrap();
        let t = &r.tree;
        assert_eq!(t.node(t.root()).size, 1005);
        assert_eq!(t.node(t.root()).files, 2);
        assert_eq!(t.len(), 5);
        assert_eq!(t.orphans, 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn junctions_are_not_followed() {
        let dir = temp("junction");
        fs::create_dir_all(dir.join("real")).unwrap();
        fs::write(dir.join("real/f.bin"), [0u8; 64]).unwrap();
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dir.join("loop"))
            .arg(&dir)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "mklink /J failed");
        let r = scan(&dir, &Progress::default()).unwrap();
        let t = &r.tree;
        assert_eq!(t.node(t.root()).size, 64);
        assert!(find(t, t.root(), "loop").is_none());
        assert_eq!(t.len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let dir = temp("symlink");
        fs::create_dir_all(dir.join("real")).unwrap();
        fs::write(dir.join("real/f.bin"), [0u8; 64]).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let r = scan(&dir, &Progress::default()).unwrap();
        assert_eq!(r.tree.node(r.tree.root()).size, 64);
        assert_eq!(r.tree.len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancel_stops_the_walk() {
        let dir = temp("cancel");
        fs::write(dir.join("f"), [0u8; 1]).unwrap();
        let progress = Progress::default();
        progress.cancel.store(true, Ordering::Relaxed);
        assert!(matches!(scan(&dir, &progress), Err(ScanError::Cancelled)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_paths_are_refused() {
        let dir = temp("refuse");
        assert!(matches!(scan(&dir.join("missing"), &Progress::default()), Err(ScanError::Io(..))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waiting_for_the_disk_calls_in_all_threads() {
        let look = |busy: u64| {
            let pace = Pace::new();
            (0..Pace::LOOK).for_each(|_| pace.count(100, busy));
            pace.slow.load(Ordering::Relaxed)
        };
        assert!(look(20) && !look(97));
        let pace = Pace::new();
        let on = |pace: &Pace| pace.run(|| std::thread::current().name().unwrap_or_default().to_string());
        walk_pool().unwrap().install(|| {
            assert!(on(&pace).starts_with("lostbyte-walk"));
            pace.slow.store(true, Ordering::Relaxed);
            assert!(on(&pace).starts_with("lostbyte-scan"));
        });
    }

    #[test]
    fn merge_keeps_first_link_and_largest_size() {
        let mut entries = FlatEntries::with_capacity(0, 0);
        for (name, parent, size, is_dir) in [
            ("root", NO_PARENT, 0, true),
            ("a", 0, 10, false),
            ("d", 0, 0, true),
            ("b", 2, 30, false),
            ("c", 2, 5, false),
            ("sub", 2, 0, true),
            ("x", 5, 1, false),
        ] {
            entries.push(name, parent, size, i64::from(parent as i32), is_dir, name == "x");
        }
        let ids = [0, 7, 0, 7, 9, 0, 0];
        let out = merge_hard_links(Walked { entries, ids: ids.to_vec(), links: Vec::new(), skipped: 0 });
        assert_eq!(out.ids, [0, 7, 0, 9, 0, 0]);
        assert_eq!(out.links, [(1, 2, "b".into())]);
        let e = &out.entries;
        let got: Vec<_> = (0..e.len()).map(|i| (e.name(i), e.parents[i], e.sizes[i], e.modified[i], e.is_dir(i), e.is_hidden(i))).collect();
        let expected = [
            ("root", NO_PARENT, 0, -1, true, false),
            ("a", 0, 30, 0, false, false),
            ("d", 0, 0, 0, true, false),
            ("c", 2, 5, 2, false, false),
            ("sub", 2, 0, 2, true, false),
            ("x", 4, 1, 5, false, true),
        ];
        assert_eq!(got, expected);
    }

    /// Against counting them one by one, with ids that share their last digits.
    #[test]
    fn no_repeated_id_is_missed() {
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below
        };
        for round in 0..400 {
            let n = random(60) as usize;
            let ids: Vec<u128> = (0..n).map(|_| u128::from(random(12)) << [0, 6, 20, 64, 100][round % 5] | u128::from(random(3))).collect();
            let is_file = |i: usize| !i.is_multiple_of(5);
            let got = maybe_repeated(&ids, is_file);
            assert!(got.windows(2).all(|w| w[0].1 < w[1].1) && got.iter().all(|&(id, i)| id != 0 && ids[i as usize] == id && is_file(i as usize)));
            for (i, id) in ids.iter().enumerate().filter(|&(i, &id)| is_file(i) && id != 0) {
                let times = ids.iter().enumerate().filter(|&(j, other)| is_file(j) && other == id).count();
                assert!(times == 1 || got.contains(&(*id, i as NodeId)), "{id} of {ids:?}");
            }
        }
        let numbers: Vec<u128> = (1..100_000u128).map(|n| n | 3 << 48).collect();
        assert!(maybe_repeated(&numbers, |_| true).is_empty(), "nothing to sort on a drive without them");
    }

    #[test]
    fn blocks_keep_every_folder() {
        let store = Store::new();
        // More than a block holds, by items and by names, and folders larger than a block.
        let folder = |n: usize| {
            let count = [3, 700, 0, 9000, Store::ITEMS + 5][n % 5];
            let (mut names, mut items) = (String::new(), Vec::new());
            for i in 0..count {
                names.push_str(&format!("{n} ü {i}").repeat(1 + n % 7 * 9));
                items.push(Item { id: (n * i) as u128, size: i as u64, modified: -(n as i64), name_end: names.len() as u32, is_dir: i % 3 == 0, hidden: i % 4 == 0 });
            }
            (items, names)
        };
        let listings: Vec<_> = (0..60).into_par_iter().map(|n| { let (items, names) = folder(n); store.keep(&items, &names) }).collect();
        let blocks = store.into_blocks();
        assert!(blocks.len() > 2 && blocks.iter().enumerate().all(|(i, b)| b.number as usize == i));
        let all = |i: &Item| ({ i.id }, i.size, i.modified, i.is_dir, i.hidden);
        for (n, l) in listings.iter().enumerate().filter(|(_, l)| l.count > 0) {
            let (items, names) = folder(n);
            let got = blocks[l.block as usize].listed(l);
            assert_eq!(l.count as usize, items.len());
            assert!(got.map(|(name, i)| (name, all(i))).eq(named(&items, &names).map(|(name, i)| (name, all(i)))), "folder {n}");
        }
    }

    #[test]
    fn flatten_links_children_to_their_folders() {
        let store = Store::new();
        let list = |of: &[(&str, bool, u128)], subdirs| {
            let (mut names, mut items) = (String::new(), Vec::new());
            for &(name, is_dir, id) in of {
                names.push_str(name);
                items.push(Item { id, size: 1, modified: 3, name_end: names.len() as u32, is_dir, hidden: false });
            }
            Listing { subdirs, ..store.keep(&items, &names) }
        };
        let listing = list(&[("d", true, 0), ("f1 ü", false, 5), ("", false, 6), ("e", true, 7)], vec![list(&[("f2", false, 8)], vec![]), list(&[("f3", false, 9)], vec![])]);
        let (e, ids) = flatten("root", 2, listing, &store.into_blocks());
        let got: Vec<_> = (0..e.len()).map(|i| (e.name(i), e.parents[i], ids[i])).collect();
        assert_eq!(got, [("root", NO_PARENT, 0), ("d", 0, 0), ("f1 ü", 0, 5), ("", 0, 6), ("e", 0, 7), ("f3", 4, 9), ("f2", 1, 8)]);
        assert_eq!(e.sizes, [0, 0, 1, 1, 0, 1, 1]);
    }

    #[cfg(windows)]
    #[test]
    fn local_ntfs_ids_are_trusted() {
        assert!(win::ids_are_unique(&std::env::temp_dir()));
        assert!(!win::ids_are_unique(Path::new("Q:\\no\\such\\drive")));
    }

    #[cfg(windows)]
    fn dir_record(next: u32, attrs: u32, size: u64, name: &str, id: u128) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut r = vec![0u8; 88];
        r[0..4].copy_from_slice(&next.to_le_bytes());
        r[40..48].copy_from_slice(&size.to_le_bytes());
        r[56..60].copy_from_slice(&attrs.to_le_bytes());
        r[60..64].copy_from_slice(&(units.len() as u32 * 2).to_le_bytes());
        r[72..88].copy_from_slice(&id.to_le_bytes());
        r.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        r
    }

    #[cfg(windows)]
    fn parse_bytes(bytes: &[u8]) -> (bool, Vec<(String, u64, bool, u128)>) {
        let words: Vec<u16> = bytes.chunks(2).map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)])).collect();
        let mut got = Vec::new();
        let mut name = String::new();
        let ok = win::parse(&words, true, &mut name, &mut None, &mut |f: Found, _| got.push((f.name.to_string(), f.size, f.is_dir, f.id)));
        (ok, got)
    }

    #[cfg(windows)]
    #[test]
    fn dir_info_chain_is_bounds_checked() {
        let mut a = dir_record(0, 0x20, 42, "a.txt", 7);
        a.resize(104, 0);
        let len = a.len() as u32;
        a[0..4].copy_from_slice(&len.to_le_bytes());
        let mut good = a.clone();
        good.extend(dir_record(0, 0x10, 99, "sub", 8));
        let (ok, got) = parse_bytes(&good);
        assert!(ok);
        assert_eq!(got, [("a.txt".into(), 42, false, 7), ("sub".into(), 0, true, 8)]);

        let mut past_end = a.clone();
        past_end[0..4].copy_from_slice(&0x10_0000u32.to_le_bytes());
        assert!(!parse_bytes(&past_end).0);

        let mut odd = a.clone();
        odd[0..4].copy_from_slice(&3u32.to_le_bytes());
        assert!(!parse_bytes(&odd).0);

        let mut long_name = dir_record(0, 0x20, 1, "x", 0);
        long_name[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!parse_bytes(&long_name).0);

        let header_cut = dir_record(0, 0x20, 1, "x", 0);
        for cut in [0, 2, 30, 70, 87] {
            assert!(!parse_bytes(&header_cut[..cut]).0, "cut at {cut}");
        }

        let mut j = dir_record(0, 0x10 | 0x400, 0, "loop", 0);
        j[68..72].copy_from_slice(&0xA000_0003u32.to_le_bytes());
        assert_eq!(parse_bytes(&j), (true, vec![]));
    }

    #[cfg(windows)]
    #[test]
    fn filetime_conversion() {
        assert_eq!(win::unix_seconds(0), 0);
        assert_eq!(win::unix_seconds(116_444_736_000_000_000), 0);
        assert_eq!(win::unix_seconds(116_444_736_000_000_000 + 15_000_000), 1);
    }

    #[cfg(windows)]
    #[test]
    fn root_paths_get_the_long_prefix() {
        let s = |p: &str| String::from_utf16(&win::full_path(Path::new(p))).unwrap();
        assert_eq!(s("C:\\"), "\\\\?\\C:\\\0");
        assert_eq!(s("C:/Users"), "\\\\?\\C:\\Users\0");
        assert_eq!(s("\\\\server\\share"), "\\\\?\\UNC\\server\\share\0");
        assert_eq!(s("\\\\?\\D:\\x"), "\\\\?\\D:\\x\0");
    }
}

#[cfg(test)]
mod pool_tests {
    #[test]
    fn scans_run_on_their_own_pool() {
        let pool = super::scan_pool().expect("scan pool");
        assert!(pool.current_num_threads() >= 4);
        let inside = pool.install(|| rayon::current_thread_index().is_some() && rayon::current_num_threads() == pool.current_num_threads());
        assert!(inside);
        let tmp = std::env::temp_dir().join(format!("lostbyte-pool-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("a")).unwrap();
        std::fs::write(tmp.join("a/f.bin"), [0u8; 10]).unwrap();
        let r = super::scan(&tmp, &crate::scan::Progress::default()).unwrap();
        assert_eq!(r.tree.node(r.tree.root()).size, 10);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn running_flag_is_set_while_a_scan_holds_it() {
        let _g = crate::scan::RunningGuard::new();
        assert!(crate::scan::is_running());
    }

    #[test]
    fn a_single_file_scans_as_its_folder_with_one_child() {
        let dir = std::env::temp_dir().join(format!("lostbyte-onefile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("other.bin"), [0u8; 10]).unwrap();
        let f = dir.join("clip.mp4");
        std::fs::write(&f, [1u8; 1234]).unwrap();
        let r = super::scan(&f, &crate::scan::Progress::default()).unwrap();
        let t = &r.tree;
        assert_eq!(t.len(), 2);
        assert_eq!(t.path_buf(t.root()), dir);
        let child = t.children(t.root()).start;
        assert_eq!((t.name(child).as_ref(), t.node(child).size), ("clip.mp4", 1234));
        assert_eq!(t.node(t.root()).size, 1234);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
