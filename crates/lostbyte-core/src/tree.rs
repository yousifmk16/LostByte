//! The in-memory size tree every view shares.
//!
//! Compact representation:
//! - [`CompactNode`]: **20 bytes** per node (no `name_len`, no `first_child`, no `child_count`, no `files`).
//! - [`DirMeta`]: **12 bytes** per folder only (siblings are stored contiguously in BFS order, so
//!   `children(id)` is a `Range<NodeId>` with zero `Vec<NodeId>`).
//! - [`NameArena`]: UTF-8 names compressed in `32 KiB` deflate blocks (`miniz_oxide` level 1) with a
//!   4-slot thread-local LRU cache (~128 KiB/thread) for fast sequential reads.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::{Deref, Range};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rayon::prelude::*;

/// Index of a node in `Tree`.
pub type NodeId = u32;

/// Marks "no parent" in [`RawEntry::parent`] and [`Node::parent`]. Only the root has it.
pub const NO_PARENT: NodeId = NodeId::MAX;

/// Sizes `< BIG_SIZE_SENTINEL` fit directly inside `CompactNode::size_or_idx`.
/// Larger sizes store `BIG_SIZE_SENTINEL + idx` pointing into `Tree::big_sizes`.
/// Half of the numbers are places, so there are always enough: 65,536 of them were not, on a
/// drive with more files and folders over 4 GB than that.
const BIG_SIZE_SENTINEL: u32 = 0x8000_0000;

/// Sentinel stored in `dir_and_flags & DIR_MASK` for files.
const NO_DIR: u32 = 0x7FFF_FFFF;
const HIDDEN_BIT: u32 = 0x8000_0000;
const DIR_MASK: u32 = 0x7FFF_FFFF;

/// Uncompressed block size for [`NameArena`].
const NAME_BLOCK_BYTES: usize = 32 * 1024;
const NAME_CACHE_SLOTS: usize = 4;

static NEXT_ARENA_ID: AtomicU64 = AtomicU64::new(1);

/// One file or folder as a scanner reports it, before sizes are rolled up.
#[derive(Debug, Clone)]
pub struct RawEntry {
    pub name: Box<str>,
    /// Index of the parent entry in the same list, or [`NO_PARENT`] for the root.
    pub parent: NodeId,
    /// Logical size in bytes. Folders report 0; their size is computed.
    pub size: u64,
    pub is_dir: bool,
    /// Windows marks it hidden (`FILE_ATTRIBUTE_HIDDEN`).
    pub hidden: bool,
    /// Last modification time as seconds since the Unix epoch, 0 when unknown.
    pub modified: i64,
}

/// Public value view of one node in [`Tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// For a file its own size; for a folder the sum of everything inside.
    pub size: u64,
    pub modified: i64,
    pub parent: NodeId,
    /// Number of files at or below this node (1 for a file).
    pub files: u32,
    pub is_dir: bool,
    /// Windows marks it hidden; the Analyze page leaves it out unless asked.
    pub hidden: bool,
}

/// Packed 20-byte node representation stored in [`Tree::nodes`].
#[derive(Debug, Clone, Copy)]
struct CompactNode {
    /// File/folder size if `< BIG_SIZE_SENTINEL`, else `BIG_SIZE_SENTINEL + big_sizes_idx`.
    size_or_idx: u32,
    parent: NodeId,
    /// Unix timestamp clamped to `u32` (seconds since 1970; good until 2106).
    modified: u32,
    /// Start byte offset in [`NameArena`]. Length is `next_node.name_off - self.name_off`.
    name_off: u32,
    /// Bit 31 = `hidden`; bits 0..=30 = index into `Tree::dirs`, or `NO_DIR` for files.
    dir_and_flags: u32,
}

const _: () = assert!(std::mem::size_of::<CompactNode>() == 20);

/// Per-folder metadata stored in [`Tree::dirs`] (12 bytes per folder only).
#[derive(Debug, Clone, Copy)]
struct DirMeta {
    first_child: NodeId,
    child_count: u32,
    files: u32,
}

const _: () = assert!(std::mem::size_of::<DirMeta>() == 12);

/// Small-string optimized owned name returned by [`Tree::name`].
/// Avoids heap allocation for names up to 64 bytes (~98% of filesystem names).
pub enum NameStr {
    Inline { buf: [u8; 64], len: u8 },
    Heap(Box<str>),
}

impl NameStr {
    #[inline]
    pub fn from_str_slice(s: &str) -> NameStr {
        if s.len() <= 64 {
            let mut buf = [0u8; 64];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            NameStr::Inline { buf, len: s.len() as u8 }
        } else {
            NameStr::Heap(s.into())
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            NameStr::Inline { buf, len } => {
                // SAFETY: only constructed from valid UTF-8 slices.
                unsafe { std::str::from_utf8_unchecked(&buf[..usize::from(*len)]) }
            }
            NameStr::Heap(s) => s,
        }
    }
}

impl Clone for NameStr {
    fn clone(&self) -> Self {
        NameStr::from_str_slice(self.as_str())
    }
}

impl Deref for NameStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for NameStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for NameStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for NameStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl PartialEq for NameStr {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for NameStr {}

impl PartialEq<str> for NameStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for NameStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialOrd for NameStr {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NameStr {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl std::hash::Hash for NameStr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

/// Deflate-block-compressed UTF-8 name storage.
#[derive(Debug, Clone)]
struct NameArena {
    arena_id: u64,
    compressed: Box<[u8]>,
    /// Start offset in `compressed` of each block, with a trailing sentinel (`compressed.len()`).
    block_offs: Box<[u32]>,
    total_len: u32,
}

impl Default for NameArena {
    fn default() -> Self {
        NameArena {
            arena_id: 0,
            compressed: Box::new([]),
            block_offs: Box::new([0]),
            total_len: 0,
        }
    }
}

struct NameCacheEntry {
    arena_id: u64,
    block: u32,
    use_tick: u64,
    data: Vec<u8>,
}

struct NameCache {
    tick: u64,
    slots: Vec<NameCacheEntry>,
}

thread_local! {
    static NAME_CACHE: RefCell<NameCache> = const {
        RefCell::new(NameCache { tick: 0, slots: Vec::new() })
    };
}

impl NameArena {
    fn from_raw(raw: &[u8]) -> NameArena {
        if raw.is_empty() {
            return NameArena::default();
        }
        let arena_id = NEXT_ARENA_ID.fetch_add(1, Ordering::Relaxed);
        let total_len = u32::try_from(raw.len()).expect("tree name arena exceeded 4 GiB");
        let chunks: Vec<Vec<u8>> = if raw.len() >= NAME_BLOCK_BYTES * 2 {
            raw.par_chunks(NAME_BLOCK_BYTES)
                .map(|chunk| miniz_oxide::deflate::compress_to_vec(chunk, 1))
                .collect()
        } else {
            raw.chunks(NAME_BLOCK_BYTES)
                .map(|chunk| miniz_oxide::deflate::compress_to_vec(chunk, 1))
                .collect()
        };
        let total_comp: usize = chunks.iter().map(Vec::len).sum();
        let mut compressed = Vec::with_capacity(total_comp);
        let mut block_offs = Vec::with_capacity(chunks.len() + 1);
        for c in chunks {
            block_offs.push(u32::try_from(compressed.len()).expect("compressed arena exceeded 4 GiB"));
            compressed.extend_from_slice(&c);
        }
        block_offs.push(u32::try_from(compressed.len()).expect("compressed arena exceeded 4 GiB"));
        NameArena {
            arena_id,
            compressed: compressed.into_boxed_slice(),
            block_offs: block_offs.into_boxed_slice(),
            total_len,
        }
    }

