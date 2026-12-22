//! Where `$MFT` bytes come from: a live volume (or flat NTFS image) through `$MFT`'s data runs,
//! a dump file made by [`super::dump_volume`], or memory. All are read with positioned reads
//! that can run on many threads at once (one handle per thread, so they do not serialise).

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use super::format::*;

/// Byte alignment of buffers, offsets and lengths for unbuffered volume reads.
pub const ALIGN: usize = 4096;

/// Logical `$MFT` bytes, readable at any offset from several threads.
pub trait Source: Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Bytes readable from offset 0 (at least the `$MFT` size; for a volume, the allocation).
    fn readable_len(&self) -> u64;
}

impl Source for [u8] {
    fn readable_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| eof())?;
        let src = self.get(start..start.checked_add(buf.len()).ok_or_else(eof)?).ok_or_else(eof)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the $MFT")
}

/// Reads exactly `buf.len()` bytes at `offset`.
pub fn pread(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        if n == 0 {
            return Err(eof());
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// A buffer of `len` bytes whose start is [`ALIGN`]-aligned, inside `storage`.
pub fn aligned(storage: &mut Vec<u8>, len: usize) -> &mut [u8] {
    if storage.len() < len + ALIGN {
        storage.resize(len + ALIGN, 0);
    }
    let off = storage.as_ptr().align_offset(ALIGN);
    &mut storage[off..off + len]
}

/// Open handles to one path, handed out one per concurrent reader.
pub struct HandlePool {
    path: std::path::PathBuf,
    unbuffered: bool,
    free: Mutex<Vec<File>>,
}

impl HandlePool {
    pub fn open(path: &Path) -> io::Result<HandlePool> {
        let unbuffered = path.to_str().is_some_and(|s| s.starts_with(r"\\.\") || s.starts_with("//./"));
        let pool = HandlePool { path: path.to_owned(), unbuffered, free: Mutex::new(Vec::new()) };
        let first = pool.open_one()?;
        pool.free.lock().unwrap_or_else(|e| e.into_inner()).push(first);
        Ok(pool)
    }

    fn open_one(&self) -> io::Result<File> {
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        #[cfg(windows)]
        if self.unbuffered {
            use std::os::windows::fs::OpenOptionsExt;
            o.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING);
        }
        o.open(&self.path)
    }

    pub fn with<R>(&self, f: impl FnOnce(&File) -> io::Result<R>) -> io::Result<R> {
        let taken = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let file = match taken {
            Some(f) => f,
            None => self.open_one()?,
        };
        let r = f(&file);
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(file);
        r
    }

    /// Reads `buf.len()` bytes at `offset`, through an aligned bounce buffer when the request
    /// is not aligned and the handle is unbuffered.
    pub fn read_phys(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let a = ALIGN as u64;
        let is_aligned = offset.is_multiple_of(a) && buf.len().is_multiple_of(ALIGN) && (buf.as_ptr() as usize).is_multiple_of(ALIGN);
        if !self.unbuffered || is_aligned {
            return self.with(|f| pread(f, offset, buf));
        }
        let start = offset - offset % a;
        let end = (offset + buf.len() as u64).next_multiple_of(a);
        let mut storage = Vec::new();
        let tmp = aligned(&mut storage, (end - start) as usize);
        self.with(|f| pread(f, start, tmp))?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&tmp[skip..skip + buf.len()]);
        Ok(())
    }
}

/// A byte range of the `$MFT` stream and where it lies on the volume (`None`: sparse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteExtent {
    pub logical: u64,
    pub physical: Option<u64>,
    pub len: u64,
}

/// `$MFT` read from a volume or flat image through its data runs.
pub struct VolumeSource {
    pub pool: HandlePool,
    pub extents: Vec<ByteExtent>,
}

impl Source for VolumeSource {
    fn readable_len(&self) -> u64 {
        self.extents.last().map_or(0, |e| e.logical + e.len)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset.checked_add(buf.len() as u64).ok_or_else(eof)?;
        let mut pos = offset;
        let first = self.extents.partition_point(|e| e.logical + e.len <= offset);
        for e in &self.extents[first..] {
            if pos >= end {
                break;
            }
            if e.logical > pos {
                return Err(eof());
            }
            let take = (e.logical + e.len).min(end) - pos;
            let dst = &mut buf[(pos - offset) as usize..(pos - offset + take) as usize];
            match e.physical {
                Some(p) => self.pool.read_phys(p + (pos - e.logical), dst)?,
                None => dst.fill(0),
            }
            pos += take;
        }
        if pos < end { Err(eof()) } else { Ok(()) }
    }
}

/// A dump file: `$MFT` bytes after a [`DUMP_HEADER_LEN`]-byte header.
pub struct DumpSource {
    pub pool: HandlePool,
    pub len: u64,
}

impl Source for DumpSource {
    fn readable_len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset.checked_add(buf.len() as u64).is_none_or(|e| e > self.len) {
            return Err(eof());
        }
        self.pool.with(|f| pread(f, DUMP_HEADER_LEN as u64 + offset, buf))
    }
}

