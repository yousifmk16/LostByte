//! Scan cache: a scanned volume or folder saved as a compact binary file, so the app can show
//! the last result at startup and the USN journal can bring it up to date without a full scan.
//!
//! What is stored is the [`RecordTable`] (file records by NTFS record number; for a walk of a
//! folder, by their place in the walk) plus a header: the scanned path, the volume serial, the
//! scan method, when it was saved, and for a scan of a whole NTFS drive the USN journal id and the
//! next USN to read.
//!
//! Files live in `%LOCALAPPDATA%\LostByte\cache\` on Windows (`$XDG_CACHE_HOME/lostbyte` or
//! `~/.cache/lostbyte` elsewhere), one per path: `vol-C.lbcache` for a drive root,
//! `dir-<hash>.lbcache` for a folder.
//!
//! Format (little-endian), version [`VERSION`]:
//! `magic "LSTBCACH"`, `u32 version`, `u8 method`, `u8 has_journal`, `u64 journal_id`,
//! `i64 next_usn`, `u64 volume_serial`, `i64 saved_at`, `u64 skipped`, `u64 root`,
//! `u32 path_len`, path bytes, `u64 count`, then `count` records sorted by number, each
//! `varint number_delta`, `varint parent`, `varint size`, `zigzag varint modified`, `u8 flags` (1 folder, 2 hidden),
//! `varint name_len`, name bytes (UTF-8); then the other names of files with several (hard links
//! found by a folder walk): `varint count`, each `varint number`, `varint parent`,
//! `varint name_len`, name bytes; then a `u64` checksum of everything before it.
//! Any mismatch (magic, version, checksum, truncation) makes the file unreadable, and a scan
//! starts over.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::scan::records::{FileRecord, MAX_RECORD_NUMBER, RECORD_NUMBER_MASK, RecordTable};
use crate::scan::relist::Link;
use crate::scan::walk::Walked;
use crate::scan::{Method, ScanResult};
use crate::tree::{NO_PARENT, NodeId, Tree};

pub const MAGIC: [u8; 8] = *b"LSTBCACH";
pub const VERSION: u32 = 3;
const EXTENSION: &str = "lbcache";

/// Where to resume reading the USN journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalState {
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheHeader {
    /// The scanned path, as [`cache_key`] normalises it.
    pub path: String,
    /// Volume serial number, 0 when unknown.
    pub volume_serial: u64,
    pub method: Method,
    /// Seconds since the Unix epoch.
    pub saved_at: i64,
    /// Set for scans of a whole NTFS drive: where the journal stood when the scan began.
    pub journal: Option<JournalState>,
    /// The scan's `skipped` count when it was saved.
    pub skipped: u64,
}

/// A saved scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeCache {
    pub header: CacheHeader,
    pub table: RecordTable,
    /// The other names of files with several (only a folder walk finds them).
    pub links: Vec<Link>,
}

#[derive(Debug)]
pub enum CacheError {
    Io(PathBuf, io::Error),
    /// The file exists but is not a cache this version can read.
    Format(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheError::Io(p, e) => write!(f, "cache {}: {e}", p.display()),
            CacheError::Format(e) => write!(f, "cache file unreadable: {e}"),
        }
    }
}

impl std::error::Error for CacheError {}

/// The cache folder: `%LOCALAPPDATA%\LostByte\cache` on Windows; `$XDG_CACHE_HOME/lostbyte`
/// or `~/.cache/lostbyte` elsewhere; the temp folder if none of those is set.
pub fn default_dir() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(d) = env("LOCALAPPDATA") {
            return d.join("LostByte").join("cache");
        }
    } else if let Some(d) = env("XDG_CACHE_HOME") {
        return d.join("lostbyte");
    } else if let Some(d) = env("HOME") {
        return d.join(".cache").join("lostbyte");
    }
    std::env::temp_dir().join("LostByte").join("cache")
}

/// The normalised form of a scanned path stored in the header: trailing separators removed
/// (a drive root keeps its `\`), and on Windows upper-cased so `c:\` and `C:\` share a cache.
pub fn cache_key(path: &Path) -> String {
    if let Some(letter) = crate::scan::mft::drive_root_letter(path) {
        return format!("{letter}:\\");
    }
    let s = path.to_string_lossy();
    let trimmed = s.trim_end_matches(['\\', '/']);
    let s = if trimmed.is_empty() { &*s } else { trimmed };
    if cfg!(windows) { s.to_uppercase() } else { s.to_string() }
}

/// The cache file name for `path`.
pub fn file_name(path: &Path) -> String {
    match crate::scan::mft::drive_root_letter(path) {
        Some(letter) => format!("vol-{letter}.{EXTENSION}"),
        None => format!("dir-{:016x}.{EXTENSION}", fnv1a(cache_key(path).as_bytes())),
    }
}