    #[inline]
    fn block_range(&self, block: usize) -> &[u8] {
        let s = self.block_offs[block] as usize;
        let e = self.block_offs[block + 1] as usize;
        &self.compressed[s..e]
    }

    #[inline]
    fn approx_bytes(&self) -> usize {
        self.compressed.len() + self.block_offs.len() * 4
    }

    fn with_slice<R>(&self, start: usize, end: usize, f: impl FnOnce(&str) -> R) -> R {
        if start >= end || end > self.total_len as usize {
            return f("");
        }
        let b0 = start / NAME_BLOCK_BYTES;
        let b1 = (end - 1) / NAME_BLOCK_BYTES;
        if b0 == b1 {
            let off0 = start - b0 * NAME_BLOCK_BYTES;
            let off1 = end - b0 * NAME_BLOCK_BYTES;
            // Copied out, so `f` may read other names while the cache is not borrowed.
            let name = self.with_block(b0, |data| {
                let s = data.get(off0..off1).map_or("", |b| unsafe { std::str::from_utf8_unchecked(b) });
                NameStr::from_str_slice(s)
            });
            f(name.as_ref())
        } else {
            let mut buf = Vec::with_capacity(end - start);
            for b in b0..=b1 {
                let b_start = b * NAME_BLOCK_BYTES;
                let lo = start.saturating_sub(b_start);
                let hi = (end - b_start).min(NAME_BLOCK_BYTES);
                self.with_block(b, |bytes| {
                    let hi = hi.min(bytes.len());
                    if lo < hi {
                        buf.extend_from_slice(&bytes[lo..hi]);
                    }
                });
            }
            let s = std::str::from_utf8(&buf).unwrap_or("");
            f(s)
        }
    }

    /// Runs `f` on the unpacked bytes of `block`, kept for the next names in it.
    fn with_block<R>(&self, block: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        NAME_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(idx) = cache.slots.iter().position(|e| e.arena_id == self.arena_id && e.block == block as u32) {
                cache.slots[idx].use_tick = tick;
                return f(&cache.slots[idx].data);
            }
            let decomp = miniz_oxide::inflate::decompress_to_vec_with_limit(
                self.block_range(block),
                NAME_BLOCK_BYTES,
            )
            .unwrap_or_default();
            let idx = if cache.slots.len() < NAME_CACHE_SLOTS {
                cache.slots.push(NameCacheEntry { arena_id: self.arena_id, block: block as u32, use_tick: tick, data: decomp });
                cache.slots.len() - 1
            } else {
                let lru = cache
                    .slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.use_tick)
                    .map_or(0, |(i, _)| i);
                cache.slots[lru] = NameCacheEntry { arena_id: self.arena_id, block: block as u32, use_tick: tick, data: decomp };
                lru
            };
            f(&cache.slots[idx].data)
        })
    }

    fn decompress_all(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_len as usize);
        let n_blocks = self.block_offs.len().saturating_sub(1);
        for b in 0..n_blocks {
            if let Ok(mut d) = miniz_oxide::inflate::decompress_to_vec_with_limit(self.block_range(b), NAME_BLOCK_BYTES) {
                out.append(&mut d);
            }
        }
        out
    }
}

/// What is different on disk since a tree was made; see [`Tree::with`].
#[derive(Debug, Default)]
pub struct Changes {
    pub gone: HashSet<NodeId>,
    /// Files with another size now, and when they were changed.
    pub resized: HashMap<NodeId, (u64, i64)>,
    /// New files; `parent` is the node of the folder they are in.
    pub added: Vec<RawEntry>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.gone.is_empty() && self.resized.is_empty() && self.added.is_empty()
    }
}

/// Flattened input for [`Tree::build_flat`] so cache decode skips allocating millions of `Box<str>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlatEntries {
    pub parents: Vec<NodeId>,
    pub sizes: Vec<u64>,
    pub modified: Vec<i64>,
    /// Bit 0 = `is_dir`, bit 1 = `hidden`.
    pub flags: Vec<u8>,
    /// Start offset in `names` for each entry (`len == count + 1`).
    pub name_offs: Vec<u32>,
    pub names: Vec<u8>,
}

/// What [`Tree::build_flat`] only reads.
#[derive(Clone, Copy)]
struct Parts<'a> {
    parents: &'a [NodeId],
    flags: &'a [u8],
    name_offs: &'a [u32],
    names: &'a [u8],
}

impl FlatEntries {
    /// Empty, with room for `n` entries whose names take `name_bytes` together.
    pub fn with_capacity(n: usize, name_bytes: usize) -> FlatEntries {
        let mut name_offs = Vec::with_capacity(n + 1);
        name_offs.push(0);
        FlatEntries {
            parents: Vec::with_capacity(n),
            sizes: Vec::with_capacity(n),
            modified: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            name_offs,
            names: Vec::with_capacity(name_bytes),
        }
    }

    pub fn len(&self) -> usize {
        self.parents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parents.is_empty()
    }

    /// Adds an entry to a list made by [`FlatEntries::with_capacity`].
    pub fn push(&mut self, name: &str, parent: NodeId, size: u64, modified: i64, is_dir: bool, hidden: bool) {
        self.names.extend_from_slice(clamp_name(name).as_bytes());
        self.name_offs.push(u32::try_from(self.names.len()).expect("tree name arena exceeded 4 GiB"));
        self.parents.push(parent);
        self.sizes.push(if is_dir { 0 } else { size });
        self.modified.push(modified);
        self.flags.push(u8::from(is_dir) | (u8::from(hidden) << 1));
    }

    pub fn name(&self, i: usize) -> &str {
        std::str::from_utf8(&self.names[self.name_offs[i] as usize..self.name_offs[i + 1] as usize]).unwrap_or("")
    }

    pub fn is_dir(&self, i: usize) -> bool {
        self.flags[i] & 1 != 0
    }

    pub fn is_hidden(&self, i: usize) -> bool {
        self.flags[i] & 2 != 0
    }