pub const DUMP_MAGIC: &[u8; 8] = b"LBMFTDMP";
pub const DUMP_HEADER_LEN: usize = 4096;

/// The header of a dump file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpHeader {
    pub record_size: u32,
    pub cluster_size: u32,
    pub volume_serial: u64,
    pub mft_bytes: u64,
}

impl DumpHeader {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; DUMP_HEADER_LEN];
        b[0..8].copy_from_slice(DUMP_MAGIC);
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[12..16].copy_from_slice(&self.record_size.to_le_bytes());
        b[16..20].copy_from_slice(&self.cluster_size.to_le_bytes());
        b[24..32].copy_from_slice(&self.volume_serial.to_le_bytes());
        b[32..40].copy_from_slice(&self.mft_bytes.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<DumpHeader, String> {
        if b.get(0..8) != Some(DUMP_MAGIC) || u32_at(b, 8) != Some(1) {
            return Err("not a LostByte $MFT dump (version 1)".into());
        }
        let h = DumpHeader {
            record_size: u32_at(b, 12).unwrap_or(0),
            cluster_size: u32_at(b, 16).unwrap_or(0),
            volume_serial: u64_at(b, 24).unwrap_or(0),
            mft_bytes: u64_at(b, 32).unwrap_or(0),
        };
        if !valid_record_size(h.record_size) {
            return Err(format!("dump has a bad record size {}", h.record_size));
        }
        Ok(h)
    }
}

/// `$MFT`'s location on a volume, read from the boot sector and record 0.
pub struct VolumeMft {
    pub boot: BootSector,
    pub source: VolumeSource,
    /// Logical size of `$MFT` (its unnamed `$DATA`).
    pub data_size: u64,
    /// `$MFT`'s `$BITMAP` (one bit per record, set when in use), when it could be read.
    pub bitmap: Option<Vec<u8>>,
}

/// Opens the volume or image at `path` and finds `$MFT`'s data runs, following its
/// `$ATTRIBUTE_LIST` into extension records when `$MFT` is that fragmented.
pub fn open_volume(path: &Path) -> Result<VolumeMft, String> {
    let ctx = |what: &'static str| move |e: io::Error| format!("{what}: {e}");
    let pool = HandlePool::open(path).map_err(ctx("cannot open the volume"))?;
    let mut storage = Vec::new();
    let boot_buf = aligned(&mut storage, ALIGN);
    pool.read_phys(0, boot_buf).map_err(ctx("cannot read the boot sector"))?;
    let boot = BootSector::parse(boot_buf)?;
    let cs = u64::from(boot.cluster_size);
    let rs = boot.record_size as usize;

    let mut rec0 = vec![0u8; rs];
    let mft_offset = boot.mft_lcn.checked_mul(cs).ok_or("bad $MFT location")?;
    pool.read_phys(mft_offset, &mut rec0).map_err(ctx("cannot read $MFT record 0"))?;
    if !apply_fixups(&mut rec0) {
        return Err("$MFT record 0 is damaged (update sequence)".into());
    }
    let h = record_header(&rec0).ok_or("$MFT record 0 has no FILE signature")?;

    let mut runs: Vec<Extent> = Vec::new();
    let mut data_size = None;
    let mut list: Option<Vec<u8>> = None;
    let mut bitmap_attr: Option<Vec<u8>> = None;
    for a in attributes(&rec0, &h) {
        match a.kind {
            ATTR_DATA if a.is_unnamed() => collect_runs(&a, &mut runs, &mut data_size)?,
            ATTR_BITMAP if a.is_unnamed() => bitmap_attr = Some(a.raw.to_vec()),
            ATTR_ATTRIBUTE_LIST => {
                list = Some(match a.value() {
                    Some(v) => v.to_vec(),
                    None => read_non_resident(&pool, &a, cs)?,
                })
            }
            _ => {}
        }
    }

    let mut source = VolumeSource { pool, extents: byte_extents(&runs, cs)? };
    if let Some(list) = list {
        let mut off = 0usize;
        while let (Some(kind), Some(len)) = (u32_at(&list, off), u16_at(&list, off + 4)) {
            let len = len as usize;
            if len < 26 {
                break;
            }
            let unnamed = list.get(off + 6) == Some(&0);
            let number = u64_at(&list, off + 16).unwrap_or(0) & crate::scan::records::RECORD_NUMBER_MASK;
            if kind == ATTR_BITMAP && unnamed && number != 0 && bitmap_attr.is_none() {
                let mut rec = vec![0u8; rs];
                if source.read_at(number.saturating_mul(rs as u64), &mut rec).is_ok()
                    && apply_fixups(&mut rec)
                    && let Some(eh) = record_header(&rec)
                {
                    bitmap_attr = attributes(&rec, &eh).find(|a| a.kind == ATTR_BITMAP && a.is_unnamed()).map(|a| a.raw.to_vec());
                }
            }
            if kind == ATTR_DATA && unnamed && number != 0 {
                let mut rec = vec![0u8; rs];
                let at = number.checked_mul(rs as u64).ok_or("bad extension record number")?;
                source.read_at(at, &mut rec).map_err(ctx("cannot read a $MFT extension record"))?;
                if !apply_fixups(&mut rec) {
                    return Err("$MFT extension record is damaged (update sequence)".into());
                }
                let eh = record_header(&rec).ok_or("$MFT extension record has no FILE signature")?;
                for a in attributes(&rec, &eh).filter(|a| a.kind == ATTR_DATA && a.is_unnamed()) {
                    collect_runs(&a, &mut runs, &mut data_size)?;
                }
                runs.sort_by_key(|e| e.vcn);
                runs.dedup_by_key(|e| e.vcn);
                source.extents = byte_extents(&runs, cs)?;
            }
            off += len;
        }
    }
    let data_size = data_size.ok_or("$MFT has no data size")?;
    let bitmap = bitmap_attr.and_then(|raw| {
        let a = Attr { kind: ATTR_BITMAP, raw: &raw };
        match a.value() {
            Some(v) => Some(v.to_vec()),
            None => read_non_resident(&source.pool, &a, cs).ok(),
        }
    });
    Ok(VolumeMft { boot, source, data_size, bitmap })
}