/// Seconds since the Unix epoch, now.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl VolumeCache {
    /// The bytes of a cache of a folder walk, as [`VolumeCache::encode`] makes them. `volume` is
    /// the serial number and journal position (taken before the walk) when `path` is a whole NTFS
    /// drive: its items are then kept by their record numbers, and [`crate::scan::journal::rescan`]
    /// can bring them up to date.
    fn encode_walk(path: &Path, walked: &Walked, volume: Option<(u64, JournalState)>) -> Vec<u8> {
        let e = &walked.entries;
        let numbers = volume.as_ref().and_then(|_| record_numbers(&walked.ids, max_dense_number(e.len())));
        let volume = volume.filter(|_| numbers.is_some());
        let number = |entry: NodeId| match &numbers {
            Some(n) => n.get(entry as usize).copied().unwrap_or(u64::MAX),
            None if (entry as usize) < e.len() => u64::from(entry),
            None => u64::MAX,
        };
        let header = CacheHeader {
            path: cache_key(path),
            volume_serial: volume.map_or(0, |v| v.0),
            method: Method::Walk,
            saved_at: now(),
            journal: volume.map(|v| v.1),
            skipped: walked.skipped,
        };
        let mut order: Vec<NodeId> = (0..e.len() as NodeId).collect();
        order.sort_unstable_by_key(|&i| number(i));
        let records = order.iter().map(|&entry| {
            let i = entry as usize;
            let raw = match i {
                // The root is its own parent.
                0 => Item { parent: number(0), size: 0, modified: 0, is_dir: true, hidden: false, name: e.name(0) },
                _ => Item { parent: number(e.parents[i]), size: e.sizes[i], modified: e.modified[i], is_dir: e.is_dir(i), hidden: e.is_hidden(i), name: e.name(i) },
            };
            (number(entry), raw)
        });
        let links = walked.links.iter().filter(|_| volume.is_some()).map(|(file, parent, name)| (number(*file), number(*parent), &**name));
        encode(&header, number(0), e.len(), records, links)
    }

    /// Saves a folder walk to `dir`, see [`VolumeCache::save`].
    pub fn save_walk(dir: &Path, path: &Path, walked: Walked, volume: Option<(u64, JournalState)>) -> Result<PathBuf, CacheError> {
        let bytes = Self::encode_walk(path, &walked, volume);
        drop(walked);
        write(dir, Path::new(&cache_key(path)), &bytes)
    }

    /// Rebuilds the scan result (tree and counts) the cache holds.
    pub fn to_result(&self) -> ScanResult {
        let built = self.table.build();
        ScanResult { tree: built.tree, method: self.header.method, skipped: self.header.skipped.max(built.skipped) }
    }

    pub fn path_in(dir: &Path, scanned: &Path) -> PathBuf {
        dir.join(file_name(scanned))
    }

    /// Writes the cache for its path into `dir` (created if needed), replacing any older one
    /// atomically (written to a temporary file, then renamed). Returns the file written.
    pub fn save(&self, dir: &Path) -> Result<PathBuf, CacheError> {
        write(dir, Path::new(&self.header.path), &self.encode())
    }

    /// Reads the cache of `scanned` from `dir`. `Ok(None)` when there is none; an error when
    /// the file is unreadable or belongs to another path.
    pub fn load(dir: &Path, scanned: &Path) -> Result<Option<Self>, CacheError> {
        let file = Self::path_in(dir, scanned);
        let bytes = match fs::read(&file) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CacheError::Io(file, e)),
        };
        let cache = Self::decode(&bytes)?;
        if cache.header.path != cache_key(scanned) {
            return Err(CacheError::Format(format!("file is for {}", cache.header.path)));
        }
        Ok(Some(cache))
    }

    /// Deletes the cache of `scanned` in `dir`, if there is one.
    pub fn remove(dir: &Path, scanned: &Path) -> io::Result<()> {
        match fs::remove_file(Self::path_in(dir, scanned)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let records = self.table.iter().map(|(n, r)| {
            (n, Item { parent: r.parent, size: r.size, modified: r.modified, is_dir: r.is_dir, hidden: r.hidden, name: &r.name })
        });
        let links = self.links.iter().map(|l| (l.number, l.parent, &*l.name));
        encode(&self.header, self.table.root(), self.table.len(), records, links)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let bad = |what: &str| CacheError::Format(what.to_string());
        let (header, root, mut r, count) = decode_header(bytes)?;
        let mut records: Vec<(u64, FileRecord)> = Vec::with_capacity(count as usize);
        r.records(count, |r, number, raw| {
            let name: Box<str> = r.str_at(raw.name)?.into();
            records.push((number, FileRecord { name, parent: raw.parent, size: raw.size, is_dir: raw.is_dir, hidden: raw.hidden, modified: raw.modified }));
            Ok(())
        })?;

        let links = r.links()?;

        let last = records.last().map_or(0, |(n, _)| *n);
        if last > max_dense_number(records.len()) {
            return Err(bad("record numbers too sparse"));
        }
        let Ok(root_at) = records.binary_search_by_key(&root, |(n, _)| *n) else { return Err(bad("root record missing")) };
        let root_name = records[root_at].1.name.clone();
        let mut table = RecordTable::with_capacity(last as usize + 1, root, &root_name);
        for (n, rec) in records {
            table.insert(n, rec).map_err(|_| bad("record number out of range"))?;
        }
        Ok(VolumeCache { header, table, links })
    }

    /// Decodes straight to the scan result, as `decode(bytes)?.to_result()` gives it but
    /// without the record table in between: the fast path for showing a saved scan.
    pub fn decode_result(bytes: &[u8]) -> Result<(ScanResult, CacheHeader), CacheError> {
        let bad = |what: &str| CacheError::Format(what.to_string());
        let (header, root, mut r, count) = decode_header(bytes)?;
        let mut raws = Vec::with_capacity(count as usize);
        let mut numbers = Vec::with_capacity(count as usize);
        r.records(count, |_, number, raw| {
            numbers.push(number);
            raws.push(raw);
            Ok(())
        })?;
        r.links()?;
        let Ok(root_at) = numbers.binary_search(&root) else { return Err(bad("root record missing")) };

        // Node 0 is the root, then every other record in number order.
        let node_of = |at: usize| -> NodeId {
            match at.cmp(&root_at) {
                std::cmp::Ordering::Less => at as NodeId + 1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => at as NodeId,
            }
        };
        let last = numbers.last().copied().unwrap_or(0) as usize;
        let dense: Option<Vec<NodeId>> = (last <= numbers.len() * 4 + 1024).then(|| {
            let mut index = vec![NO_PARENT; last + 1];
            for (at, &n) in numbers.iter().enumerate() {
                index[n as usize] = node_of(at);
            }
            index
        });
        let lookup = |parent: u64| -> NodeId {
            match &dense {
                Some(index) => usize::try_from(parent).ok().and_then(|p| index.get(p).copied()).unwrap_or(NO_PARENT),
                None => numbers.binary_search(&parent).map_or(NO_PARENT, node_of),
            }
        };

        let body = r.b;
        let n = raws.len();
        let mut skipped = 0u64;
        let mut parents = Vec::with_capacity(n);
        let mut sizes = Vec::with_capacity(n);
        let mut modified = Vec::with_capacity(n);
        let mut flags = Vec::with_capacity(n);
        let mut name_offs = Vec::with_capacity(n + 1);
        let total_name_bytes: usize = raws.iter().map(|raw| raw.name.1).sum();
        let mut names = Vec::with_capacity(total_name_bytes);
        for node in 0..n {
            let at = if node == 0 {
                root_at
            } else if node <= root_at {
                node - 1
            } else {
                node
            };
            let raw = &raws[at];
            let name_bytes = &body[raw.name.0..raw.name.0 + raw.name.1];
            if std::str::from_utf8(name_bytes).is_err() {
                return Err(CacheError::Format("name is not UTF-8".into()));
            }
            let parent = if node == 0 {
                NO_PARENT
            } else {
                let p = lookup(raw.parent);
                if p == NO_PARENT || p as usize == node {
                    skipped += 1;
                    NO_PARENT
                } else {
                    p
                }
            };
            name_offs.push(u32::try_from(names.len()).map_err(|_| bad("name arena overflow"))?);
            names.extend_from_slice(name_bytes);
            parents.push(parent);
            sizes.push(if raw.is_dir { 0 } else { raw.size });
            modified.push(raw.modified);
            flags.push(u8::from(raw.is_dir) | (u8::from(raw.hidden) << 1));
        }
        name_offs.push(u32::try_from(names.len()).map_err(|_| bad("name arena overflow"))?);
        drop(raws);
        drop(numbers);
        drop(dense);
        let tree = Tree::build_flat(crate::tree::FlatEntries { parents, sizes, modified, flags, name_offs, names }, 0);
        let result = ScanResult { tree, method: header.method, skipped: header.skipped.max(skipped) };
        Ok((result, header))
    }
}