    /// Takes out the entries that are `gone`, in place. The parents are left as they are.
    pub fn remove(&mut self, gone: &[bool]) {
        let (mut to, mut end) = (0, 0);
        for i in (0..self.len()).filter(|&i| !gone[i]) {
            let name = self.name_offs[i] as usize..self.name_offs[i + 1] as usize;
            let len = name.len();
            self.names.copy_within(name, end);
            end += len;
            self.parents[to] = self.parents[i];
            self.sizes[to] = self.sizes[i];
            self.modified[to] = self.modified[i];
            self.flags[to] = self.flags[i];
            to += 1;
            // Never after the start of the next name still to be read: `to <= i + 1`.
            self.name_offs[to] = end as u32;
        }
        self.names.truncate(end);
        self.name_offs.truncate(to + 1);
        self.parents.truncate(to);
        self.sizes.truncate(to);
        self.modified.truncate(to);
        self.flags.truncate(to);
    }

    pub fn from_entries(entries: &[RawEntry]) -> FlatEntries {
        let n = entries.len();
        let mut parents = Vec::with_capacity(n);
        let mut sizes = Vec::with_capacity(n);
        let mut modified = Vec::with_capacity(n);
        let mut flags = Vec::with_capacity(n);
        let mut name_offs = Vec::with_capacity(n + 1);
        let name_bytes: usize = entries.iter().map(|e| e.name.len().min(u16::MAX as usize)).sum();
        let mut names = Vec::with_capacity(name_bytes);
        for e in entries {
            let s = clamp_name(&e.name);
            name_offs.push(u32::try_from(names.len()).expect("tree name arena exceeded 4 GiB"));
            names.extend_from_slice(s.as_bytes());
            parents.push(e.parent);
            sizes.push(if e.is_dir { 0 } else { e.size });
            modified.push(e.modified);
            flags.push(u8::from(e.is_dir) | (u8::from(e.hidden) << 1));
        }
        name_offs.push(u32::try_from(names.len()).expect("tree name arena exceeded 4 GiB"));
        FlatEntries { parents, sizes, modified, flags, name_offs, names }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    nodes: Vec<CompactNode>,
    dirs: Vec<DirMeta>,
    big_sizes: Vec<u64>,
    names: NameArena,
    root: NodeId,
    /// Entries the build could not attach under the root (missing parent or a loop).
    pub orphans: u64,
    /// The root only groups several scanned places (see [`Tree::combine`]); paths start below it.
    pub virtual_root: bool,
}

/// Truncates `s` to at most `u16::MAX` bytes on a UTF-8 char boundary.
#[inline]
fn clamp_name(s: &str) -> &str {
    if s.len() <= u16::MAX as usize {
        return s;
    }
    let mut end = u16::MAX as usize;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[inline]
fn encode_size(size: u64, big_sizes: &mut Vec<u64>) -> u32 {
    if size < u64::from(BIG_SIZE_SENTINEL) {
        size as u32
    } else {
        let idx = big_sizes.len() as u32;
        big_sizes.push(size);
        BIG_SIZE_SENTINEL + idx
    }
}

#[inline]
fn decode_size(size_or_idx: u32, big_sizes: &[u64]) -> u64 {
    if size_or_idx < BIG_SIZE_SENTINEL {
        u64::from(size_or_idx)
    } else {
        big_sizes[(size_or_idx - BIG_SIZE_SENTINEL) as usize]
    }
}

#[inline]
fn encode_modified(m: i64) -> u32 {
    m.clamp(0, i64::from(u32::MAX)) as u32
}

impl Tree {
    /// Builds the tree from scanner output. `root` is the entry to treat as the top.
    ///
    /// Entries whose parent chain does not reach `root` are counted in [`Tree::orphans`]
    /// and left out of the rolled-up sizes.
    pub fn build(entries: Vec<RawEntry>, root: NodeId) -> Tree {
        let n = entries.len();
        if n == 0 || (root as usize) >= n {
            return Tree::default();
        }
        Self::build_flat(FlatEntries::from_entries(&entries), root)
    }

    /// Builds a compact [`Tree`] directly from flat arrays (zero per-entry `Box<str>` allocations).
    pub fn build_flat(flat: FlatEntries, root: NodeId) -> Tree {
        Self::build_flat_in_order(flat, root).0
    }

    /// [`Tree::build_flat`], with the entry each node came from: `order[node_id]`.
    fn build_flat_in_order(flat: FlatEntries, root: NodeId) -> (Tree, Vec<NodeId>) {
        let FlatEntries { parents, sizes, modified, flags, name_offs, names } = flat;
        Self::build_parts(Parts { parents: &parents, flags: &flags, name_offs: &name_offs, names: &names }, sizes, modified, root)
    }

    /// [`Tree::build_flat`] that leaves the entries as they are.
    pub fn build_from(flat: &FlatEntries, root: NodeId) -> Tree {
        let parts = Parts { parents: &flat.parents, flags: &flat.flags, name_offs: &flat.name_offs, names: &flat.names };
        Self::build_parts(parts, flat.sizes.clone(), flat.modified.clone(), root).0
    }

    /// `sizes` and `modified` get those of the folders.
    fn build_parts(flat: Parts, mut sizes: Vec<u64>, mut modified: Vec<i64>, root: NodeId) -> (Tree, Vec<NodeId>) {
        let n = flat.parents.len();
        if n == 0 || (root as usize) >= n {
            return (Tree::default(), Vec::new());
        }
        let is_dir = |i: usize| (flat.flags[i] & 1) != 0;
        let is_hidden = |i: usize| (flat.flags[i] & 2) != 0;
        let raw_name = |i: usize| -> &str {
            let s = flat.name_offs[i] as usize;
            let e = flat.name_offs[i + 1] as usize;
            std::str::from_utf8(&flat.names[s..e]).unwrap_or("")
        };

        // 1. Counting sort children per parent into temporary `temp_children`.
        let mut counts = vec![0u32; n];
        for (i, &p) in flat.parents.iter().enumerate() {
            if i as NodeId != root && (p as usize) < n && p as usize != i && is_dir(p as usize) {
                counts[p as usize] += 1;
            }
        }
        let mut starts = vec![0u32; n];
        let mut acc = 0u32;
        for i in 0..n {
            starts[i] = acc;
            acc += counts[i];
        }
        let mut temp_children = vec![0u32; acc as usize];
        let mut fill = starts.clone();
        for (i, &p) in flat.parents.iter().enumerate() {
            if i as NodeId != root && (p as usize) < n && p as usize != i && is_dir(p as usize) {
                temp_children[fill[p as usize] as usize] = i as NodeId;
                fill[p as usize] += 1;
            }
        }
        drop(fill);

        // 2. Iterative traversal from root to find reachable nodes and roll up sizes/files/modified.
        let mut visited = vec![false; n];
        let mut order: Vec<NodeId> = Vec::with_capacity(n);
        let mut stack = vec![root];
        let mut files = vec![0u32; n];
        for (i, f) in files.iter_mut().enumerate() {
            if !is_dir(i) {
                *f = 1;
            }
        }
        visited[root as usize] = true;
        while let Some(id) = stack.pop() {
            order.push(id);
            let s = starts[id as usize] as usize;
            let e = s + counts[id as usize] as usize;
            for &c in &temp_children[s..e] {
                if !visited[c as usize] {
                    visited[c as usize] = true;
                    stack.push(c);
                }
            }
        }
        drop(stack);
        for &id in order.iter().rev() {
            let p = flat.parents[id as usize];
            if id != root && p != NO_PARENT {
                let sz = sizes[id as usize];
                let fc = files[id as usize];
                let md = modified[id as usize];
                sizes[p as usize] = sizes[p as usize].saturating_add(sz);
                files[p as usize] = files[p as usize].saturating_add(fc);
                modified[p as usize] = modified[p as usize].max(md);
            }
        }
        let orphans = (n - order.len()) as u64;
        drop(order);

        // 3. Sort each folder's children by size desc, then name asc.
        let mut runs: Vec<&mut [NodeId]> = Vec::new();
        let mut rest = &mut temp_children[..];
        for i in 0..n {
            let count = counts[i] as usize;
            let (run, tail) = std::mem::take(&mut rest).split_at_mut(count);
            rest = tail;
            if visited[i] && count > 1 {
                runs.push(run);
            }
        }
        let sizes_ref = &sizes;
        let name_offs_ref = &flat.name_offs;
        let names_ref = &flat.names;
        runs.par_iter_mut().with_min_len(64).for_each(|run| {
            run.sort_unstable_by(|&a, &b| {
                let sb = sizes_ref[b as usize];
                let sa = sizes_ref[a as usize];
                sb.cmp(&sa).then_with(|| {
                    let an = &names_ref[name_offs_ref[a as usize] as usize..name_offs_ref[a as usize + 1] as usize];
                    let bn = &names_ref[name_offs_ref[b as usize] as usize..name_offs_ref[b as usize + 1] as usize];
                    an.cmp(bn)
                })
            });
        });

        // 4. Emit nodes in BFS sibling-contiguous order so every folder's children form a Range<NodeId>.
        let total_reachable = visited.iter().filter(|&&v| v).count();
        let mut nodes: Vec<CompactNode> = Vec::with_capacity(total_reachable);
        let mut dirs: Vec<DirMeta> = Vec::new();
        let mut big_sizes: Vec<u64> = Vec::new();
        let mut out_names = Vec::with_capacity(flat.names.len());
        let mut bfs: Vec<NodeId> = Vec::with_capacity(total_reachable);

        // Push root at id 0.
        let push_node = |orig_id: NodeId,
                         parent_new: NodeId,
                         nodes: &mut Vec<CompactNode>,
                         dirs: &mut Vec<DirMeta>,
                         big_sizes: &mut Vec<u64>,
                         out_names: &mut Vec<u8>| {
            let s = raw_name(orig_id as usize);
            let name_off = u32::try_from(out_names.len()).expect("tree name arena exceeded 4 GiB");
            out_names.extend_from_slice(s.as_bytes());
            let dir_idx = if is_dir(orig_id as usize) {
                let di = dirs.len() as u32;
                dirs.push(DirMeta { first_child: 0, child_count: 0, files: files[orig_id as usize] });
                di
            } else {
                NO_DIR
            };
            let hidden = if is_hidden(orig_id as usize) { HIDDEN_BIT } else { 0 };
            nodes.push(CompactNode {
                size_or_idx: encode_size(sizes[orig_id as usize], big_sizes),
                parent: parent_new,
                modified: encode_modified(modified[orig_id as usize]),
                name_off,
                dir_and_flags: dir_idx | hidden,
            });
        };

        push_node(root, NO_PARENT, &mut nodes, &mut dirs, &mut big_sizes, &mut out_names);
        bfs.push(root);

        let mut head = 0usize;
        while head < bfs.len() {
            let orig_p = bfs[head];
            let new_p = head as NodeId;
            head += 1;
            let s = starts[orig_p as usize] as usize;
            let c = counts[orig_p as usize] as usize;
            if c == 0 {
                continue;
            }
            let first_child = nodes.len() as NodeId;
            let mut emitted = 0u32;
            for &orig_c in &temp_children[s..s + c] {
                if !visited[orig_c as usize] {
                    continue;
                }
                push_node(orig_c, new_p, &mut nodes, &mut dirs, &mut big_sizes, &mut out_names);
                bfs.push(orig_c);
                emitted += 1;
            }
            let di = (nodes[new_p as usize].dir_and_flags & DIR_MASK) as usize;
            if di != NO_DIR as usize {
                dirs[di].first_child = first_child;
                dirs[di].child_count = emitted;
            }
        }

        drop(temp_children);
        drop(counts);
        drop(starts);
        drop(visited);
        drop(files);
        drop((sizes, modified));

        nodes.shrink_to_fit();
        dirs.shrink_to_fit();
        big_sizes.shrink_to_fit();
        let names = NameArena::from_raw(&out_names);
        drop(out_names);
        (Tree { nodes, dirs, big_sizes, names, root: 0, orphans, virtual_root: false }, bfs)
    }

    /// This tree with `changes` made: what is gone and what was in it left out, new sizes and
    /// files put in, the sizes above them brought up to date. Also tells where the nodes went:
    /// `map[old_id]` is the new id, [`NO_PARENT`] for one that is not there any more. The root
    /// always stays.
    pub fn with(&self, changes: &Changes) -> (Tree, Vec<NodeId>) {
        let Changes { gone, resized, added } = changes;
        let n = self.nodes.len();
        let mut map = vec![NO_PARENT; n];
        let mut flat = FlatEntries::default();
        let mut kept: Vec<NodeId> = Vec::with_capacity(n);
        let raw = self.names.decompress_all();
        for id in 0..n as NodeId {
            let i = id as usize;
            let node = self.node(id);
            // A folder comes before what is in it, so its new place is known by now.
            let parent = if id == self.root { NO_PARENT } else { map.get(node.parent as usize).copied().unwrap_or(NO_PARENT) };
            if id != self.root && (parent == NO_PARENT || gone.contains(&id)) {
                continue;
            }
            map[i] = kept.len() as NodeId;
            kept.push(id);
            let (s, e) = self.name_bounds(id);
            flat.name_offs.push(flat.names.len() as u32);
            flat.names.extend_from_slice(&raw[s..e]);
            let (size, modified) = resized.get(&id).copied().unwrap_or((node.size, node.modified));
            flat.parents.push(parent);
            flat.sizes.push(if node.is_dir { 0 } else { size });
            flat.modified.push(modified);
            flat.flags.push(u8::from(node.is_dir) | (u8::from(node.hidden) << 1));
        }
        flat.name_offs.push(flat.names.len() as u32);
        drop(raw);
        for e in added {
            let parent = map.get(e.parent as usize).copied().unwrap_or(NO_PARENT);
            if parent != NO_PARENT {
                flat.push(&e.name, parent, e.size, e.modified, e.is_dir, e.hidden);
            }
        }
        let (mut tree, order) = Self::build_flat_in_order(flat, 0);
        tree.virtual_root = self.virtual_root;
        tree.orphans = self.orphans;
        map.fill(NO_PARENT);
        for (new, &entry) in order.iter().enumerate() {
            if let Some(&old) = kept.get(entry as usize) {
                map[old as usize] = new as NodeId;
            }
        }
        (tree, map)
    }

    /// The root only holds several scanned places together.
    pub fn is_virtual(&self) -> bool {
        self.virtual_root
    }

    /// One tree holding several scanned trees under a root named `label` (for example several
    /// drives in one view). Paths of the nodes inside stay the real ones.
    pub fn combine(label: &str, trees: Vec<Tree>) -> Tree {
        let non_empty: Vec<Tree> = trees.into_iter().filter(|t| !t.is_empty()).collect();
        let label_clamped = clamp_name(label);
        if non_empty.is_empty() {
            let names = NameArena::from_raw(label_clamped.as_bytes());
            return Tree {
                nodes: vec![CompactNode {
                    size_or_idx: 0,
                    parent: NO_PARENT,
                    modified: 0,
                    name_off: 0,
                    dir_and_flags: 0,
                }],
                dirs: vec![DirMeta { first_child: 0, child_count: 0, files: 0 }],
                big_sizes: Vec::new(),
                names,
                root: 0,
                orphans: 0,
                virtual_root: true,
            };
        }

        // Decompress each subtree's names once so we can lay out root children contiguously
        // right after the virtual root (id 0 -> children 1..=k) with monotonic `name_off`.
        let mut sub_raw: Vec<Vec<u8>> = non_empty.iter().map(|t| t.names.decompress_all()).collect();
        let mut order: Vec<usize> = (0..non_empty.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            let ta = &non_empty[a];
            let tb = &non_empty[b];
            let sa = ta.decode_size(ta.nodes[ta.root as usize].size_or_idx);
            let sb = tb.decode_size(tb.nodes[tb.root as usize].size_or_idx);
            sb.cmp(&sa).then_with(|| {
                let an = raw_name_slice(&ta.nodes, &sub_raw[a], ta.root as usize);
                let bn = raw_name_slice(&tb.nodes, &sub_raw[b], tb.root as usize);
                an.cmp(bn)
            })
        });

        let total_nodes = 1 + non_empty.iter().map(|t| t.nodes.len()).sum::<usize>();
        let total_dirs = 1 + non_empty.iter().map(|t| t.dirs.len()).sum::<usize>();
        let total_names = label_clamped.len() + sub_raw.iter().map(Vec::len).sum::<usize>();

        let mut nodes = Vec::with_capacity(total_nodes);
        let mut dirs = Vec::with_capacity(total_dirs);
        let mut big_sizes = Vec::new();
        let mut out_names = Vec::with_capacity(total_names);

        let k = non_empty.len() as u32;
        out_names.extend_from_slice(label_clamped.as_bytes());
        dirs.push(DirMeta { first_child: 1, child_count: k, files: 0 });
        nodes.push(CompactNode {
            size_or_idx: 0,
            parent: NO_PARENT,
            modified: 0,
            name_off: 0,
            dir_and_flags: 0,
        });

        // Reserve ids 1..=k for the subtree roots.
        let mut total_size = 0u64;
        let mut total_files = 0u32;
        let mut max_modified = 0u32;
        let mut orphans = 0u64;
        let mut sub_dir_bases = vec![0u32; non_empty.len()];
        let mut sub_node_bases = vec![0u32; non_empty.len()];

        for (slot, &ti) in order.iter().enumerate() {
            let t = &non_empty[ti];
            let r = t.root as usize;
            let nr = &t.nodes[r];
            let sz = t.decode_size(nr.size_or_idx);
            let name_off = u32::try_from(out_names.len()).expect("tree name arena exceeded 4 GiB");
            out_names.extend_from_slice(raw_name_slice(&t.nodes, &sub_raw[ti], r));
            let orig_di = (nr.dir_and_flags & DIR_MASK) as usize;
            let new_di = dirs.len() as u32;
            let files = if orig_di != NO_DIR as usize { t.dirs[orig_di].files } else { u32::from(orig_di == NO_DIR as usize) };
            dirs.push(DirMeta { first_child: 0, child_count: 0, files });
            nodes.push(CompactNode {
                size_or_idx: encode_size(sz, &mut big_sizes),
                parent: 0,
                modified: nr.modified,
                name_off,
                dir_and_flags: new_di | (nr.dir_and_flags & HIDDEN_BIT),
            });
            total_size = total_size.saturating_add(sz);
            total_files = total_files.saturating_add(files);
            max_modified = max_modified.max(nr.modified);
            orphans += t.orphans;
            let _ = slot;
        }

        // Now append each subtree's non-root nodes in exact original id order (root is always id 0 in Tree::build_flat).
        for (slot, &ti) in order.iter().enumerate() {
            let t = &non_empty[ti];
            let new_root_id = (slot + 1) as NodeId;
            let node_base = nodes.len() as NodeId;
            let dir_base = dirs.len() as u32;
            sub_node_bases[ti] = node_base;
            sub_dir_bases[ti] = dir_base;

            // Update root's DirMeta to point at its shifted children range.
            let orig_root_di = (t.nodes[t.root as usize].dir_and_flags & DIR_MASK) as usize;
            if orig_root_di != NO_DIR as usize {
                let rd = t.dirs[orig_root_di];
                let new_root_di = (nodes[new_root_id as usize].dir_and_flags & DIR_MASK) as usize;
                if rd.child_count > 0 {
                    // Original children started at `rd.first_child` (typically 1).
                    dirs[new_root_di].first_child = node_base + (rd.first_child - 1);
                    dirs[new_root_di].child_count = rd.child_count;
                }
            }

            // Copy non-root DirMetas (dir 0 was root).
            for d in t.dirs.iter().skip(1) {
                let fc = if d.child_count > 0 { node_base + (d.first_child - 1) } else { 0 };
                dirs.push(DirMeta { first_child: fc, child_count: d.child_count, files: d.files });
            }

            // Copy non-root nodes (node 0 was root).
            let raw_t = std::mem::take(&mut sub_raw[ti]);
            let name_start = if t.nodes.len() > 1 { t.nodes[1].name_off as usize } else { raw_t.len() };
            let name_delta = u32::try_from(out_names.len()).expect("tree name arena exceeded 4 GiB") - name_start as u32;
            out_names.extend_from_slice(&raw_t[name_start..]);

            for n in t.nodes.iter().skip(1) {
                let sz = t.decode_size(n.size_or_idx);
                let parent = if n.parent == t.root {
                    new_root_id
                } else if n.parent != NO_PARENT {
                    node_base + (n.parent - 1)
                } else {
                    NO_PARENT
                };
                let orig_di = n.dir_and_flags & DIR_MASK;
                let new_di = if orig_di == NO_DIR {
                    NO_DIR
                } else {
                    dir_base + (orig_di - 1)
                };
                nodes.push(CompactNode {
                    size_or_idx: encode_size(sz, &mut big_sizes),
                    parent,
                    modified: n.modified,
                    name_off: n.name_off + name_delta,
                    dir_and_flags: new_di | (n.dir_and_flags & HIDDEN_BIT),
                });
            }
        }

        nodes[0].size_or_idx = encode_size(total_size, &mut big_sizes);
        nodes[0].modified = max_modified;
        dirs[0].files = total_files;

        nodes.shrink_to_fit();
        dirs.shrink_to_fit();
        big_sizes.shrink_to_fit();
        let names = NameArena::from_raw(&out_names);
        Tree { nodes, dirs, big_sizes, names, root: 0, orphans, virtual_root: true }
    }

    #[inline]
    fn decode_size(&self, size_or_idx: u32) -> u64 {
        decode_size(size_or_idx, &self.big_sizes)
    }

    #[inline]
    fn name_bounds(&self, id: NodeId) -> (usize, usize) {
        let i = id as usize;
        let start = self.nodes[i].name_off as usize;
        let end = self.nodes.get(i + 1).map_or(self.names.total_len, |n| n.name_off) as usize;
        (start, end)
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Number of folder nodes in this tree.
    #[inline]
    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// Compact folder index (`0..self.dir_count()`) if `id` is a folder, else `None`.
    #[inline]
    pub fn dir_index(&self, id: NodeId) -> Option<usize> {
        let di = self.nodes[id as usize].dir_and_flags & DIR_MASK;
        (di != NO_DIR).then_some(di as usize)
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> Node {
        let c = &self.nodes[id as usize];
        let di = c.dir_and_flags & DIR_MASK;
        let is_dir = di != NO_DIR;
        let files = if is_dir { self.dirs[di as usize].files } else { 1 };
        Node {
            size: self.decode_size(c.size_or_idx),
            modified: i64::from(c.modified),
            parent: c.parent,
            files,
            is_dir,
            hidden: (c.dir_and_flags & HIDDEN_BIT) != 0,
        }
    }

    /// UTF-8 name of node `id` (stack-allocated for names ≤ 64 bytes).
    #[inline]
    pub fn name(&self, id: NodeId) -> NameStr {
        self.with_name(id, NameStr::from_str_slice)
    }

    /// Passes the UTF-8 name of node `id` to `f` without copying from the cached block.
    #[inline]
    pub fn with_name<R>(&self, id: NodeId, f: impl FnOnce(&str) -> R) -> R {
        let (s, e) = self.name_bounds(id);
        self.names.with_slice(s, e, f)
    }

    /// True if `id` is not reachable from the root.
    pub fn is_orphan(&self, id: NodeId) -> bool {
        id != self.root && self.nodes.get(id as usize).is_none_or(|n| n.parent == NO_PARENT)
    }

    /// Contiguous range of child [`NodeId`]s of `id`, largest first.
    #[inline]
    pub fn children(&self, id: NodeId) -> Range<NodeId> {
        let di = self.nodes[id as usize].dir_and_flags & DIR_MASK;
        if di == NO_DIR {
            return 0..0;
        }
        let d = self.dirs[di as usize];
        d.first_child..d.first_child + d.child_count
    }

    /// Children of `id` to show, largest first: all of them, or with `show_hidden` off only
    /// those Windows does not mark hidden.
    pub fn shown_children(&self, id: NodeId, show_hidden: bool) -> impl Iterator<Item = NodeId> + '_ {
        self.children(id).filter(move |&c| show_hidden || (self.nodes[c as usize].dir_and_flags & HIDDEN_BIT) == 0)
    }

    /// Marks `ids` hidden, as if Windows did.
    pub fn hide(&mut self, ids: &[NodeId]) {
        for &id in ids {
            self.nodes[id as usize].dir_and_flags |= HIDDEN_BIT;
        }
    }

    /// The hidden items that are not inside another hidden folder: how many files they hold
    /// and their size.
    pub fn hidden_total(&self) -> (u64, u64) {
        let (mut files, mut bytes) = (0u64, 0u64);
        if self.is_empty() {
            return (0, 0);
        }
        let root = self.node(self.root);
        if root.hidden {
            return (u64::from(root.files), root.size);
        }
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            for c in self.children(id) {
                let n = self.node(c);
                if n.hidden {
                    files += u64::from(n.files);
                    bytes = bytes.saturating_add(n.size);
                } else if n.is_dir {
                    stack.push(c);
                }
            }
        }
        (files, bytes)
    }

    /// Path from the root to `id`, joined with the platform separator.
    pub fn path(&self, id: NodeId) -> String {
        let mut parts: Vec<NameStr> = Vec::new();
        let mut cur = id;
        while cur != NO_PARENT {
            parts.push(self.name(cur));
            cur = self.nodes[cur as usize].parent;
        }
        parts.reverse();
        if self.virtual_root && parts.len() > 1 {
            parts.remove(0);
        }
        let mut out = String::with_capacity(parts.iter().map(|p| p.len() + 1).sum());
        for (i, p) in parts.iter().enumerate() {
            let has_sep = if i == 1 { ends_with_separator(&out) } else { out.ends_with(['/', std::path::MAIN_SEPARATOR]) };
            if i > 0 && !has_sep {
                out.push(std::path::MAIN_SEPARATOR);
            }
            out.push_str(p);
        }
        out
    }

    /// [`Tree::path`] as a [`PathBuf`], ready to open or hand to the file system.
    pub fn path_buf(&self, id: NodeId) -> PathBuf {
        PathBuf::from(self.path(id))
    }

    /// Ancestors of `id`, from its parent up to the root.
    pub fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut cur = self.nodes[id as usize].parent;
        std::iter::from_fn(move || {
            if cur == NO_PARENT {
                return None;
            }
            let out = cur;
            cur = self.nodes[cur as usize].parent;
            Some(out)
        })
    }