fn collect_runs(a: &Attr<'_>, runs: &mut Vec<Extent>, data_size: &mut Option<u64>) -> Result<(), String> {
    let (vcn, size) = a.non_resident_sizes().ok_or("$MFT data is not non-resident")?;
    if vcn == 0 {
        *data_size = Some(size);
    }
    let mp = a.mapping_pairs().ok_or("$MFT data has no runs")?;
    runs.extend(decode_runs(mp, vcn).ok_or("$MFT has malformed data runs")?);
    Ok(())
}

fn read_non_resident(pool: &HandlePool, a: &Attr<'_>, cs: u64) -> Result<Vec<u8>, String> {
    let (_, size) = a.non_resident_sizes().ok_or("bad $MFT attribute")?;
    if size > 64 << 20 {
        return Err("$MFT attribute is too big".into());
    }
    let runs = decode_runs(a.mapping_pairs().ok_or("bad $MFT attribute")?, 0).ok_or("bad $MFT attribute runs")?;
    let src = VolumeSource { pool: HandlePool::open(&pool.path).map_err(|e| e.to_string())?, extents: byte_extents(&runs, cs)? };
    let mut v = vec![0u8; size as usize];
    src.read_at(0, &mut v).map_err(|e| format!("cannot read a $MFT attribute: {e}"))?;
    Ok(v)
}

fn byte_extents(runs: &[Extent], cs: u64) -> Result<Vec<ByteExtent>, String> {
    let bad = || "$MFT data runs out of range".to_string();
    runs.iter()
        .map(|r| {
            let logical = r.vcn.checked_mul(cs).ok_or_else(bad)?;
            let physical = r.lcn.map(|l| l.checked_mul(cs).ok_or_else(bad)).transpose()?;
            let len = r.len.checked_mul(cs).ok_or_else(bad)?;
            logical.checked_add(len).ok_or_else(bad)?;
            if let Some(p) = physical {
                p.checked_add(len).ok_or_else(bad)?;
            }
            Ok(ByteExtent { logical, physical, len })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_source_reads_across_extents_and_sparse() {
        let dir = std::env::temp_dir().join(format!("lostbyte-vsrc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img");
        let data: Vec<u8> = (0..64u32).map(|i| i as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let src = VolumeSource {
            pool: HandlePool::open(&path).unwrap(),
            extents: vec![
                ByteExtent { logical: 0, physical: Some(40), len: 8 },
                ByteExtent { logical: 8, physical: None, len: 4 },
                ByteExtent { logical: 12, physical: Some(0), len: 8 },
            ],
        };
        let mut b = [0u8; 14];
        src.read_at(4, &mut b).unwrap();
        assert_eq!(b, [44, 45, 46, 47, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5]);
        assert!(src.read_at(18, &mut [0u8; 4]).is_err());
        assert!(src.read_at(u64::MAX - 1, &mut [0u8; 4]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dump_header_round_trips_and_rejects() {
        let h = DumpHeader { record_size: 1024, cluster_size: 4096, volume_serial: 77, mft_bytes: 1 << 30 };
        assert_eq!(DumpHeader::decode(&h.encode()), Ok(h));
        assert!(DumpHeader::decode(b"garbage").is_err());
        let mut bad = h.encode();
        bad[12] = 3;
        assert!(DumpHeader::decode(&bad).is_err());
    }

    #[test]
    fn byte_extents_rejects_overflow() {
        assert!(byte_extents(&[Extent { vcn: u64::MAX, lcn: Some(1), len: 1 }], 4096).is_err());
        assert!(byte_extents(&[Extent { vcn: 0, lcn: Some(u64::MAX), len: 1 }], 4096).is_err());
        assert!(byte_extents(&[Extent { vcn: 0, lcn: Some(1), len: u64::MAX }], 4096).is_err());
    }
}
