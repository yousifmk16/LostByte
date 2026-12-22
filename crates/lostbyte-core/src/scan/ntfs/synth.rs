//! Builds NTFS file records and whole synthetic `$MFT`s, for tests and parse benchmarks.

use std::io::{self, Write};

use super::format::*;

/// A file record under construction.
pub struct RecordBuilder {
    buf: Vec<u8>,
    off: usize,
    next_id: u16,
}

pub const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;

pub fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// A reference with sequence number `seq`.
pub fn file_ref(number: u64, seq: u16) -> u64 {
    (u64::from(seq) << 48) | number
}

impl RecordBuilder {
    pub fn new(record_size: usize, number: u64, seq: u16, flags: u16, base_ref: u64) -> Self {
        let mut buf = vec![0u8; record_size];
        buf[0..4].copy_from_slice(b"FILE");
        buf[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        buf[6..8].copy_from_slice(&((record_size / FIXUP_BLOCK + 1) as u16).to_le_bytes());
        buf[16..18].copy_from_slice(&seq.to_le_bytes());
        buf[18..20].copy_from_slice(&1u16.to_le_bytes());
        let first = (0x30 + (record_size / FIXUP_BLOCK + 1) * 2).next_multiple_of(8);
        buf[20..22].copy_from_slice(&(first as u16).to_le_bytes());
        buf[22..24].copy_from_slice(&flags.to_le_bytes());
        buf[28..32].copy_from_slice(&(record_size as u32).to_le_bytes());
        buf[32..40].copy_from_slice(&base_ref.to_le_bytes());
        buf[44..48].copy_from_slice(&(number as u32).to_le_bytes());
        RecordBuilder { buf, off: first, next_id: 0 }
    }

    /// Appends a whole attribute (its length and id are filled in).
    fn push(mut self, mut raw: Vec<u8>) -> Self {
        raw.resize(raw.len().next_multiple_of(8), 0);
        let (o, len) = (self.off, raw.len());
        assert!(o + len + 8 <= self.buf.len(), "attributes do not fit in the record");
        raw[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        raw[14..16].copy_from_slice(&self.next_id.to_le_bytes());
        self.buf[o..o + len].copy_from_slice(&raw);
        self.next_id += 1;
        self.off += len;
        self
    }

    pub fn resident(self, kind: u32, name: &[u8], value: &[u8]) -> Self {
        let value_off = (24 + name.len()).next_multiple_of(8);
        let mut a = vec![0u8; value_off + value.len()];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[9] = (name.len() / 2) as u8;
        a[10..12].copy_from_slice(&(if name.is_empty() { 0u16 } else { 24 }).to_le_bytes());
        a[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[20..22].copy_from_slice(&(value_off as u16).to_le_bytes());
        a[24..24 + name.len()].copy_from_slice(name);
        a[value_off..].copy_from_slice(value);
        self.push(a)
    }

    pub fn std_info(self, modified_filetime: u64) -> Self {
        self.std_info_with(modified_filetime, 0)
    }

    pub fn std_info_with(self, modified_filetime: u64, file_attributes: u32) -> Self {
        let mut v = [0u8; 72];
        for t in 0..4 {
            v[t * 8..t * 8 + 8].copy_from_slice(&modified_filetime.to_le_bytes());
        }
        v[0x20..0x24].copy_from_slice(&file_attributes.to_le_bytes());
        self.resident(ATTR_STANDARD_INFORMATION, &[], &v)
    }

    pub fn file_name(self, parent_ref: u64, name: &str, namespace: u8) -> Self {
        let n = utf16(name);
        let mut v = vec![0u8; 66 + n.len()];
        v[0..8].copy_from_slice(&parent_ref.to_le_bytes());
        v[64] = (n.len() / 2) as u8;
        v[65] = namespace;
        v[66..].copy_from_slice(&n);
        self.resident(ATTR_FILE_NAME, &[], &v)
    }

    pub fn data_resident(self, name: &str, len: usize) -> Self {
        self.resident(ATTR_DATA, &utf16(name), &vec![0x5Au8; len])
    }

    /// A non-resident attribute extent from `lowest_vcn` with `runs` as mapping pairs.
    pub fn non_resident(self, kind: u32, name: &str, lowest_vcn: u64, data_size: u64, runs: &[u8]) -> Self {
        let name = utf16(name);
        let mp_off = (64 + name.len()).next_multiple_of(8);
        let mut a = vec![0u8; mp_off + runs.len() + 1];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[8] = 1;
        a[9] = (name.len() / 2) as u8;
        a[10..12].copy_from_slice(&(if name.is_empty() { 0u16 } else { 64 }).to_le_bytes());
        a[16..24].copy_from_slice(&lowest_vcn.to_le_bytes());
        a[32..34].copy_from_slice(&(mp_off as u16).to_le_bytes());
        a[40..48].copy_from_slice(&data_size.next_multiple_of(4096).to_le_bytes());
        a[48..56].copy_from_slice(&data_size.to_le_bytes());
        a[56..64].copy_from_slice(&data_size.to_le_bytes());
        a[64..64 + name.len()].copy_from_slice(&name);
        a[mp_off..mp_off + runs.len()].copy_from_slice(runs);
        self.push(a)
    }

    pub fn data_non_resident(self, data_size: u64) -> Self {
        let clusters = data_size.div_ceil(4096).max(1);
        let mut runs = vec![0x34u8];
        runs.extend_from_slice(&(clusters as u32).to_le_bytes()[..4]);
        runs.extend_from_slice(&[0x00, 0x10, 0x00]);
        self.non_resident(ATTR_DATA, "", 0, data_size, &runs)
    }

    /// A resident `$ATTRIBUTE_LIST`; its entries are not read by the parser, only its presence.
    pub fn attribute_list(self, base_ref: u64) -> Self {
        let mut v = vec![0u8; 32];
        v[0..4].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
        v[4..6].copy_from_slice(&32u16.to_le_bytes());
        v[16..24].copy_from_slice(&base_ref.to_le_bytes());
        self.resident(ATTR_ATTRIBUTE_LIST, &[], &v)
    }

    /// Writes the end marker and used size, and protects the record with its fixup array.
    pub fn finish(mut self) -> Vec<u8> {
        let o = self.off;
        let b = &mut self.buf;
        if o + 8 <= b.len() {
            b[o..o + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        }
        let used = (o + 8).min(b.len()) as u32;
        b[24..28].copy_from_slice(&used.to_le_bytes());
        b[40..42].copy_from_slice(&self.next_id.to_le_bytes());
        protect(b, 0x0007);
        self.buf
    }
}

/// Applies an update sequence array with number `usn` to a record whose USA fields are set.
pub fn protect(rec: &mut [u8], usn: u16) {
    let ofs = u16::from_le_bytes([rec[4], rec[5]]) as usize;
    let count = u16::from_le_bytes([rec[6], rec[7]]) as usize;
    rec[ofs..ofs + 2].copy_from_slice(&usn.to_le_bytes());
    for i in 1..count {
        let end = i * FIXUP_BLOCK;
        let a = ofs + i * 2;
        rec[a] = rec[end - 2];
        rec[a + 1] = rec[end - 1];
        rec[end - 2..end].copy_from_slice(&usn.to_le_bytes());
    }
}

/// A small deterministic random generator.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }
}

const STEMS: &[&str] = &[
    "Microsoft", "Windows", "System32", "config", "Program Files", "AppData", "Local", "Packages", "cache", "index",
    "Users", "Documents", "photo", "IMG", "setup", "readme", "node_modules", "lib", "resources", "assets", "data",
    "Temp", "update", "log", "manifest", "WinSxS", "amd64_microsoft-windows", "Steam", "game", "shader", "Ünïcödé",
];
const EXTS: &[&str] = &["dll", "exe", "txt", "json", "js", "png", "jpg", "mui", "cat", "dat", "log", "xml", "pdb", "mp4", "", "manifest"];

fn synth_name(rng: &mut Rng, n: u64, dir: bool) -> String {
    let stem = STEMS[rng.below(STEMS.len() as u64) as usize];
    let mut s = format!("{stem}_{n:x}");
    if rng.below(4) == 0 {
        s.push_str("_31bf3856ad364e35_10.0.26100.1_none");
    }
    if !dir {
        let e = EXTS[rng.below(EXTS.len() as u64) as usize];
        if !e.is_empty() {
            s.push('.');
            s.push_str(e);
        }
    }
    s
}

/// What [`write_synthetic_mft`] put in the volume, to check a parse against.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SynthTotals {
    /// Entries a scan should report, the root included.
    pub entries: u64,
    pub folders: u64,
    pub files: u64,
    pub bytes: u64,
}

/// Writes `records` records of a synthetic `$MFT` (1 KiB records) with a realistic mix:
/// about 15% free records, folders nested a few levels, DOS + Win32 name pairs, hard links,
/// alternate data streams, resident and non-resident data, and a few files whose names and
/// data live in extension records behind an `$ATTRIBUTE_LIST`.
pub fn write_synthetic_mft(w: &mut impl Write, records: u64, seed: u64) -> io::Result<SynthTotals> {
    const RS: usize = 1024;
    let mut rng = Rng::new(seed);
    let mut t = SynthTotals { entries: 1, folders: 1, ..SynthTotals::default() };
    let mut dirs: Vec<u64> = vec![ROOT_RECORD];
    let time = UNIX_EPOCH_FILETIME + 1_700_000_000 * 10_000_000;
    let mut pending_ext: Vec<(u64, u64, String, u64, u64)> = Vec::new(); // (record, base, name, parent, size)
    let meta = ["$MFT", "$MFTMirr", "$LogFile", "$Volume", "$AttrDef", ".", "$Bitmap", "$Boot", "$BadClus", "$Secure", "$UpCase", "$Extend"];
    let mut n = 0u64;
    while n < records {
        let rec = if let Some(i) = pending_ext.iter().position(|e| e.0 == n) {
            let (_, base, name, parent, size) = pending_ext.swap_remove(i);
            RecordBuilder::new(RS, n, 1, RECORD_IN_USE, file_ref(base, 1))
                .file_name(file_ref(parent, 1), &name, NS_WIN32_AND_DOS)
                .data_non_resident(size)
                .finish()
        } else if (n as usize) < meta.len() {
            let dir = n == ROOT_RECORD || n == 11;
            let mut b = RecordBuilder::new(RS, n, n.max(1) as u16, RECORD_IN_USE | if dir { RECORD_IS_DIRECTORY } else { 0 }, 0)
                .std_info(time)
                .file_name(file_ref(ROOT_RECORD, 5), meta[n as usize], NS_WIN32_AND_DOS);
            if n == 0 {
                b = b.data_non_resident(records * RS as u64);
            }
            if n != ROOT_RECORD {
                t.entries += 1;
                if dir {
                    t.folders += 1;
                } else {
                    t.files += 1;
                    if n == 0 {
                        t.bytes += records * RS as u64;
                    }
                }
            }
            if dir && n != ROOT_RECORD {
                dirs.push(n);
            }
            b.finish()
        } else if n < FIRST_NORMAL_RECORD || rng.below(100) < 15 {
            let mut r = vec![0u8; RS];
            if rng.below(2) == 0 {
                r = RecordBuilder::new(RS, n, 2, 0, 0).std_info(time).file_name(file_ref(ROOT_RECORD, 5), "deleted.tmp", NS_WIN32).finish();
            }
            r
        } else {
            let dir = rng.below(100) < 17;
            let parent = if dirs.len() > 8 && rng.below(10) < 9 { dirs[dirs.len() - 1 - rng.below(dirs.len().min(400) as u64) as usize] } else { dirs[rng.below(dirs.len() as u64) as usize] };
            let name = synth_name(&mut rng, n, dir);
            let size = if dir {
                0
            } else {
                match rng.below(10) {
                    0..=2 => rng.below(200),
                    3..=7 => rng.below(1 << 20),
                    8 => rng.below(1 << 24),
                    _ if rng.below(100) == 0 => rng.below(1 << 32),
                    _ => rng.below(1 << 26),
                }
            };
            t.entries += 1;
            if dir {
                t.folders += 1;
                dirs.push(n);
            } else {
                t.files += 1;
                t.bytes += size;
            }
            let flags = RECORD_IN_USE | if dir { RECORD_IS_DIRECTORY } else { 0 };
            let mut b = RecordBuilder::new(RS, n, 1, flags, 0).std_info(time + n * 10_000_000);
            if !dir && rng.below(1000) == 0 && n + 40 < records && !pending_ext.iter().any(|e| e.0 == n + 37) {
                pending_ext.push((n + 37, n, name, parent, size));
                b = b.attribute_list(file_ref(n + 37, 1));
            } else {
                if rng.below(10) < 3 {
                    b = b.file_name(file_ref(parent, 1), &name.chars().take(6).collect::<String>().to_uppercase(), NS_DOS);
                    b = b.file_name(file_ref(parent, 1), &name, NS_WIN32);
                } else {
                    b = b.file_name(file_ref(parent, 1), &name, NS_WIN32_AND_DOS);
                }
                let link = !dir && rng.below(50) == 0;
                if link {
                    let other = dirs[rng.below(dirs.len() as u64) as usize];
                    b = b.file_name(file_ref(other, 1), &format!("link-{name}"), NS_POSIX);
                }
                if !dir {
                    b = if size < 200 { b.data_resident("", size as usize) } else { b.data_non_resident(size) };
                    if !link && rng.below(100) == 0 {
                        b = b.data_resident("Zone.Identifier", 26);
                    }
                }
            }
            b.finish()
        };
        w.write_all(&rec)?;
        n += 1;
    }
    Ok(t)
}