    /// Memory held by the compact tree (nodes + dirs + big_sizes + compressed names).
    pub fn approx_bytes(&self) -> usize {
        self.nodes.capacity() * std::mem::size_of::<CompactNode>()
            + self.dirs.capacity() * std::mem::size_of::<DirMeta>()
            + self.big_sizes.capacity() * std::mem::size_of::<u64>()
            + self.names.approx_bytes()
    }

    /// Total bytes per lower-case extension, largest first. Files without one use "(none)".
    pub fn extension_breakdown(&self) -> Vec<(String, u64, u64)> {
        let map = if self.nodes.len() < 16_384 {
            let mut m = ExtMap::with_hasher(FnvBuildHasher);
            self.accumulate_extensions(0, self.nodes.len(), &mut m);
            m
        } else {
            const CHUNK: usize = 16_384;
            let n = self.nodes.len();
            let num_chunks = n.div_ceil(CHUNK);
            (0..num_chunks)
                .into_par_iter()
                .fold(
                    || ExtMap::with_hasher(FnvBuildHasher),
                    |mut acc, ci| {
                        let start = ci * CHUNK;
                        let end = (start + CHUNK).min(n);
                        self.accumulate_extensions(start, end, &mut acc);
                        acc
                    },
                )
                .reduce(
                    || ExtMap::with_hasher(FnvBuildHasher),
                    |mut a, b| {
                        for (k, (s, c)) in b {
                            let e = a.entry(k).or_insert((0, 0));
                            e.0 = e.0.saturating_add(s);
                            e.1 += c;
                        }
                        a
                    },
                )
        };
        let mut v: Vec<_> = map.into_iter().map(|(k, (s, c))| (k, s, c)).collect();
        v.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        v
    }

