//! LostByte's own `$MFT` reader: one pass over `$MFT` in large pieces, each read and parsed on
//! its own thread (so reads overlap with parsing and with each other), straight into a
//! [`RecordTable`]. Portable: it reads a volume device (`\\.\C:`, admin), a flat NTFS image, a
//! dump file ([`dump_volume`]) or memory. What counts matches `mft.rs` (ntfs-reader): live base
//! records, one Win32 (else POSIX, else DOS) name per file so hard links count once, the
//! unnamed `$DATA` size, metadata records under the root, extension records merged into their
//! base by base reference.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use super::records::{FileRecord, MAX_RECORD_NUMBER, RecordTable};
use super::{Progress, ScanError};

pub mod format;
mod parse;
pub mod read;
pub mod synth;

pub use read::{DumpHeader, Source};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    /// Bytes per piece; each piece is read and parsed by one thread.
    pub piece_bytes: usize,
    /// Threads of a dedicated pool for the scan; 0 uses rayon's global pool.
    pub threads: usize,
    /// Skip 64 KiB blocks of records that `$MFT`'s `$BITMAP` marks all free.
    pub bitmap: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions { piece_bytes: 4 << 20, threads: 0, bitmap: true }
    }
}

/// Records are skipped through the bitmap only in whole blocks of this many bytes.
const BITMAP_BLOCK: usize = 64 << 10;

impl ParseOptions {
    /// The defaults, changed by `LOSTBYTE_MFT_PIECE_KIB`, `LOSTBYTE_MFT_THREADS` and
    /// `LOSTBYTE_MFT_BITMAP` (`on`/`1` or `off`/`0`).
    pub fn from_env() -> Self {
        Self::from_vars(|k| std::env::var(k).ok())
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut o = ParseOptions::default();
        let num = |k: &str| get(k).and_then(|v| v.trim().parse::<usize>().ok());
        if let Some(k) = num("LOSTBYTE_MFT_PIECE_KIB").filter(|&k| k > 0) {
            o.piece_bytes = k << 10;
        }
        if let Some(n) = num("LOSTBYTE_MFT_THREADS") {
            o.threads = n;
        }
        if let Some(b) = get("LOSTBYTE_MFT_BITMAP").and_then(|v| parse_switch(&v)) {
            o.bitmap = b;
        }
        o
    }
}

static OVERRIDE: Mutex<Option<ParseOptions>> = Mutex::new(None);

/// Options for live scans from now on (`None`: back to [`ParseOptions::from_env`]).
pub fn set_scan_options(opts: Option<ParseOptions>) {
    *OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = opts;
}

/// What live scans use: [`set_scan_options`], else [`ParseOptions::from_env`].
pub fn scan_options() -> ParseOptions {
    OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_else(ParseOptions::from_env)
}

/// `on`/`1`/`true` or `off`/`0`/`false`.
pub fn parse_switch(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParseStats {
    pub records: u64,
    /// Records that became table entries (the root not included).
    pub files: u64,
    /// In-use records whose update sequence did not check out.
    pub corrupt: u64,
    /// Extension records seen.
    pub extensions: u64,
    /// `$MFT` bytes read (less than its size when the bitmap let free blocks be skipped).
    pub bytes_read: u64,
    pub pieces: u64,
    pub read_and_parse: Duration,
    pub merge: Duration,
}

/// One piece: `count` records from record `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Req {
    first: u64,
    count: usize,
}

