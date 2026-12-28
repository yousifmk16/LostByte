//! Saving labels next to the scan cache, so the cached tree shown at startup has its labels at
//! once without reading the registry again. A saved set is used only for the very same tree
//! (a fingerprint over every name and parent) and while the installed-program lists have not
//! changed since (their newest write time).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use super::{Context, Labels, Owner, OwnerKind, Runtime, label_tree};
use crate::tree::Tree;

const MAGIC: [u8; 8] = *b"LSTBLABL";
const VERSION: u32 = 3;

fn checksum(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn rules_hash() -> u64 {
    checksum(super::rules::BUILT_IN.as_bytes())
}

/// A hash of the tree's shape and names: equal for the same scan, different after any change.
pub fn fingerprint(tree: &Tree) -> u64 {
    const CHUNK: usize = 1 << 14;
    let n = tree.len();
    let parts: Vec<u64> = (0..n.div_ceil(CHUNK))
        .into_par_iter()
        .map(|c| {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ c as u64;
            let mut eat = |b: u8| {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            };
            for id in c * CHUNK..((c + 1) * CHUNK).min(n) {
                let node = tree.node(id as u32);
                tree.with_name(id as u32, |name| {
                    for &b in name.as_bytes() {
                        eat(b);
                    }
                });
                for b in node.parent.to_le_bytes() {
                    eat(b);
                }
                eat(u8::from(node.is_dir));
            }
            h
        })
        .collect();
    parts.iter().fold(n as u64, |acc, &p| acc.rotate_left(7) ^ p.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn kind_code(k: OwnerKind) -> u8 {
    match k {
        OwnerKind::Program => 0,
        OwnerKind::Game => 1,
        OwnerKind::Runtime(Runtime::Python) => 2,
        OwnerKind::Runtime(Runtime::Java) => 3,
        OwnerKind::Runtime(Runtime::Node) => 4,
        OwnerKind::Runtime(Runtime::DotNet) => 5,
    }
}

fn kind_of(c: u8) -> Option<OwnerKind> {
    Some(match c {
        0 => OwnerKind::Program,
        1 => OwnerKind::Game,
        2 => OwnerKind::Runtime(Runtime::Python),
        3 => OwnerKind::Runtime(Runtime::Java),
        4 => OwnerKind::Runtime(Runtime::Node),
        5 => OwnerKind::Runtime(Runtime::DotNet),
        _ => return None,
    })
}

pub fn encode(labels: &Labels, fingerprint: u64, stamp: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(labels.raw().len() + 4096);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&fingerprint.to_le_bytes());
    out.extend_from_slice(&stamp.to_le_bytes());
    out.extend_from_slice(&(labels.raw().len() as u64).to_le_bytes());
    out.extend_from_slice(labels.raw());
    let mut fl: Vec<(u32, u8)> = labels.file_labels().iter().map(|(&id, &v)| (id, v)).collect();
    fl.sort_unstable();
    out.extend_from_slice(&(fl.len() as u32).to_le_bytes());
    for (id, v) in fl {
        out.extend_from_slice(&id.to_le_bytes());
        out.push(v);
    }
    let mut anchors: Vec<(u32, u32)> = labels.anchors().iter().map(|(&a, &o)| (a, o)).collect();
    anchors.sort_unstable();
    out.extend_from_slice(&(anchors.len() as u32).to_le_bytes());
    for (a, o) in anchors {
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&o.to_le_bytes());
    }
    out.extend_from_slice(&(labels.owners.len() as u32).to_le_bytes());
    for o in &labels.owners {
        out.push(kind_code(o.kind));
        put_str(&mut out, &o.name);
        put_str(&mut out, &o.publisher);
        put_str(&mut out, o.uninstall.as_deref().unwrap_or(""));
        put_str(&mut out, &o.source);
    }
    let sum = checksum(&out);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
}

/// (labels, fingerprint, stamp). `None` for a damaged or foreign file; every index is checked.
pub fn decode(bytes: &[u8]) -> Option<(Labels, u64, u64)> {
    if bytes.len() < 8 {
        return None;
    }
    let (body, tail) = bytes.split_at(bytes.len() - 8);
    let expected = u64::from_le_bytes(tail.try_into().ok()?);
    if checksum(body) != expected {
        return None;
    }
    let mut r = Reader(body);
    if r.take(8)? != MAGIC || r.u32()? != VERSION {
        return None;
    }
    let fp = r.u64()?;
    let stamp = r.u64()?;
    let n = usize::try_from(r.u64()?).ok()?;
    let raw = r.take(n)?.to_vec();
    if raw.iter().any(|&b| b > 5) {
        return None;
    }
    let nf = r.u32()? as usize;
    if r.0.len() < nf.saturating_mul(5) {
        return None;
    }
    let mut file_labels = HashMap::with_capacity(nf);
    for _ in 0..nf {
        let id = r.u32()?;
        let v = r.take(1)?[0];
        if v > 5 {
            return None;
        }
        file_labels.insert(id, v);
    }
    let na = r.u32()? as usize;
    if na > n || r.0.len() < na.saturating_mul(8) {
        return None;
    }
    let mut pairs = Vec::with_capacity(na);
    for _ in 0..na {
        pairs.push((r.u32()?, r.u32()?));
    }
    let no = r.u32()? as usize;
    if no > 1 << 20 {
        return None;
    }
    let mut owners = Vec::with_capacity(no.min(4096));
    for _ in 0..no {
        let kind = kind_of(r.take(1)?[0])?;
        let name = r.string()?;
        let publisher = r.string()?;
        let un = r.string()?;
        let source = r.string()?;
        owners.push(Owner { name, kind, publisher, uninstall: (!un.is_empty()).then_some(un), source });
    }
    if !r.0.is_empty() {
        return None;
    }
    let mut anchors = HashMap::with_capacity(na);
    for (a, o) in pairs {
        if o as usize >= owners.len() {
            return None;
        }
        anchors.insert(a, o);
    }
    Some((Labels::from_parts(raw, file_labels, anchors, owners), fp, stamp))
}

/// Where the labels of `scanned` live in the cache folder `dir`.
pub fn path_in(dir: &Path, scanned: &Path) -> PathBuf {
    let mut p = crate::cache::VolumeCache::path_in(dir, scanned).into_os_string();
    p.push(".labels");
    PathBuf::from(p)
}

pub fn save(dir: &Path, scanned: &Path, labels: &Labels, tree: &Tree, stamp: u64) -> io::Result<()> {
    write(dir, scanned, &encode(labels, fingerprint(tree), stamp ^ rules_hash()))
}

fn write(dir: &Path, scanned: &Path, bytes: &[u8]) -> io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    fs::create_dir_all(dir)?;
    let target = path_in(dir, scanned);
    let mut tmp = target.clone().into_os_string();
    tmp.push(format!(".tmp{}-{seq}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &target).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// The saved labels of `scanned`, if they were made for exactly `tree` and the program lists
/// have not changed since (`stamp`).
pub fn load(dir: &Path, scanned: &Path, tree: &Tree, stamp: u64) -> Option<Labels> {
    let bytes = fs::read(path_in(dir, scanned)).ok()?;
    let (labels, fp, saved_stamp) = decode(&bytes)?;
    (saved_stamp == (stamp ^ rules_hash()) && labels.fits(tree) && fp == fingerprint(tree)).then_some(labels)
}

/// How [`label_with_cache`] got its labels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LabelTiming {
    pub from_cache: bool,
    pub ms: f64,
}

/// Labels `tree` (the scan of `scanned`): the saved set when it still fits, else a fresh pass
/// over this PC's rules and installed programs, which is then saved in the background (see
/// [`crate::scan::flush_cache_saves`]). Saving errors are ignored (the next run simply labels again).
pub fn label_with_cache(tree: &Tree, scanned: &Path, dir: &Path) -> (Labels, LabelTiming) {
    let t = Instant::now();
    let stamp = super::installed::installed_stamp();
    if let Some(l) = load(dir, scanned, tree, stamp) {
        return (l, LabelTiming { from_cache: true, ms: t.elapsed().as_secs_f64() * 1000.0 });
    }
    let (labels, print) = rayon::join(|| label_tree(tree, &Context::this_pc()), || fingerprint(tree));
    let bytes = encode(&labels, print, stamp ^ rules_hash());
    let (dir, scanned) = (dir.to_path_buf(), scanned.to_path_buf());
    crate::scan::spawn_cache_save(move || {
        let _ = write(&dir, &scanned, &bytes);
    });
    (labels, LabelTiming { from_cache: false, ms: t.elapsed().as_secs_f64() * 1000.0 })
}