    fn accumulate_extensions(&self, start: usize, end: usize, map: &mut ExtMap) {
        let mut scratch = String::new();
        let mut stack_buf = [0u8; 16];
        for i in start..end {
            let c = &self.nodes[i];
            if (c.dir_and_flags & DIR_MASK) != NO_DIR {
                continue;
            }
            let size = self.decode_size(c.size_or_idx);
            self.with_name(i as NodeId, |name| {
                let raw = extension_of(name).unwrap_or("(none)");
                if raw.bytes().all(|b| !b.is_ascii_uppercase()) {
                    if let Some(e) = map.get_mut(raw) {
                        e.0 = e.0.saturating_add(size);
                        e.1 += 1;
                        return;
                    }
                    map.insert(raw.to_string(), (size, 1));
                } else if raw.len() <= stack_buf.len() && raw.is_ascii() {
                    for (d, s) in stack_buf.iter_mut().zip(raw.bytes()) {
                        *d = s.to_ascii_lowercase();
                    }
                    let lower = std::str::from_utf8(&stack_buf[..raw.len()]).unwrap_or("(none)");
                    if let Some(e) = map.get_mut(lower) {
                        e.0 = e.0.saturating_add(size);
                        e.1 += 1;
                        return;
                    }
                    map.insert(lower.to_string(), (size, 1));
                } else {
                    scratch.clear();
                    scratch.push_str(raw);
                    scratch.make_ascii_lowercase();
                    if let Some(e) = map.get_mut(scratch.as_str()) {
                        e.0 = e.0.saturating_add(size);
                        e.1 += 1;
                        return;
                    }
                    map.insert(scratch.clone(), (size, 1));
                }
            });
        }
    }
}