/// One record as it is written.
struct Item<'a> {
    parent: u64,
    size: u64,
    modified: i64,
    is_dir: bool,
    hidden: bool,
    name: &'a str,
}

/// The bytes of a cache. The `count` records come in the order of their numbers.
fn encode<'a>(
    h: &CacheHeader,
    root: u64,
    count: usize,
    records: impl Iterator<Item = (u64, Item<'a>)>,
    links: impl Iterator<Item = (u64, u64, &'a str)>,
) -> Vec<u8> {
    // Names average ~20 bytes, numbers a few: a rough guess saves most reallocations.
    let mut out = Vec::with_capacity(96 + h.path.len() + count * 32);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.push(match h.method {
        Method::Mft => 0,
        Method::Walk => 1,
    });
    let j = h.journal.unwrap_or(JournalState { journal_id: 0, next_usn: 0 });
    out.push(u8::from(h.journal.is_some()));
    out.extend_from_slice(&j.journal_id.to_le_bytes());
    out.extend_from_slice(&j.next_usn.to_le_bytes());
    out.extend_from_slice(&h.volume_serial.to_le_bytes());
    out.extend_from_slice(&h.saved_at.to_le_bytes());
    out.extend_from_slice(&h.skipped.to_le_bytes());
    out.extend_from_slice(&root.to_le_bytes());
    out.extend_from_slice(&(h.path.len() as u32).to_le_bytes());
    out.extend_from_slice(h.path.as_bytes());
    out.extend_from_slice(&(count as u64).to_le_bytes());
    let mut prev = 0u64;
    for (n, r) in records {
        put_varint(&mut out, n - prev);
        prev = n;
        put_varint(&mut out, r.parent);
        put_varint(&mut out, r.size);
        put_varint(&mut out, ((r.modified << 1) ^ (r.modified >> 63)) as u64);
        out.push(u8::from(r.is_dir) | (u8::from(r.hidden) << 1));
        put_varint(&mut out, r.name.len() as u64);
        out.extend_from_slice(r.name.as_bytes());
    }
    let links: Vec<_> = links.collect();
    put_varint(&mut out, links.len() as u64);
    for (number, parent, name) in links {
        put_varint(&mut out, number);
        put_varint(&mut out, parent);
        put_varint(&mut out, name.len() as u64);
        out.extend_from_slice(name.as_bytes());
    }
    let sum = checksum(&out);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

/// Writes a cache file for the scanned `path`, see [`VolumeCache::save`].
fn write(dir: &Path, path: &Path, bytes: &[u8]) -> Result<PathBuf, CacheError> {
    fs::create_dir_all(dir).map_err(|e| CacheError::Io(dir.to_path_buf(), e))?;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let target = dir.join(file_name(path));
    let tmp = target.with_extension(format!("{EXTENSION}.tmp{}-{seq}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| CacheError::Io(tmp.clone(), e))?;
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        CacheError::Io(target.clone(), e)
    })?;
    Ok(target)
}

/// Checks magic, version and checksum and reads the header. Returns it with the root's
/// record number, a reader at the first record, and the record count.
fn decode_header(bytes: &[u8]) -> Result<(CacheHeader, u64, Reader<'_>, u64), CacheError> {
    let bad = |what: &str| CacheError::Format(what.to_string());
    if bytes.len() < MAGIC.len() + 4 + 8 || bytes[..8] != MAGIC {
        return Err(bad("not a LostByte cache"));
    }
    let (body, sum) = bytes.split_at(bytes.len() - 8);
    let mut r = Reader { b: body, pos: 8 };
    let version = r.u32()?;
    if version != VERSION {
        return Err(CacheError::Format(format!("version {version}, expected {VERSION}")));
    }
    if checksum(body) != u64::from_le_bytes(sum.try_into().unwrap()) {
        return Err(bad("checksum mismatch"));
    }
    let method = match r.u8()? {
        0 => Method::Mft,
        1 => Method::Walk,
        m => return Err(CacheError::Format(format!("unknown scan method {m}"))),
    };
    let has_journal = r.u8()? != 0;
    let journal_id = r.u64()?;
    let next_usn = r.u64()? as i64;
    let volume_serial = r.u64()?;
    let saved_at = r.u64()? as i64;
    let skipped = r.u64()?;
    let root = r.u64()?;
    let path_len = r.u32()? as usize;
    let path = r.str(path_len)?.to_string();
    let count = r.u64()?;
    // Each record takes at least 6 bytes: refuses absurd counts before allocating.
    if count > (body.len() as u64) / 6 + 1 || count >= u64::from(NO_PARENT) {
        return Err(bad("record count larger than the file"));
    }
    let header = CacheHeader {
        path,
        volume_serial,
        method,
        saved_at,
        journal: has_journal.then_some(JournalState { journal_id, next_usn }),
        skipped,
    };
    Ok((header, root, r, count))
}

/// The highest record number [`VolumeCache::decode`] accepts for `count` records: the table is
/// indexed by number, so a few records with huge numbers must not allocate gigabytes.
fn max_dense_number(count: usize) -> u64 {
    (count as u64).saturating_mul(4).saturating_add(1 << 20).min(32_000_000)
}

/// The NTFS record number of each entry of a walk of a whole drive, from the file ids. `None`
/// when these are not the numbers of an NTFS drive, or are higher than `highest`.
fn record_numbers(ids: &[u128], highest: u64) -> Option<Vec<u64>> {
    /// The root folder of every NTFS drive.
    const ROOT: u64 = 5;
    let mut numbers: Vec<u64> = Vec::with_capacity(ids.len());
    for (i, &id) in ids.iter().enumerate() {
        let number = if i == 0 { ROOT } else { u64::try_from(id).ok()? & RECORD_NUMBER_MASK };
        if number == 0 || number > highest || (i > 0 && number == ROOT) {
            return None;
        }
        numbers.push(number);
    }
    let mut seen = vec![false; highest as usize + 1];
    numbers.iter().all(|&n| !std::mem::replace(&mut seen[n as usize], true)).then_some(numbers)
}

/// One record as stored, its name as `(offset, length)` in the body.
struct RawRecord {
    parent: u64,
    size: u64,
    modified: i64,
    is_dir: bool,
    hidden: bool,
    name: (usize, usize),
}

/// Loads the saved result for `scanned` from the default cache folder: the quick way for the
/// app to show the last scan at startup. `Ok(None)` when nothing is cached.
pub fn load_result(scanned: &Path) -> Result<Option<(ScanResult, CacheHeader)>, CacheError> {
    load_result_in(&default_dir(), scanned)
}

/// [`load_result`] with an explicit cache folder.
pub fn load_result_in(dir: &Path, scanned: &Path) -> Result<Option<(ScanResult, CacheHeader)>, CacheError> {
    let file = VolumeCache::path_in(dir, scanned);
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CacheError::Io(file, e)),
    };
    let (result, header) = VolumeCache::decode_result(&bytes)?;
    if header.path != cache_key(scanned) {
        return Err(CacheError::Format(format!("file is for {}", header.path)));
    }
    Ok(Some((result, header)))
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Reads `count` records, handing each one with its number to `keep`.
    fn records(
        &mut self,
        count: u64,
        mut keep: impl FnMut(&Self, u64, RawRecord) -> Result<(), CacheError>,
    ) -> Result<(), CacheError> {
        let bad = |what: &str| Err(CacheError::Format(what.to_string()));
        let mut number = 0u64;
        for i in 0..count {
            let prev = number;
            let raw = self.record(&mut number)?;
            if i > 0 && number == prev {
                return bad("record numbers out of order");
            }
            if number > MAX_RECORD_NUMBER {
                return bad("record number out of range");
            }
            keep(self, number, raw)?;
        }
        Ok(())
    }

    /// Reads the other names of files, which end the file.
    fn links(&mut self) -> Result<Vec<Link>, CacheError> {
        let count = self.varint()?;
        // Each takes at least 3 bytes: refuses absurd counts before allocating.
        if count > (self.b.len() - self.pos) as u64 / 3 {
            return Err(CacheError::Format("link count larger than the file".into()));
        }
        let mut links = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let (number, parent, len) = (self.varint()?, self.varint()?, self.varint()?);
            links.push(Link { number, parent, name: self.str(len as usize)?.into() });
        }
        if self.pos != self.b.len() {
            return Err(CacheError::Format("trailing bytes".into()));
        }
        Ok(links)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CacheError> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.b.len());
        let end = end.ok_or_else(|| CacheError::Format("truncated".into()))?;
        let s = &self.b[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, CacheError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, CacheError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    #[inline(always)]
    fn varint(&mut self) -> Result<u64, CacheError> {
        let first = self.u8()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        let mut v = u64::from(first & 0x7f);
        for shift in (7..64).step_by(7) {
            let byte = self.u8()?;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(CacheError::Format("varint too long".into()))
    }
    fn str(&mut self, len: usize) -> Result<&'a str, CacheError> {
        std::str::from_utf8(self.take(len)?).map_err(|_| CacheError::Format("name is not UTF-8".into()))
    }
    fn str_at(&self, (at, len): (usize, usize)) -> Result<&'a str, CacheError> {
        std::str::from_utf8(&self.b[at..at + len]).map_err(|_| CacheError::Format("name is not UTF-8".into()))
    }
    /// Reads one record, adding its number delta to `number`; the name is skipped over.
    fn record(&mut self, number: &mut u64) -> Result<RawRecord, CacheError> {
        *number = number.checked_add(self.varint()?).ok_or_else(|| CacheError::Format("record number overflow".into()))?;
        let parent = self.varint()?;
        let size = self.varint()?;
        let z = self.varint()?;
        let modified = ((z >> 1) as i64) ^ -((z & 1) as i64);
        let flags = self.u8()?;
        let (is_dir, hidden) = (flags & 1 != 0, flags & 2 != 0);
        let len = self.varint()? as usize;
        let at = self.pos;
        self.take(len)?;
        Ok(RawRecord { parent, size, modified, is_dir, hidden, name: (at, len) })
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// A fast non-cryptographic checksum (8 bytes per step) that catches truncation and bit rot.
fn checksum(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let (chunks, rest) = bytes.as_chunks::<8>();
    for c in chunks {
        h = (h ^ u64::from_le_bytes(*c)).rotate_left(29).wrapping_mul(K);
    }
    for &b in rest {
        h = (h ^ u64::from(b)).rotate_left(29).wrapping_mul(K);
    }
    h ^ (h >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::changes::tests::shape;
    use crate::scan::records::tests::rec;

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lostbyte-cache-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn sample() -> VolumeCache {
        let mut t = RecordTable::new(5, "X:\\");
        t.insert(30, rec("docs Ã¼nÃ¯code", 5, 0, true)).unwrap();
        t.insert(40, FileRecord { name: "a.bin".into(), parent: 30, size: u64::MAX / 3, is_dir: false, hidden: false, modified: -5 })
            .unwrap();
        t.insert(1_000_000, FileRecord { name: "far.txt".into(), parent: 5, size: 7, is_dir: false, hidden: false, modified: 1_700_000_000 })
            .unwrap();
        VolumeCache {
            header: CacheHeader {
                path: "X:\\".into(),
                volume_serial: 0xDEAD_BEEF,
                method: Method::Mft,
                saved_at: 1_765_000_000,
                journal: Some(JournalState { journal_id: 0x01D9_0000_1234, next_usn: 987_654_321 }),
                skipped: 2,
            },
            table: t,
            links: vec![Link { number: 40, parent: 5, name: "zweiter Name ü".into() }, Link { number: 40, parent: 30, name: "c.bin".into() }],
        }
    }

    #[test]
    fn a_walk_of_a_drive_is_kept_by_record_numbers() {
        use crate::tree::{FlatEntries, RawEntry};
        let from_walk = |walked, volume| VolumeCache::decode(&VolumeCache::encode_walk(Path::new("X:\\"), &walked, volume)).unwrap();
        let e = |name: &str, parent, is_dir| RawEntry { name: name.into(), parent, size: 4, is_dir, hidden: false, modified: 1 };
        let walked = |ids: Vec<u128>| Walked {
            entries: FlatEntries::from_entries(&[e("X:\\", NO_PARENT, true), e("docs", 0, true), e("a.txt", 1, false)]),
            ids,
            links: vec![(2, 0, "b.txt".into())],
            skipped: 3,
        };
        let position = JournalState { journal_id: 8, next_usn: 9 };
        let c = from_walk(walked(vec![0, 30 | 7 << 48, 41 | 2 << 48]), Some((77, position)));
        assert_eq!((c.header.journal, c.header.volume_serial, c.header.skipped), (Some(position), 77, 3));
        assert_eq!((c.table.root(), c.table.get(41).unwrap().parent, c.table.get(30).unwrap().parent), (5, 30, 5));
        assert_eq!(c.links, [Link { number: 41, parent: 5, name: "b.txt".into() }]);
        // Ids that are not record numbers: kept in walk order, and never brought up to date.
        for ids in [vec![0, 30, 30], vec![0, 30, 0], vec![0, 5, 41], vec![0, 1 << 70, 41], vec![0, 30, 1 << 40]] {
            let c = from_walk(walked(ids), Some((77, position)));
            assert_eq!((c.header.journal, c.links.len(), c.table.get(2).unwrap().parent), (None, 0, 1));
            assert_eq!(c.to_result().tree.node(0).size, 4);
        }
    }

    #[test]
    fn round_trip_through_bytes_and_disk() {
        let c = sample();
        let bytes = c.encode();
        assert_eq!(VolumeCache::decode(&bytes).unwrap(), c);

        let dir = temp_dir("rt");
        let file = c.save(&dir).unwrap();
        assert!(file.ends_with("vol-X.lbcache"));
        let back = VolumeCache::load(&dir, Path::new("x:")).unwrap().unwrap();
        assert_eq!(back, c);
        assert_eq!(shape(&back.to_result().tree), shape(&c.table.build().tree));
        assert_eq!(back.to_result().skipped, 2);
        // Nothing cached for another path.
        assert!(VolumeCache::load(&dir, Path::new("Y:\\")).unwrap().is_none());
        VolumeCache::remove(&dir, Path::new("X:\\")).unwrap();
        assert!(VolumeCache::load(&dir, Path::new("X:\\")).unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    fn same_result(a: &ScanResult, b: &ScanResult) {
        assert_eq!((a.method, a.skipped, a.tree.len(), a.tree.orphans), (b.method, b.skipped, b.tree.len(), b.tree.orphans));
        assert_eq!(a.tree.root(), b.tree.root());
        for i in 0..a.tree.len() as NodeId {
            let (x, y) = (a.tree.node(i), b.tree.node(i));
            assert_eq!((a.tree.name(i), x.parent, x.size, x.files, x.is_dir, x.hidden, x.modified), (b.tree.name(i), y.parent, y.size, y.files, y.is_dir, y.hidden, y.modified));
            assert_eq!(a.tree.children(i), b.tree.children(i));
        }
    }

    fn odd_table(root: u64, numbers: impl Iterator<Item = u64>) -> VolumeCache {
        let mut c = sample();
        let mut t = RecordTable::new(root, "R:\\");
        let mut dirs = vec![root];
        for (k, n) in numbers.enumerate() {
            let parent = match k % 7 {
                5 => 999_999_999,
                6 => n,
                _ => dirs[k % dirs.len()],
            };
            let is_dir = k % 3 == 0;
            t.insert(n, FileRecord { name: format!("n{k} é").into(), parent, size: k as u64 * 3, is_dir, hidden: k % 5 == 1, modified: k as i64 - 4 })
                .unwrap();
            if is_dir {
                dirs.push(n);
            }
        }
        c.table = t;
        c
    }

    #[test]
    fn direct_decode_matches_the_table_build() {
        let cases = [
            sample(),
            odd_table(5, 6..3000),
            odd_table(0, 1..500),
            odd_table(2_000, (0..1500).map(|i| i * 3)),
            odd_table(40, (0..300).map(|i| i * 100_000 + 7)),
        ];
        for c in cases {
            let bytes = c.encode();
            let (direct, header) = VolumeCache::decode_result(&bytes).unwrap();
            assert_eq!(header, c.header);
            same_result(&direct, &c.to_result());
            match VolumeCache::decode(&bytes) {
                Ok(back) => same_result(&direct, &back.to_result()),
                Err(e) => assert!(c.table.iter().last().unwrap().0 > max_dense_number(c.table.len()), "{e}"),
            }
        }
        let bytes = sample().encode();
        for cut in [0, 7, 20, bytes.len() / 2, bytes.len() - 1] {
            assert!(VolumeCache::decode_result(&bytes[..cut]).is_err(), "truncated at {cut}");
        }
    }

    #[test]
    fn corrupt_files_are_refused() {
        let bytes = sample().encode();
        for cut in [0, 7, 20, bytes.len() / 2, bytes.len() - 1] {
            assert!(VolumeCache::decode(&bytes[..cut]).is_err(), "truncated at {cut}");
        }
        let mut flipped = bytes.clone();
        flipped[bytes.len() / 2] ^= 0x40;
        assert!(matches!(VolumeCache::decode(&flipped), Err(CacheError::Format(m)) if m.contains("checksum")));
        let mut newer = bytes.clone();
        newer[8] = 99;
        assert!(matches!(VolumeCache::decode(&newer), Err(CacheError::Format(m)) if m.contains("version")));
    }

    fn raw_cache(root: u64, count: u64, records: &[(u64, u64, u64, &[u8])]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&[0u8; 40]);
        out.extend_from_slice(&root.to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(b"X:\\");
        out.extend_from_slice(&count.to_le_bytes());
        for &(delta, parent, size, name) in records {
            put_varint(&mut out, delta);
            put_varint(&mut out, parent);
            put_varint(&mut out, size);
            put_varint(&mut out, 0);
            out.push(u8::from(size == 0));
            put_varint(&mut out, name.len() as u64);
            out.extend_from_slice(name);
        }
        put_varint(&mut out, 0);
        let sum = checksum(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    fn both_refuse(bytes: &[u8]) {
        assert!(VolumeCache::decode(bytes).is_err());
        assert!(VolumeCache::decode_result(bytes).is_err());
    }

    #[test]
    fn hostile_record_numbers_are_refused_without_huge_allocations() {
        let sparse = raw_cache(0, 2, &[(0, 0, 0, b"R"), (MAX_RECORD_NUMBER, 0, 5, b"far")]);
        assert!(matches!(VolumeCache::decode(&sparse), Err(CacheError::Format(m)) if m.contains("sparse")));
        let (r, _) = VolumeCache::decode_result(&sparse).unwrap();
        assert_eq!(r.tree.node(r.tree.root()).size, 5);

        both_refuse(&raw_cache(MAX_RECORD_NUMBER + 9, 1, &[(MAX_RECORD_NUMBER + 9, 0, 0, b"R")]));
        both_refuse(&raw_cache(0, 2, &[(u64::MAX, 0, 0, b"R"), (5, 0, 0, b"x")]));
        both_refuse(&raw_cache(3, 2, &[(3, 3, 0, b"R"), (0, 3, 1, b"dup")]));
        both_refuse(&raw_cache(0, 1, &[(1, 0, 0, b"R")]));
        both_refuse(&raw_cache(0, 1 << 40, &[(0, 0, 0, b"R")]));
        both_refuse(&raw_cache(0, 1, &[(0, 0, 0, &[0xff, 0xfe])]));

        // More links than the file can hold.
        let mut links = raw_cache(0, 1, &[(0, 0, 0, b"R")]);
        links.truncate(links.len() - 9);
        put_varint(&mut links, 1 << 60);
        let sum = checksum(&links);
        links.extend_from_slice(&sum.to_le_bytes());
        both_refuse(&links);
    }

    #[test]
    fn huge_sizes_saturate_instead_of_overflowing() {
        let bytes = raw_cache(0, 3, &[(0, 0, 0, b"R"), (1, 0, u64::MAX, b"a"), (1, 0, u64::MAX, b"b")]);
        let (r, _) = VolumeCache::decode_result(&bytes).unwrap();
        assert_eq!(r.tree.node(r.tree.root()).size, u64::MAX);
        assert_eq!(VolumeCache::decode(&bytes).unwrap().to_result().tree.node(0).size, u64::MAX);
    }

    #[test]
    fn garbled_caches_with_valid_checksums_never_panic() {
        let mut base = odd_table(5, 6..400);
        base.links = sample().links;
        let base = base.encode();
        let reseal = |mut b: Vec<u8>| {
            if b.len() >= 8 {
                let n = b.len() - 8;
                let sum = checksum(&b[..n]);
                b[n..].copy_from_slice(&sum.to_le_bytes());
            }
            b
        };
        for cut in 0..base.len() {
            let b = reseal(base[..cut].to_vec());
            let _ = VolumeCache::decode(&b);
            let _ = VolumeCache::decode_result(&b);
        }
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let mut b = base.clone();
            for _ in 0..1 + rnd() % 4 {
                let at = 12 + (rnd() as usize) % (b.len() - 20);
                b[at] = rnd() as u8;
            }
            let b = reseal(b);
            if let Ok(c) = VolumeCache::decode(&b) {
                let _ = c.to_result();
            }
            let _ = VolumeCache::decode_result(&b);
        }
    }

    #[test]
    fn walk_results_are_cached_by_folder() {
        let dir = temp_dir("walk");
        let scanned = dir.join("data");
        fs::create_dir_all(scanned.join("sub")).unwrap();
        fs::write(scanned.join("sub/f.bin"), [0u8; 123]).unwrap();
        fs::write(scanned.join("g.txt"), [0u8; 4]).unwrap();
        let (result, walked) = crate::scan::walk::scan_records(&scanned, &crate::scan::Progress::default()).unwrap();
        let file = VolumeCache::save_walk(&dir, &scanned, walked, None).unwrap();
        assert!(file.file_name().unwrap().to_str().unwrap().starts_with("dir-"));
        let (back, header) = load_result_in(&dir, &scanned).unwrap().unwrap();
        assert_eq!((header.method, header.journal), (Method::Walk, None));
        assert_eq!(shape(&back.tree), shape(&result.tree));
        assert_eq!(back.tree.node(back.tree.root()).size, 127);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys_and_names() {
        assert_eq!(cache_key(Path::new("c:")), "C:\\");
        assert_eq!(file_name(Path::new("d:\\")), "vol-D.lbcache");
        assert_eq!(file_name(Path::new("/a/b/")), file_name(Path::new("/a/b")));
        assert_ne!(file_name(Path::new("/a/b")), file_name(Path::new("/a/c")));
    }

    /// Times the cache and the rebuild on a synthetic 1M-record volume. Run with
    /// `cargo test --release -p lostbyte-core -- --ignored --nocapture bench_1m`.
    #[test]
    #[ignore]
    fn bench_1m() {
        use crate::scan::changes::{Change, FileStat, apply, reason};
        use std::time::Instant;
        const N: u64 = 1_000_000;
        let mut t = RecordTable::with_capacity(N as usize + 64, 5, "C:\\");
        // ~1 folder per 20 entries, nested up to a few levels; numbers dense from 24.
        let mut dirs = vec![5u64];
        for n in 24..24 + N {
            let parent = dirs[(n as usize * 7919) % dirs.len()];
            if n % 20 == 0 {
                t.insert(n, rec(&format!("folder {n}"), parent, 0, true)).unwrap();
                dirs.push(n);
            } else {
                t.insert(n, FileRecord {
                    name: format!("file name {n}.dat").into(),
                    parent,
                    size: n * 37 % 10_000_000,
                    is_dir: false,
                    hidden: n % 3 == 0,
                    modified: 1_700_000_000 + n as i64,
                })
                .unwrap();
            }
        }
        let cache = VolumeCache {
            header: CacheHeader {
                path: "C:\\".into(),
                volume_serial: 1,
                method: Method::Mft,
                saved_at: now(),
                journal: Some(JournalState { journal_id: 1, next_usn: 1 }),
                skipped: 0,
            },
            table: t,
            links: Vec::new(),
        };

        let s = Instant::now();
        let built = cache.table.build();
        let build_ms = s.elapsed().as_secs_f64() * 1e3;
        assert_eq!(built.tree.len() as u64, N + 1);
        assert_eq!(built.tree.orphans, 0);

        let s = Instant::now();
        let bytes = cache.encode();
        let encode_ms = s.elapsed().as_secs_f64() * 1e3;
        let dir = temp_dir("bench");
        let s = Instant::now();
        cache.save(&dir).unwrap();
        let save_ms = s.elapsed().as_secs_f64() * 1e3;
        let s = Instant::now();
        let (loaded, _) = load_result_in(&dir, Path::new("C:\\")).unwrap().unwrap();
        let load_ms = s.elapsed().as_secs_f64() * 1e3;
        assert_eq!(loaded.tree.len() as u64, N + 1);

        // 10k changes: creates, moves, deletes, resizes.
        let mut table = cache.table.clone();
        let changes: Vec<Change> = (0..10_000u64)
            .map(|i| {
                let (file, parent, r) = match i % 4 {
                    0 => (24 + N + i, 5, reason::FILE_CREATE | reason::DATA_EXTEND | reason::CLOSE),
                    1 => (25 + i * 50, dirs[i as usize % dirs.len()], reason::RENAME_NEW_NAME | reason::CLOSE),
                    2 => (26 + i * 50, 5, reason::FILE_DELETE | reason::CLOSE),
                    _ => (27 + i * 50, table.get(27 + i * 50).map_or(5, |r| r.parent), reason::DATA_EXTEND | reason::CLOSE),
                };
                Change { usn: i as i64, file_ref: file, parent_ref: parent, reason: r, attributes: 0x20, name: format!("n{i}").into(), timestamp: 0 }
            })
            .collect();
        let s = Instant::now();
        let stats = apply(&mut table, &changes, &mut |_| Some(FileStat { size: 1, modified: 0 }));
        let apply_ms = s.elapsed().as_secs_f64() * 1e3;
        let s = Instant::now();
        let rebuilt = table.build();
        let rebuild_ms = s.elapsed().as_secs_f64() * 1e3;
        assert!(stats.deleted > 0 && stats.created > 0);
        assert_eq!(rebuilt.tree.orphans, 0);
        fs::remove_dir_all(&dir).unwrap();
        eprintln!(
            "1M records: build {build_ms:.0} ms, encode {encode_ms:.0} ms ({:.1} MB), save {save_ms:.0} ms, \
             load+build {load_ms:.0} ms, apply 10k changes {apply_ms:.1} ms, rebuild {rebuild_ms:.0} ms, tree {:.0} MB",
            bytes.len() as f64 / 1e6,
            built.tree.approx_bytes() as f64 / 1e6,
        );
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Every number is read back as it was written, and nothing after it is touched.
    #[kani::proof]
    #[kani::unwind(12)]
    fn numbers_come_back() {
        let v: u64 = kani::any();
        let mut out = Vec::with_capacity(16);
        put_varint(&mut out, v);
        assert!(out.len() <= 10);
        let mut r = Reader { b: &out, pos: 0 };
        assert!(matches!(r.varint(), Ok(x) if x == v));
        assert!(r.pos == out.len());
    }

    /// Times are stored as unsigned numbers; every one comes back.
    #[kani::proof]
    fn times_come_back() {
        let t: i64 = kani::any();
        let z = ((t << 1) ^ (t >> 63)) as u64;
        assert!(((z >> 1) as i64) ^ -((z & 1) as i64) == t);
    }

    /// Reading a record from any 32 bytes never crashes or reads past them.
    #[kani::proof]
    #[kani::unwind(12)]
    fn any_record_is_safe_to_read() {
        let bytes: [u8; 32] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let mut r = Reader { b: &bytes[..len], pos: 0 };
        let mut number: u64 = kani::any();
        if let Ok(raw) = r.record(&mut number) {
            assert!(r.pos <= len);
            assert!(raw.name.0 + raw.name.1 == r.pos);
        }
    }

    /// Taking any number of bytes from any place gives exactly those, or an error.
    #[kani::proof]
    fn take_stays_inside() {
        let bytes: [u8; 64] = kani::any();
        let (pos, n): (usize, usize) = (kani::any(), kani::any());
        kani::assume(pos <= bytes.len());
        let mut r = Reader { b: &bytes, pos };
        match r.take(n) {
            Ok(s) => assert!(s.len() == n && r.pos == pos + n && r.pos <= bytes.len()),
            Err(_) => assert!(n > bytes.len() - pos && r.pos == pos),
        }
    }
}
