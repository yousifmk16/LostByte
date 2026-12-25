//! Deleting inside a folder that other programs can change at the same time.
//!
//! LostByte runs as administrator, so a cleanup must not be led out of its folder by a program
//! that swaps a subfolder for a link (junction or symlink) between a check and a delete. Checking
//! a path again does not help, because the swap can come right after the check. So a folder is
//! opened once, everything in it is reached by name from that open folder, no link is ever
//! followed on the way, and what was looked at is the very thing that is deleted.
//!
//! LostByte is a Windows program: off Windows this is a stand-in for the tests that goes by path.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(windows))]
use portable as sys;
#[cfg(windows)]
use win as sys;

/// An open folder.
pub struct Dir(sys::Dir);

/// Something in a folder, opened to be deleted. A link is the link itself, never its target.
pub struct Item {
    raw: sys::Item,
    pub meta: fs::Metadata,
}

/// A name in a folder.
pub struct Entry {
    pub name: OsString,
    /// A real folder, not a link to one. Only a hint: [`Dir::dir`] checks again.
    pub is_dir: bool,
}

impl Dir {
    /// Opens the folder at `path`. The folder itself must not be a link; the folders above it may be.
    pub fn open(path: &Path) -> io::Result<Dir> {
        sys::Dir::open(path).and_then(Dir::plain)
    }

    /// Opens the folder at `path`, refusing links anywhere on the way to it.
    pub fn open_without_links(path: &Path) -> io::Result<Dir> {
        let mut names = Vec::new();
        let mut root = std::path::PathBuf::new();
        for c in path.components() {
            match c {
                Component::Prefix(_) | Component::RootDir => root.push(c),
                Component::Normal(n) => names.push(n),
                Component::CurDir | Component::ParentDir => return Err(io::Error::other("not a full path")),
            }
        }
        if !root.is_absolute() {
            return Err(io::Error::other("not a full path"));
        }
        // The top of a drive is never a link.
        let mut dir = Dir(sys::Dir::open(&root)?);
        for (i, name) in names.iter().enumerate() {
            let last = i + 1 == names.len();
            dir = if last { dir.dir(name)? } else { Dir(dir.0.step(name)?) };
        }
        Ok(dir)
    }

    fn plain(raw: sys::Dir) -> io::Result<Dir> {
        let meta = raw.meta()?;
        if is_link(&meta) || !meta.is_dir() {
            return Err(io::Error::other("not a plain folder"));
        }
        Ok(Dir(raw))
    }

    /// Opens the folder `name` in this one. A link is refused.
    pub fn dir(&self, name: &OsStr) -> io::Result<Dir> {
        self.0.dir(name).and_then(Dir::plain)
    }

    /// Whether this folder holds a file (or a link) called `name`.
    pub fn has_file(&self, name: &str) -> bool {
        self.0.look(OsStr::new(name)).is_ok_and(|m| !m.is_dir())
    }

    /// Whether this folder holds anything called `name`.
    pub fn has(&self, name: &str) -> bool {
        self.0.look(OsStr::new(name)).is_ok()
    }

    /// What `name` is, without following it and without asking to delete it.
    pub fn look(&self, name: &OsStr) -> io::Result<fs::Metadata> {
        self.0.look(name)
    }

    /// What is in the folder.
    pub fn entries(&self) -> io::Result<Vec<Entry>> {
        self.0.entries()
    }

    /// Opens `name` to delete it. Fails when it is locked.
    pub fn item(&self, name: &OsStr) -> io::Result<Item> {
        let raw = self.0.item(name)?;
        Ok(Item { meta: raw.meta()?, raw })
    }

    /// Deletes the folder `name` if it is empty and not a link.
    pub fn remove_empty(&self, name: &OsStr) -> io::Result<()> {
        let item = self.item(name)?;
        if is_link(&item.meta) || !item.meta.is_dir() {
            return Err(io::Error::other("not a plain folder"));
        }
        item.delete()
    }
}

impl Item {
    /// Deletes it, read-only or not. A folder must be empty.
    pub fn delete(self) -> io::Result<()> {
        self.raw.delete()
    }
}

/// A symlink, junction or other reparse point.
pub fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    false
}

/// Counts the bytes that deleting really frees. A file can have several names (hard links): its
/// bytes come back only when the last one is gone, and never while a name elsewhere remains.
pub struct Freed<'a> {
    total: &'a AtomicU64,
    /// Files with several names lose them one at a time, or two threads would each see the
    /// other's name and neither count the bytes. Files share these locks by their number.
    locks: [Mutex<()>; 64],
}