#[inline]
fn raw_name_slice<'a>(nodes: &[CompactNode], raw: &'a [u8], i: usize) -> &'a [u8] {
    let s = nodes[i].name_off as usize;
    let e = nodes.get(i + 1).map_or(raw.len(), |n| n.name_off as usize);
    &raw[s..e]
}

type ExtMap = std::collections::HashMap<String, (u64, u64), FnvBuildHasher>;

#[derive(Default, Clone, Copy)]
struct FnvBuildHasher;

impl std::hash::BuildHasher for FnvBuildHasher {
    type Hasher = FnvHasher;
    fn build_hasher(&self) -> FnvHasher {
        FnvHasher(0xcbf2_9ce4_8422_2325)
    }
}

struct FnvHasher(u64);

impl std::hash::Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
}

/// Whether `s` ends with a path separator (`\` or `/`).
pub(crate) fn ends_with_separator(s: &str) -> bool {
    s.ends_with('\\') || s.ends_with('/')
}

/// The extension of a file name without the dot, if it has one.
pub fn extension_of(name: &str) -> Option<&str> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 == name.len() {
        return None;
    }
    Some(&name[dot + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, parent: NodeId, size: u64, is_dir: bool) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified: 0 }
    }

    /// Checks that every folder is the sum of what is in it, and returns the size of the root.
    fn sums_up(t: &Tree, entries: &[RawEntry]) -> u64 {
        // What belongs in the tree: files that reach the root, each added to all folders around it.
        let mut expected = (0u64, 0u64);
        for e in entries.iter().skip(1) {
            let (mut at, mut steps) = (e.parent, 0);
            while at != 0 && at != NO_PARENT && steps <= entries.len() {
                at = entries[at as usize].parent;
                steps += 1;
            }
            if at == 0 && !e.is_dir {
                expected = (expected.0 + e.size, expected.1 + 1);
            }
        }
        for id in (0..t.len() as NodeId).filter(|&id| t.node(id).is_dir && !t.is_orphan(id)) {
            let inside = t.children(id).map(|c| t.node(c)).fold((0, 0), |(size, files), n| {
                (size + n.size, files + if n.is_dir { u64::from(n.files) } else { 1 })
            });
            assert_eq!((t.node(id).size, u64::from(t.node(id).files)), inside, "folder {id}");
        }
        let root = t.node(t.root());
        assert_eq!((root.size, u64::from(root.files)), expected, "the whole tree");
        root.size
    }

    /// A proof by trying everything: all ways to put up to five files and folders into each other,
    /// loops and missing folders included. For more of them it follows step by step: a folder is
    /// added up after all that is in it, so it is right when they are.
    #[test]
    fn every_small_tree_adds_up() {
        let mut trees = 0;
        for n in 1..=5usize {
            for folders in 0..1u32 << n {
                let is_dir = |i: usize| i == 0 || folders >> (i - 1) & 1 == 1;
                // Each lies in the root, in any of the folders, or in one that is missing.
                let places: Vec<NodeId> = (0..=n).filter(|&i| is_dir(i)).map(|i| i as NodeId).chain([NO_PARENT]).collect();
                for mut way in 0..places.len().pow(n as u32) {
                    let mut entries = vec![RawEntry { name: "r".into(), parent: NO_PARENT, size: 0, is_dir: true, hidden: false, modified: 0 }];
                    for i in 1..=n {
                        let parent = places[way % places.len()];
                        way /= places.len();
                        let size = if is_dir(i) { 0 } else { 10u64.pow(i as u32) };
                        entries.push(RawEntry { name: "x".into(), parent, size, is_dir: is_dir(i), hidden: false, modified: 0 });
                    }
                    sums_up(&Tree::build(entries.clone(), 0), &entries);
                    trees += 1;
                }
            }
        }
        assert!(trees > 50_000, "{trees}");
    }

    #[test]
    fn large_trees_add_up_alone_and_together() {
        let mut seed = 3u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below
        };
        for round in 0..300 {
            let mut both = Vec::new();
            let mut total = 0;
            for _ in 0..2 {
                let mut entries = vec![RawEntry { name: "r".into(), parent: NO_PARENT, size: 0, is_dir: true, hidden: false, modified: 0 }];
                let mut folders = vec![0 as NodeId];
                for i in 1..=random(2000) as NodeId {
                    let is_dir = random(6) == 0;
                    let parent = folders[random(folders.len() as u64) as usize];
                    // Also past 4 GB, where sizes are kept in another place.
                    let (digits, shift) = (1 + random(31), random(12));
                    let size = if is_dir { 0 } else { random(1 << digits) << shift };
                    entries.push(RawEntry { name: "x".into(), parent, size, is_dir, hidden: false, modified: 0 });
                    if is_dir {
                        folders.push(i);
                    }
                }
                let t = Tree::build(entries.clone(), 0);
                total += sums_up(&t, &entries);
                both.push(t);
            }
            let t = Tree::combine("both", both);
            assert_eq!(t.node(t.root()).size, total, "round {round}");
        }
    }

    #[test]
    fn taking_entries_out_leaves_the_others_whole() {
        for round in 0..300u32 {
            let n = round % 17;
            let entry = |i: u32| RawEntry {
                name: ["", "a", "ü", "a longer name", "日本"][(i * 7 + round) as usize % 5].into(),
                parent: i / 2,
                size: u64::from(i * round),
                is_dir: false,
                hidden: (i + round).is_multiple_of(3),
                modified: i64::from(i) - 4,
            };
            let gone: Vec<bool> = (0..n).map(|i| (round.wrapping_mul(2_654_435_761) >> (i % 32)) & 1 == 1).collect();
            let mut flat = FlatEntries::with_capacity(0, 0);
            for e in (0..n).map(entry) {
                flat.push(&e.name, e.parent, e.size, e.modified, e.is_dir, e.hidden);
            }
            assert_eq!(flat, FlatEntries::from_entries(&(0..n).map(entry).collect::<Vec<_>>()));
            flat.remove(&gone);
            let left: Vec<_> = (0..n).filter(|&i| !gone[i as usize]).map(entry).collect();
            assert_eq!(flat, FlatEntries::from_entries(&left), "{gone:?}");
        }
    }

    #[test]
    fn rolls_up_and_sorts() {
        let entries = vec![
            e("C:\\", NO_PARENT, 0, true), // 0
            e("small", 0, 0, true),        // 1
            e("big", 0, 0, true),          // 2
            e("a.txt", 1, 10, false),      // 3
            e("b.mp4", 2, 500, false),     // 4
            e("c.jpg", 2, 100, false),     // 5
            e("top.bin", 0, 50, false),    // 6
        ];
        let t = Tree::build(entries, 0);
        assert_eq!(t.node(0).size, 660);
        assert_eq!(t.node(0).files, 4);
        let root_children: Vec<String> = t.children(0).map(|c| t.name(c).to_string()).collect();
        assert_eq!(root_children, ["big", "top.bin", "small"]);
        let big_id = t.children(0).next().unwrap();
        let big_children: Vec<String> = t.children(big_id).map(|c| t.name(c).to_string()).collect();
        assert_eq!(big_children, ["b.mp4", "c.jpg"]);
        let c_id = t.children(big_id).nth(1).unwrap();
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(t.path(c_id), format!("C:\\big{sep}c.jpg"));
        #[cfg(windows)]
        assert_eq!(t.path(c_id), "C:\\big\\c.jpg");
        assert_eq!(t.orphans, 0);
    }

    #[test]
    fn ignores_orphans_and_loops() {
        let entries = vec![
            e("R", NO_PARENT, 0, true),
            e("a.bin", 0, 10, false),
            e("loop1", 3, 0, true),
            e("loop2", 2, 5, true),
            e("ghost", 99, 7, false),
        ];
        let t = Tree::build(entries, 0);
        assert_eq!(t.node(0).size, 10);
        assert_eq!(t.orphans, 3);
    }

    #[test]
    fn extension_breakdown_sums_by_lowercase() {
        let entries = vec![
            e("R", NO_PARENT, 0, true),
            e("a.JPG", 0, 100, false),
            e("b.jpg", 0, 50, false),
            e("README", 0, 20, false),
            e(".hidden", 0, 10, false),
        ];
        let t = Tree::build(entries, 0);
        let b = t.extension_breakdown();
        assert_eq!(b[0], ("jpg".into(), 150, 2));
        assert_eq!(b[1], ("(none)".into(), 30, 2));
    }

    #[test]
    fn combine_groups_several_trees() {
        let a = Tree::build(vec![e("C:\\", NO_PARENT, 0, true), e("x.bin", 0, 100, false)], 0);
        let b = Tree::build(vec![e("D:\\", NO_PARENT, 0, true), e("y.bin", 0, 200, false)], 0);
        let c = Tree::combine("All drives", vec![a, b]);
        assert!(c.virtual_root);
        assert_eq!(c.node(0).size, 300);
        assert_eq!(c.node(0).files, 2);
        let drives: Vec<String> = c.children(0).map(|id| c.name(id).to_string()).collect();
        assert_eq!(drives, ["D:\\", "C:\\"]);
        let d_id = c.children(0).next().unwrap();
        let y_id = c.children(d_id).next().unwrap();
        assert_eq!(c.path(y_id), format!("D:\\{}y.bin", "").replace('/', std::path::MAIN_SEPARATOR_STR));
        assert_eq!(c.dir_count(), 3);
    }

    #[test]
    fn big_sizes_overflow_sentinel_roundtrip() {
        let big = 10u64 * 1024 * 1024 * 1024;
        let t = Tree::build(vec![e("R", NO_PARENT, 0, true), e("iso.iso", 0, big, false)], 0);
        assert_eq!(t.node(0).size, big);
        let iso = t.children(0).next().unwrap();
        assert_eq!(t.node(iso).size, big);
    }

    #[test]
    fn more_big_sizes_than_sixteen_bits_count() {
        const FILES: u32 = 70_000;
        let big = 5u64 << 30;
        let mut entries = vec![e("R", NO_PARENT, 0, true)];
        entries.extend((0..FILES).map(|i| e("f", 0, big + u64::from(i), false)));
        let t = Tree::build(entries, 0);
        let sizes: Vec<u64> = t.children(0).map(|c| t.node(c).size).collect();
        assert!(sizes.iter().copied().eq((0..FILES).rev().map(|i| big + u64::from(i))));
        assert_eq!(t.node(0).size, sizes.iter().sum::<u64>());
    }

    #[test]
    fn name_arena_multi_block_roundtrip() {
        let mut entries = vec![e("R", NO_PARENT, 0, true)];
        let long = "a".repeat(80);
        for i in 0..1000 {
            entries.push(e(&format!("file_{i:04}_{long}.txt"), 0, 1, false));
        }
        let t = Tree::build(entries, 0);
        assert_eq!(t.children(0).len(), 1000);
        for c in t.children(0) {
            let n = t.name(c);
            assert!(n.starts_with("file_") && n.ends_with(".txt"));
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Every size comes back as it was, however many big ones were stored before it.
    #[kani::proof]
    #[kani::unwind(4)]
    fn sizes_come_back() {
        let mut big: Vec<u64> = vec![kani::any(), kani::any()];
        let (a, b): (u64, u64) = (kani::any(), kani::any());
        let (x, y) = (encode_size(a, &mut big), encode_size(b, &mut big));
        assert!(decode_size(x, &big) == a && decode_size(y, &big) == b);
    }

    /// The place of a big size never runs past the number that holds it, for as many big
    /// sizes as a tree can have folders.
    #[kani::proof]
    fn big_size_places_fit() {
        let place: u32 = kani::any();
        kani::assume(place < NO_DIR);
        assert!(BIG_SIZE_SENTINEL.checked_add(place).is_some());
    }

    #[kani::proof]
    fn times_stay_in_order() {
        let (a, b): (i64, i64) = (kani::any(), kani::any());
        kani::assume(a <= b);
        assert!(encode_modified(a) <= encode_modified(b));
        if (0..=i64::from(u32::MAX)).contains(&a) {
            assert!(i64::from(encode_modified(a)) == a);
        }
    }
}