/// Cuts `count` records into pieces of at most `piece_records`, leaving out blocks of
/// `block_records` records that `bitmap` marks all free.
fn plan(count: u64, piece_records: usize, block_records: usize, bitmap: Option<&[u8]>) -> Vec<Req> {
    let used = |first: u64, n: u64| -> bool {
        let Some(bm) = bitmap else { return true };
        (first..first + n).any(|r| bm.get((r / 8) as usize).is_none_or(|b| b & (1 << (r % 8)) != 0))
    };
    let (piece, block) = (piece_records.max(1) as u64, block_records.max(1) as u64);
    let mut out = Vec::new();
    let push_run = |start: u64, end: u64, out: &mut Vec<Req>| {
        let mut f = start;
        while f < end {
            let n = piece.min(end - f);
            out.push(Req { first: f, count: n as usize });
            f += n;
        }
    };
    if bitmap.is_none() {
        push_run(0, count, &mut out);
        return out;
    }
    let mut run_start = None;
    let mut b = 0;
    while b < count {
        let n = block.min(count - b);
        if used(b, n) {
            run_start.get_or_insert(b);
        } else if let Some(s) = run_start.take() {
            push_run(s, b, &mut out);
        }
        b += n;
    }
    if let Some(s) = run_start {
        push_run(s, count, &mut out);
    }
    out
}

/// Parses `mft_bytes` bytes of `$MFT` from `src` into a table whose root is called `root_name`.
/// Each piece is read (rounded up to whole 4 KiB, so unbuffered reads need no bounce copy) and
/// parsed by one rayon task; `bitmap` (`$MFT`'s `$BITMAP`) lets wholly free blocks be skipped.
pub fn parse_mft<S: Source + ?Sized>(
    src: &S,
    record_size: u32,
    mft_bytes: u64,
    bitmap: Option<&[u8]>,
    root_name: &str,
    progress: &Progress,
    opts: &ParseOptions,
) -> Result<(RecordTable, ParseStats), ScanError> {
    let start = Instant::now();
    if !format::valid_record_size(record_size) {
        return Err(ScanError::Mft(format!("bad file record size {record_size}")));
    }
    let rs = record_size as usize;
    let count = mft_bytes / record_size as u64;
    if count > MAX_RECORD_NUMBER {
        return Err(ScanError::Mft(format!("$MFT has too many records ({count})")));
    }
    let piece_records = (opts.piece_bytes / rs).max(1);
    let reqs = plan(count, piece_records, (BITMAP_BLOCK / rs).max(1), bitmap.filter(|_| opts.bitmap));
    let readable = src.readable_len();
    let mut slots: Vec<Option<FileRecord>> = Vec::new();
    slots.resize_with(count as usize, || None);

    let mut rest: &mut [Option<FileRecord>] = &mut slots;
    let mut taken = 0u64;
    let slices: Vec<&mut [Option<FileRecord>]> = reqs
        .iter()
        .map(|r| {
            let (_, tail) = std::mem::take(&mut rest).split_at_mut((r.first - taken) as usize);
            let (mine, tail) = tail.split_at_mut(r.count);
            rest = tail;
            taken = r.first + r.count as u64;
            mine
        })
        .collect();

    let buffers: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
    let run = || {
        slices
            .into_par_iter()
            .zip(reqs.par_iter())
            .map(|(chunk, r)| {
                if progress.cancel.load(Ordering::Relaxed) {
                    return Err(ScanError::Cancelled);
                }
                let off = r.first * rs as u64;
                let exact = r.count * rs;
                let len = (exact.next_multiple_of(read::ALIGN) as u64).min(readable.saturating_sub(off)).max(exact as u64);
                let mut storage = buffers.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default();
                let buf = read::aligned(&mut storage, len as usize);
                let read = src.read_at(off, buf);
                let out = read.map(|()| parse::parse_piece(r.first, &mut buf[..exact], rs, chunk));
                buffers.lock().unwrap_or_else(|e| e.into_inner()).push(storage);
                let out = out.map_err(|e| ScanError::Mft(format!("reading $MFT at record {}: {e}", r.first)))?;
                progress.found.fetch_add(out.live, Ordering::Relaxed);
                Ok(out)
            })
            .collect::<Result<Vec<parse::PieceOut>, ScanError>>()
    };
    let outs = if opts.threads > 0 {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(opts.threads)
            .build()
            .map_err(|e| ScanError::Mft(format!("cannot start {} threads: {e}", opts.threads)))?;
        pool.install(run)
    } else {
        run()
    }?;
    drop(buffers);
    let read_and_parse = start.elapsed();

    let merge_start = Instant::now();
    let mut stats = ParseStats { records: count, read_and_parse, pieces: reqs.len() as u64, ..ParseStats::default() };
    stats.bytes_read = reqs.iter().map(|r| r.count as u64 * rs as u64).sum();
    let mut partials = Vec::new();
    let mut fragments = Vec::new();
    for o in outs {
        stats.files += o.live;
        stats.corrupt += o.corrupt;
        stats.extensions += o.fragments.len() as u64;
        partials.extend(o.partials);
        fragments.extend(o.fragments);
    }
    stats.files += parse::merge(&mut slots, partials, fragments);
    let table = RecordTable::from_slots(slots, format::ROOT_RECORD, root_name);
    stats.merge = merge_start.elapsed();
    Ok((table, stats))
}