impl<'a> Freed<'a> {
    /// `total` rises as bytes come back.
    pub fn new(total: &'a AtomicU64) -> Self {
        Freed { total, locks: [const { Mutex::new(()) }; 64] }
    }

    /// Deletes the file `item` and returns the bytes that freed.
    pub fn delete(&self, item: Item) -> io::Result<u64> {
        let len = item.meta.len();
        let (id, mut names) = item.raw.id()?;
        let mut _lock = None;
        if names > 1 {
            _lock = Some(self.locks[id as usize % self.locks.len()].lock().unwrap());
            // Asked again: other names may have gone meanwhile, through here or another program.
            names = item.raw.id()?.1;
        }
        item.delete()?;
        if names > 1 {
            return Ok(0);
        }
        self.total.fetch_add(len, Ordering::Relaxed);
        Ok(len)
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::Path;

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtOpenFile,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
        ERROR_NOT_SUPPORTED, HANDLE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
        UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FileDispositionInfo, FileDispositionInfoEx,
        FileFullDirectoryInfo, FileFullDirectoryRestartInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, ReOpenFile,
        SYNCHRONIZE, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    use super::Entry;

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    const LIST: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES;
    const BUF_BYTES: usize = 64 * 1024;

    pub struct Dir(File);
    pub struct Item(File);

    impl Dir {
        pub fn open(path: &Path) -> io::Result<Dir> {
            fs::OpenOptions::new()
                .access_mode(LIST | SYNCHRONIZE)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map(Dir)
        }

        /// Opens `name`, one name and not a path, in this folder. A link is opened itself.
        fn at(&self, name: &OsStr, access: u32, options: u32) -> io::Result<File> {
            let name: Vec<u16> = name.encode_wide().collect();
            if name.is_empty() || name.iter().any(|&c| c == u16::from(b'\\') || c == u16::from(b'/') || c == 0) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let bytes = u16::try_from(name.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
            let name = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: name.as_ptr().cast_mut() };
            let attrs = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: self.0.as_raw_handle(),
                ObjectName: &name,
                // DONT_REPARSE: fails should this folder itself have been turned into a link.
                Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                SecurityDescriptor: std::ptr::null(),
                SecurityQualityOfService: std::ptr::null(),
            };
            let mut h: HANDLE = std::ptr::null_mut();
            // SAFETY: plain data; every pointer in the call outlives it.
            let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
            let status = unsafe {
                NtOpenFile(
                    &mut h,
                    access | SYNCHRONIZE,
                    &attrs,
                    &mut iosb,
                    SHARE_ALL,
                    options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_OPEN_REPARSE_POINT,
                )
            };
            if status < 0 {
                return Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32));
            }
            // SAFETY: a handle just opened, owned by nobody else.
            Ok(unsafe { File::from_raw_handle(h) })
        }

        pub fn dir(&self, name: &OsStr) -> io::Result<Dir> {
            self.at(name, LIST, FILE_DIRECTORY_FILE).map(Dir)
        }

        /// A folder on the way to another one. Other reparse points, like a OneDrive folder, are
        /// fine here: only a link leads elsewhere.
        pub fn step(&self, name: &OsStr) -> io::Result<Dir> {
            let f = self.at(name, FILE_READ_ATTRIBUTES, FILE_DIRECTORY_FILE)?;
            if f.metadata()?.file_type().is_symlink() {
                return Err(io::Error::other("reached through a link"));
            }
            Ok(Dir(f))
        }

        pub fn meta(&self) -> io::Result<fs::Metadata> {
            self.0.metadata()
        }

        pub fn look(&self, name: &OsStr) -> io::Result<fs::Metadata> {
            self.at(name, FILE_READ_ATTRIBUTES, 0)?.metadata()
        }

        pub fn item(&self, name: &OsStr) -> io::Result<Item> {
            self.at(name, DELETE | FILE_READ_ATTRIBUTES, 0).map(Item)
        }

        pub fn entries(&self) -> io::Result<Vec<Entry>> {
            let mut out = Vec::new();
            // u64 for the alignment the records need.
            let mut buf = vec![0u64; BUF_BYTES / 8];
            let mut class = FileFullDirectoryRestartInfo;
            loop {
                let ok = unsafe {
                    GetFileInformationByHandleEx(self.0.as_raw_handle(), class, buf.as_mut_ptr().cast(), BUF_BYTES as u32)
                };
                if ok == 0 {
                    let e = io::Error::last_os_error();
                    return match e.raw_os_error().map(|c| c as u32) {
                        Some(ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND) => Ok(out),
                        _ => Err(e),
                    };
                }
                class = FileFullDirectoryInfo;
                read_records(&buf, &mut out)?;
            }
        }
    }

    /// Adds the names in a buffer the kernel filled, checking every offset against the buffer.
    fn read_records(buf: &[u64], out: &mut Vec<Entry>) -> io::Result<()> {
        use std::mem::offset_of;
        type F = FILE_FULL_DIR_INFO;
        // SAFETY: u16 is no more aligned than u64 and every bit pattern is a valid u16.
        let words = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u16>(), buf.len() * 4) };
        let u32_at = |byte: usize| {
            let w = words.get(byte / 2..byte / 2 + 2)?;
            Some(u32::from(w[0]) | (u32::from(w[1]) << 16))
        };
        let mut at = 0usize;
        loop {
            let record = (|| {
                let next = u32_at(at + offset_of!(F, NextEntryOffset))? as usize;
                let attrs = u32_at(at + offset_of!(F, FileAttributes))?;
                let len = u32_at(at + offset_of!(F, FileNameLength))? as usize / 2;
                let start = (at + offset_of!(F, FileName)) / 2;
                Some((next, attrs, words.get(start..start.checked_add(len)?)?))
            })();
            let Some((next, attrs, name)) = record else { return Err(io::ErrorKind::InvalidData.into()) };
            let dot = u16::from(b'.');
            if name != [dot] && name != [dot, dot] {
                let is_dir = attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == FILE_ATTRIBUTE_DIRECTORY;
                out.push(Entry { name: OsString::from_wide(name), is_dir });
            }
            if next == 0 {
                return Ok(());
            }
            at += next;
        }
    }

    impl Item {
        pub fn meta(&self) -> io::Result<fs::Metadata> {
            self.0.metadata()
        }

        /// The file's number on its drive, and how many names it has now.
        pub fn id(&self) -> io::Result<(u64, u64)> {
            // SAFETY: plain data, filled by the call.
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { GetFileInformationByHandle(self.0.as_raw_handle(), &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            Ok((index, u64::from(info.nNumberOfLinks)))
        }

        pub fn delete(self) -> io::Result<()> {
            // The name goes at once, even while someone else still has the file open. A program
            // that is running stays.
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                    | FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK
                    | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            match self.set(FileDispositionInfoEx, &info) {
                Err(e)
                    if matches!(
                        e.raw_os_error().map(|c| c as u32),
                        Some(ERROR_INVALID_PARAMETER | ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_LEVEL)
                    ) =>
                {
                    self.delete_plain()
                }
                other => other,
            }
        }

        /// For drives that do not know the flags above, such as exFAT.
        fn delete_plain(self) -> io::Result<()> {
            let mut p = self.meta()?.permissions();
            if p.readonly() {
                let h = unsafe {
                    ReOpenFile(
                        self.0.as_raw_handle(),
                        FILE_WRITE_ATTRIBUTES,
                        SHARE_ALL,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                };
                if h == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: a handle just opened, owned by nobody else.
                let f = unsafe { File::from_raw_handle(h) };
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                f.set_permissions(p)?;
            }
            self.set(FileDispositionInfo, &FILE_DISPOSITION_INFO { DeleteFile: true })
        }

        fn set<T>(&self, class: i32, info: &T) -> io::Result<()> {
            // SAFETY: `info` is the struct that `class` takes.
            let ok = unsafe {
                SetFileInformationByHandle(self.0.as_raw_handle(), class, (info as *const T).cast(), size_of::<T>() as u32)
            };
            if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }
    }
}

#[cfg(not(windows))]
mod portable {
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use super::Entry;

    pub struct Dir(PathBuf);
    pub struct Item(PathBuf, fs::Metadata);

    impl Dir {
        pub fn open(path: &Path) -> io::Result<Dir> {
            fs::symlink_metadata(path).map(|_| Dir(path.to_path_buf()))
        }

        pub fn dir(&self, name: &OsStr) -> io::Result<Dir> {
            Dir::open(&self.0.join(name))
        }

        pub fn step(&self, name: &OsStr) -> io::Result<Dir> {
            if self.look(name)?.is_dir() { self.dir(name) } else { Err(io::Error::other("reached through a link")) }
        }

        pub fn meta(&self) -> io::Result<fs::Metadata> {
            fs::symlink_metadata(&self.0)
        }

        pub fn look(&self, name: &OsStr) -> io::Result<fs::Metadata> {
            fs::symlink_metadata(self.0.join(name))
        }

        pub fn item(&self, name: &OsStr) -> io::Result<Item> {
            Ok(Item(self.0.join(name), self.look(name)?))
        }

        pub fn entries(&self) -> io::Result<Vec<Entry>> {
            fs::read_dir(&self.0)?.map(|e| e.and_then(|e| Ok(Entry { is_dir: e.file_type()?.is_dir(), name: e.file_name() }))).collect()
        }
    }

    impl Item {
        pub fn meta(&self) -> io::Result<fs::Metadata> {
            Ok(self.1.clone())
        }

        pub fn id(&self) -> io::Result<(u64, u64)> {
            let now = fs::symlink_metadata(&self.0)?;
            Ok((now.ino(), now.nlink()))
        }

        pub fn delete(self) -> io::Result<()> {
            if self.1.is_dir() { fs::remove_dir(&self.0) } else { fs::remove_file(&self.0) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn put(p: PathBuf) -> PathBuf {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, [1u8; 100]).unwrap();
        p
    }

    fn link(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            // mklink takes a `/` in a path for a switch.
            let plain = |p: &Path| p.to_string_lossy().replace('/', "\\");
            let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J", &plain(link), &plain(target)]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        assert!(link.is_dir());
    }

    #[test]
    fn lists_and_deletes_by_name() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..1500 {
            put(d.path().join(format!("a file with quite a long name {i}")));
        }
        put(d.path().join("sub/x"));
        let dir = Dir::open(d.path()).unwrap();
        let all = dir.entries().unwrap();
        assert_eq!(all.len(), 1501);
        assert!(all.iter().all(|e| e.is_dir == (e.name == "sub")));
        assert!(dir.has("sub") && !dir.has_file("sub") && dir.has_file("a file with quite a long name 7"));
        assert!(dir.remove_empty(OsStr::new("sub")).is_err(), "not empty");
        dir.dir(OsStr::new("sub")).unwrap().item(OsStr::new("x")).unwrap().delete().unwrap();
        dir.remove_empty(OsStr::new("sub")).unwrap();
        assert!(!dir.has("sub") && dir.dir(OsStr::new("sub")).is_err());
    }

    #[test]
    fn links_are_not_opened_as_folders() {
        let d = tempfile::tempdir().unwrap();
        // The temp folder may itself be reached by a short name or a link.
        let top = fs::canonicalize(d.path()).unwrap();
        // mklink does not take the prefix Windows adds.
        let top = PathBuf::from(top.to_string_lossy().trim_start_matches(r"\\?\"));
        let mine = put(top.join("real/inner/mine"));
        link(&top.join("link"), &top.join("real"));
        let dir = Dir::open(&top).unwrap();
        assert!(dir.dir(OsStr::new("link")).is_err() && dir.remove_empty(OsStr::new("link")).is_err());
        assert!(Dir::open(&top.join("link")).is_err());
        assert!(Dir::open_without_links(&top.join("real/inner")).is_ok());
        assert!(Dir::open_without_links(&top.join("link/inner")).is_err());
        assert!(Dir::open_without_links(Path::new("real")).is_err());
        assert!(Dir::open(&top.join("link/inner")).is_ok(), "above the folder a link is allowed");
        dir.item(OsStr::new("link")).unwrap().delete().unwrap();
        assert!(!dir.has("link") && mine.exists());
    }

    /// The attack: another program swaps a folder for a link while it is being emptied.
    #[cfg(windows)]
    #[test]
    fn a_folder_swapped_for_a_link_does_not_lead_outside() {
        let d = tempfile::tempdir().unwrap();
        let precious = put(d.path().join("outside/x"));
        put(d.path().join("cache/sub/x"));
        let cache = Dir::open(&d.path().join("cache")).unwrap();
        let sub = cache.dir(OsStr::new("sub")).unwrap();
        fs::rename(d.path().join("cache/sub"), d.path().join("moved")).unwrap();
        link(&d.path().join("cache/sub"), &d.path().join("outside"));
        assert!(d.path().join("cache/sub/x").exists(), "by path it leads outside now");
        assert!(cache.dir(OsStr::new("sub")).is_err());
        sub.item(OsStr::new("x")).unwrap().delete().unwrap();
        assert!(precious.exists() && !d.path().join("moved/x").exists());
    }

    /// The same without a rename: an empty folder can be turned into a junction in place, even
    /// while it is open.
    #[cfg(windows)]
    #[test]
    fn an_open_folder_turned_into_a_link_does_not_lead_outside() {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        const FSCTL_SET_REPARSE_POINT: u32 = 0x900A4;
        let d = tempfile::tempdir().unwrap();
        let precious = put(d.path().join("outside/x"));
        let at = d.path().join("sub");
        fs::create_dir(&at).unwrap();
        let sub = Dir::open(&at).unwrap();

        let target: Vec<u16> = OsStr::new(r"\??\").encode_wide().chain(d.path().join("outside").as_os_str().encode_wide()).collect();
        let bytes = target.len() as u16 * 2;
        // Mount point tag, data length, then the target and an empty name to show.
        let mut data: Vec<u16> = vec![0x0003, 0xA000, bytes + 12, 0, 0, bytes, bytes + 2, 0];
        data.extend(target);
        data.extend([0, 0]);
        let f = fs::OpenOptions::new().write(true).custom_flags(0x0220_0000).open(&at).unwrap();
        let mut got = 0;
        let ok = unsafe {
            windows_sys::Win32::System::IO::DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                data.as_ptr().cast(),
                data.len() as u32 * 2,
                std::ptr::null_mut(),
                0,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        assert!(ok != 0, "{}", io::Error::last_os_error());
        drop(f);
        assert!(at.join("x").exists(), "by path it leads outside now");
        assert!(sub.item(OsStr::new("x")).is_err());
        assert!(precious.exists());
    }

    #[test]
    fn a_file_with_several_names_frees_its_bytes_once() {
        let d = tempfile::tempdir().unwrap();
        let a = put(d.path().join("a"));
        for name in ["b", "c"] {
            fs::hard_link(&a, d.path().join(name)).unwrap();
        }
        put(d.path().join("single"));
        let kept = put(d.path().join("kept"));
        fs::hard_link(&kept, d.path().join("other name")).unwrap();
        let dir = Dir::open(d.path()).unwrap();
        let total = AtomicU64::new(0);
        let freed = Freed::new(&total);
        let del = |n: &str| freed.delete(dir.item(OsStr::new(n)).unwrap()).unwrap();
        assert_eq!(["a", "single", "b", "c"].map(del), [0, 100, 0, 100]);
        assert_eq!(del("other name"), 0, "still there under its first name");
        assert_eq!(total.load(Ordering::Relaxed), 200);
    }

    #[test]
    fn names_another_program_adds_or_removes_count_too() {
        let d = tempfile::tempdir().unwrap();
        let link = |from: &str, to: &str| fs::hard_link(d.path().join(from), d.path().join(to)).unwrap();
        put(d.path().join("a"));
        link("a", "b");
        link("a", "c");
        let dir = Dir::open(d.path()).unwrap();
        let total = AtomicU64::new(0);
        let freed = Freed::new(&total);
        let del = |n: &str| freed.delete(dir.item(OsStr::new(n)).unwrap()).unwrap();
        assert_eq!(del("a"), 0);
        fs::remove_file(d.path().join("c")).unwrap();
        assert_eq!(del("b"), 100, "the last name");
        put(d.path().join("x"));
        link("x", "y");
        assert_eq!(del("x"), 0);
        link("y", "z");
        assert_eq!(del("y"), 0, "z still holds it");
        assert_eq!(del("z"), 100);
    }

    #[test]
    fn names_deleted_at_the_same_time_free_the_bytes_once() {
        let d = tempfile::tempdir().unwrap();
        let a = put(d.path().join("0"));
        for n in 1..16 {
            fs::hard_link(&a, d.path().join(n.to_string())).unwrap();
        }
        let dir = Dir::open(d.path()).unwrap();
        let total = AtomicU64::new(0);
        let freed = Freed::new(&total);
        // All opened first, so that every one of them sees the other names.
        let items: Vec<_> = (0..16).map(|n| dir.item(OsStr::new(&n.to_string())).unwrap()).collect();
        std::thread::scope(|s| {
            for item in items {
                s.spawn(|| freed.delete(item).unwrap());
            }
        });
        assert_eq!(total.load(Ordering::Relaxed), 100);
    }
}