/// Reads the whole `$MFT` of the volume or flat NTFS image at `device`.
pub fn scan_volume(
    device: &Path,
    root_name: &str,
    progress: &Progress,
    opts: &ParseOptions,
) -> Result<(RecordTable, ParseStats), ScanError> {
    let v = read::open_volume(device).map_err(ScanError::Mft)?;
    parse_mft(&v.source, v.boot.record_size, v.data_size, v.bitmap.as_deref(), root_name, progress, opts)
}

/// Parses a dump file written by [`dump_volume`].
pub fn parse_dump(
    file: &Path,
    root_name: &str,
    progress: &Progress,
    opts: &ParseOptions,
) -> Result<(RecordTable, ParseStats, DumpHeader), ScanError> {
    let io_err = |e: io::Error| ScanError::Io(file.display().to_string(), e);
    let pool = read::HandlePool::open(file).map_err(io_err)?;
    let mut head = vec![0u8; read::DUMP_HEADER_LEN];
    pool.with(|f| read::pread(f, 0, &mut head)).map_err(io_err)?;
    let header = DumpHeader::decode(&head).map_err(ScanError::Mft)?;
    let len = std::fs::metadata(file).map_err(io_err)?.len();
    if header.mft_bytes > len.saturating_sub(read::DUMP_HEADER_LEN as u64) {
        return Err(ScanError::Mft("the dump is shorter than its header says".into()));
    }
    let src = read::DumpSource { pool, len: header.mft_bytes };
    let (table, stats) = parse_mft(&src, header.record_size, header.mft_bytes, None, root_name, progress, opts)?;
    Ok((table, stats, header))
}

/// Copies the raw `$MFT` of `device` (like `\\.\C:`, admin) into `out` behind a [`DumpHeader`].
pub fn dump_volume(device: &Path, out: &Path) -> Result<DumpHeader, String> {
    let v = read::open_volume(device)?;
    let header = DumpHeader {
        record_size: v.boot.record_size,
        cluster_size: v.boot.cluster_size,
        volume_serial: v.boot.serial,
        mft_bytes: v.data_size,
    };
    let mut f = std::fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    f.write_all(&header.encode()).map_err(|e| e.to_string())?;
    let mut storage = Vec::new();
    let mut off = 0u64;
    const STEP: u64 = 16 << 20;
    while off < v.data_size {
        let n = STEP.min(v.data_size - off) as usize;
        let buf = read::aligned(&mut storage, n);
        v.source.read_at(off, buf).map_err(|e| format!("reading $MFT at byte {off}: {e}"))?;
        f.write_all(buf).map_err(|e| e.to_string())?;
        off += n as u64;
    }
    f.flush().map_err(|e| e.to_string())?;
    Ok(header)
}

/// Writes a dump of a synthetic `$MFT` with `records` records (see [`synth::write_synthetic_mft`]).
pub fn write_synthetic_dump(out: &Path, records: u64, seed: u64) -> io::Result<synth::SynthTotals> {
    let mut w = io::BufWriter::with_capacity(8 << 20, std::fs::File::create(out)?);
    let header = DumpHeader { record_size: 1024, cluster_size: 4096, volume_serial: seed, mft_bytes: records * 1024 };
    w.write_all(&header.encode())?;
    let totals = synth::write_synthetic_mft(&mut w, records, seed)?;
    w.flush()?;
    Ok(totals)
}

#[cfg(test)]
mod tests;
