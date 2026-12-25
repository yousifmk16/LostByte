//! NTFS on-disk structures: boot sector, file record header, update sequence (fixup) arrays,
//! attribute headers, `$FILE_NAME`, `$STANDARD_INFORMATION` and data runs. Written from the
//! public format descriptions (Linux-NTFS documentation, Microsoft's documented structures).
//! Every read is bounds-checked; malformed input gives `None`, never a panic.

pub const ROOT_RECORD: u64 = 5;
pub const FIRST_NORMAL_RECORD: u64 = 24;

pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
pub const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
pub const ATTR_BITMAP: u32 = 0xB0;
pub const ATTR_END: u32 = 0xFFFF_FFFF;

pub const RECORD_IN_USE: u16 = 0x0001;
pub const RECORD_IS_DIRECTORY: u16 = 0x0002;

/// Fixup stride: the last two bytes of every 512-byte block of a record are protected.
pub const FIXUP_BLOCK: usize = 512;

pub const NS_POSIX: u8 = 0;
pub const NS_WIN32: u8 = 1;
pub const NS_DOS: u8 = 2;
pub const NS_WIN32_AND_DOS: u8 = 3;

#[inline]
pub fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}

#[inline]
pub fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

#[inline]
pub fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o.checked_add(8)?)?.try_into().ok()?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootSector {
    pub bytes_per_sector: u32,
    pub cluster_size: u32,
    pub record_size: u32,
    pub mft_lcn: u64,
    pub serial: u64,
}

impl BootSector {
    pub fn parse(b: &[u8]) -> Result<BootSector, String> {
        if b.len() < 0x48 || b.get(3..11) != Some(b"NTFS    ") {
            return Err("not an NTFS volume (boot sector signature)".into());
        }
        let bytes_per_sector = u32::from(u16_at(b, 0x0B).unwrap_or(0));
        if !(256..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
            return Err(format!("bad bytes per sector {bytes_per_sector}"));
        }
        let spc = b[0x0D];
        let sectors_per_cluster: u32 = if spc <= 0x80 { u32::from(spc) } else { 1u32.checked_shl(256 - u32::from(spc)).unwrap_or(0) };
        let cluster_size = bytes_per_sector.checked_mul(sectors_per_cluster).unwrap_or(0);
        if cluster_size == 0 || !cluster_size.is_power_of_two() || cluster_size > 1 << 21 {
            return Err(format!("bad cluster size ({sectors_per_cluster} sectors)"));
        }
        let cpr = b[0x40] as i8;
        let record_size = if cpr > 0 {
            cluster_size.checked_mul(cpr as u32).unwrap_or(0)
        } else {
            1u32.checked_shl(u32::from(cpr.unsigned_abs())).unwrap_or(0)
        };
        if !valid_record_size(record_size) {
            return Err(format!("bad file record size {record_size}"));
        }
        let mft_lcn = u64_at(b, 0x30).unwrap_or(0);
        if mft_lcn == 0 {
            return Err("boot sector has no $MFT location".into());
        }
        Ok(BootSector { bytes_per_sector, cluster_size, record_size, mft_lcn, serial: u64_at(b, 0x48).unwrap_or(0) })
    }
}

pub fn valid_record_size(size: u32) -> bool {
    size.is_power_of_two() && (512..=65536).contains(&size)
}

/// Checks and undoes the update sequence array of a record in place. `false` when the record
/// is torn (a protected block does not carry the sequence number) or the array is malformed.
pub fn apply_fixups(rec: &mut [u8]) -> bool {
    let (Some(ofs), Some(count)) = (u16_at(rec, 4), u16_at(rec, 6)) else { return false };
    let (ofs, count) = (ofs as usize, count as usize);
    if count < 2 || (count - 1) * FIXUP_BLOCK != rec.len() || ofs + count * 2 > FIXUP_BLOCK - 2 {
        return false;
    }
    let usn = [rec[ofs], rec[ofs + 1]];
    for i in 1..count {
        let end = i * FIXUP_BLOCK;
        if rec[end - 2..end] != usn {
            return false;
        }
        let a = ofs + i * 2;
        rec[end - 2] = rec[a];
        rec[end - 1] = rec[a + 1];
    }
    true
}

#[derive(Debug, Clone, Copy)]
pub struct RecordHeader {
    pub flags: u16,
    pub sequence: u16,
    pub first_attr: usize,
    pub used: usize,
    /// File reference of the base record; 0 for a base record.
    pub base_ref: u64,
}

/// The header of a record with the `FILE` signature, before fixups (all fields are in the
/// first 512 bytes, which fixups only touch at their end).
#[inline]
pub fn record_header(rec: &[u8]) -> Option<RecordHeader> {
    if rec.get(0..4)? != b"FILE" {
        return None;
    }
    Some(RecordHeader {
        flags: u16_at(rec, 22)?,
        sequence: u16_at(rec, 16)?,
        first_attr: u16_at(rec, 20)? as usize,
        used: u32_at(rec, 24)? as usize,
        base_ref: u64_at(rec, 32)?,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Attr<'a> {
    pub kind: u32,
    pub raw: &'a [u8],
}

impl<'a> Attr<'a> {
    pub fn non_resident(&self) -> bool {
        self.raw.get(8).is_some_and(|&b| b != 0)
    }

    pub fn is_unnamed(&self) -> bool {
        self.raw.get(9) == Some(&0)
    }

    /// The value of a resident attribute.
    pub fn value(&self) -> Option<&'a [u8]> {
        if self.non_resident() {
            return None;
        }
        let len = u32_at(self.raw, 16)? as usize;
        let ofs = u16_at(self.raw, 20)? as usize;
        self.raw.get(ofs..ofs.checked_add(len)?)
    }

    /// `(lowest_vcn, data_size)` of a non-resident attribute.
    pub fn non_resident_sizes(&self) -> Option<(u64, u64)> {
        if !self.non_resident() {
            return None;
        }
        Some((u64_at(self.raw, 16)?, u64_at(self.raw, 48)?))
    }

    /// Mapping pairs (data runs) of a non-resident attribute.
    pub fn mapping_pairs(&self) -> Option<&'a [u8]> {
        if !self.non_resident() {
            return None;
        }
        self.raw.get(u16_at(self.raw, 32)? as usize..)
    }
}

/// Attributes of a record (fixups applied) up to the end marker or the used size.
pub fn attributes<'a>(rec: &'a [u8], h: &RecordHeader) -> Attributes<'a> {
    let end = h.used.min(rec.len());
    Attributes { rec: &rec[..end], off: h.first_attr }
}

pub struct Attributes<'a> {
    rec: &'a [u8],
    off: usize,
}

impl<'a> Iterator for Attributes<'a> {
    type Item = Attr<'a>;

    #[inline]
    fn next(&mut self) -> Option<Attr<'a>> {
        let kind = u32_at(self.rec, self.off)?;
        if kind == ATTR_END {
            return None;
        }
        let len = u32_at(self.rec, self.off + 4)? as usize;
        let raw = (len >= 16).then(|| self.rec.get(self.off..self.off.checked_add(len)?)).flatten();
        let Some(raw) = raw else {
            self.off = usize::MAX;
            return None;
        };
        self.off += len;
        Some(Attr { kind, raw })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FileName<'a> {
    pub parent_ref: u64,
    pub namespace: u8,
    /// UTF-16LE bytes.
    pub name: &'a [u8],
}

impl FileName<'_> {
    /// Lower is better: Win32 names first, then POSIX, then DOS 8.3 names.
    pub fn rank(&self) -> u8 {
        match self.namespace {
            NS_WIN32 | NS_WIN32_AND_DOS => 0,
            NS_POSIX => 1,
            _ => 2,
        }
    }
}

pub fn file_name(value: &[u8]) -> Option<FileName<'_>> {
    let len = *value.get(64)? as usize;
    Some(FileName { parent_ref: u64_at(value, 0)?, namespace: *value.get(65)?, name: value.get(66..66 + len * 2)? })
}

/// Last modification time from a `$STANDARD_INFORMATION` value, as Unix seconds.
pub fn modified_time(si: &[u8]) -> Option<i64> {
    let ft = u64_at(si, 8)?;
    Some(filetime_to_unix(ft))
}

/// `FILE_ATTRIBUTE_HIDDEN` in a `$STANDARD_INFORMATION` value.
pub fn si_hidden(si: &[u8]) -> bool {
    u32_at(si, 0x20).is_some_and(|a| a & 2 != 0)
}

pub fn filetime_to_unix(ft: u64) -> i64 {
    if ft == 0 {
        return 0;
    }
    (ft / 10_000_000) as i64 - 11_644_473_600
}

/// Decodes UTF-16LE into `out` (invalid units become U+FFFD) and returns the text.
pub fn decode_name<'b>(utf16le: &[u8], out: &'b mut [u8; 1024]) -> &'b str {
    let units = utf16le.as_chunks::<2>().0;
    let mut n = 0;
    if units.iter().all(|c| c[1] == 0 && c[0] < 0x80) && units.len() <= out.len() {
        for (o, c) in out.iter_mut().zip(units) {
            *o = c[0];
        }
        n = units.len();
    } else {
        for ch in char::decode_utf16(units.iter().map(|&c| u16::from_le_bytes(c))).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)) {
            if n + ch.len_utf8() > out.len() {
                break;
            }
            n += ch.encode_utf8(&mut out[n..]).len();
        }
    }
    std::str::from_utf8(&out[..n]).unwrap_or_default()
}

/// One run of a non-resident attribute: `len` clusters from `vcn`, at `lcn` (`None`: sparse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub len: u64,
}

/// Decodes mapping pairs starting at `start_vcn`.
pub fn decode_runs(mp: &[u8], start_vcn: u64) -> Option<Vec<Extent>> {
    let mut out = Vec::new();
    let (mut i, mut vcn, mut lcn) = (0usize, start_vcn, 0i64);
    loop {
        let h = *mp.get(i)?;
        if h == 0 {
            return Some(out);
        }
        let (ln, on) = ((h & 0xF) as usize, (h >> 4) as usize);
        if ln == 0 || ln > 8 || on > 8 {
            return None;
        }
        let len_bytes = mp.get(i + 1..i + 1 + ln)?;
        let len = len_bytes.iter().rev().fold(0u64, |a, &b| (a << 8) | u64::from(b));
        let off_bytes = mp.get(i + 1 + ln..i + 1 + ln + on)?;
        let run_lcn = if on == 0 {
            None
        } else {
            let mut v = off_bytes.iter().rev().fold(0u64, |a, &b| (a << 8) | u64::from(b));
            if on < 8 && off_bytes[on - 1] & 0x80 != 0 {
                v |= u64::MAX << (on * 8);
            }
            lcn = lcn.checked_add(v as i64)?;
            Some(u64::try_from(lcn).ok()?)
        };
        if len == 0 {
            return None;
        }
        out.push(Extent { vcn, lcn: run_lcn, len });
        vcn = vcn.checked_add(len)?;
        i += 1 + ln + on;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_decode_with_negative_and_sparse() {
        // 0x10 clusters at 0x1000, 0x20 sparse, 8 at 0x1000 - 0x100.
        let mp = [0x21, 0x10, 0x00, 0x10, 0x01, 0x20, 0x21, 0x08, 0x00, 0xFF, 0x00];
        let r = decode_runs(&mp, 0).unwrap();
        assert_eq!(r, vec![
            Extent { vcn: 0, lcn: Some(0x1000), len: 0x10 },
            Extent { vcn: 0x10, lcn: None, len: 0x20 },
            Extent { vcn: 0x30, lcn: Some(0x1000 - 0x100), len: 8 },
        ]);
        assert!(decode_runs(&[0x21, 0x10], 0).is_none());
        assert!(decode_runs(&[0x91, 1, 0], 0).is_none());
        assert!(decode_runs(&[0x11, 1, 0x80, 0], 0).is_none(), "negative LCN");
        assert!(decode_runs(&[], 0).is_none());
        assert_eq!(decode_runs(&[0], 7), Some(vec![]));
    }

    #[test]
    fn boot_sector_parses_and_rejects() {
        let mut b = vec![0u8; 512];
        b[3..11].copy_from_slice(b"NTFS    ");
        b[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        b[0x0D] = 8;
        b[0x30..0x38].copy_from_slice(&786432u64.to_le_bytes());
        b[0x40] = 0xF6; // -10: 1024-byte records
        b[0x48..0x50].copy_from_slice(&0xABCDu64.to_le_bytes());
        let s = BootSector::parse(&b).unwrap();
        assert_eq!((s.cluster_size, s.record_size, s.mft_lcn, s.serial), (4096, 1024, 786432, 0xABCD));
        b[0x0D] = 0xF8; // 2^8 sectors
        assert_eq!(BootSector::parse(&b).unwrap().cluster_size, 128 * 1024);
        b[0x0D] = 3;
        assert!(BootSector::parse(&b).is_err());
        b[0x0D] = 8;
        b[0x40] = 0x7F;
        assert!(BootSector::parse(&b).is_err());
        assert!(BootSector::parse(&[0u8; 10]).is_err());
        for len in 12..0x48 {
            assert!(BootSector::parse(&b[..len]).is_err(), "len {len} should be rejected");
        }
    }

    #[test]
    fn names_decode() {
        let mut out = [0u8; 1024];
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        assert_eq!(decode_name(&utf16("hello.txt"), &mut out), "hello.txt");
        assert_eq!(decode_name(&utf16("Grüße 😀"), &mut out), "Grüße 😀");
        assert_eq!(decode_name(&[0x00, 0xD8, 0x41, 0x00], &mut out), "\u{FFFD}A");
        let long: String = "😀".repeat(255);
        assert_eq!(decode_name(&utf16(&long), &mut out).len(), 1020);
    }

    /// Every unit there is, alone and between units of every kind, next to the standard
    /// library's decoder. (Too much for Kani's memory.)
    #[test]
    fn every_unit_decodes_as_the_standard_library_does() {
        let mut out = [0u8; 1024];
        let mut same = |units: &[u16]| {
            let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
            assert_eq!(decode_name(&bytes, &mut out), String::from_utf16_lossy(units), "{units:x?}");
        };
        // The edges of each kind: ASCII, two and three bytes, first and second halves of a pair.
        let edges = [0, 0x41, 0x7F, 0x80, 0x7FF, 0x800, 0xD7FF, 0xD800, 0xDBFF, 0xDC00, 0xDFFF, 0xE000, 0xFFFF];
        same(&[]);
        for u in 0..=u16::MAX {
            same(&[u]);
            for e in edges {
                same(&[e, u]);
                same(&[u, e]);
            }
        }
        for a in edges {
            for b in edges {
                for c in edges {
                    same(&[a, b, c]);
                }
            }
        }
    }

    #[test]
    fn every_second_starts_where_it_should() {
        const SECOND: u64 = 10_000_000;
        let last = u64::MAX / SECOND;
        // The first and last million seconds, and a million spread over all of them.
        for k in (1..=1_000_000).chain(last - 1_000_000..=last).chain((1..=last).step_by((last / 1_000_000) as usize)) {
            let unix = k as i64 - 11_644_473_600;
            assert_eq!(filetime_to_unix(k * SECOND), unix);
            assert_eq!(filetime_to_unix(k * SECOND - 1), unix - 1);
        }
    }

    #[test]
    fn filetime_converts() {
        assert_eq!(filetime_to_unix(116_444_736_000_000_000), 0);
        assert_eq!(filetime_to_unix(116_444_736_000_000_000 + 15_000_000), 1);
    }
}

/// Proofs for the bytes read raw from a drive: whatever is on it, damaged or made to do harm,
/// reading it never crashes and never goes past the end. Kani also checks every addition,
/// subtraction, shift and index in the code a proof runs. `parse.rs` uses only these to read.
#[cfg(kani)]
mod proofs {
    use super::*;

    fn no_text(_: std::fmt::Arguments<'_>) -> String {
        String::new()
    }

    /// Any part of up to `N` bytes, from the start.
    fn part<const N: usize>(bytes: &[u8; N]) -> &[u8] {
        let len: usize = kani::any();
        kani::assume(len <= N);
        &bytes[..len]
    }

    #[kani::proof]
    fn numbers_are_read_inside_the_bytes() {
        let bytes: [u8; 32] = kani::any();
        let b = part(&bytes);
        let o: usize = kani::any();
        let fits = |n: usize| o <= b.len() && b.len() - o >= n;
        assert!(u16_at(b, o).is_some() == fits(2));
        assert!(u32_at(b, o).is_some() == fits(4));
        assert!(u64_at(b, o).is_some() == fits(8));
        if let Some(v) = u32_at(b, o) {
            assert!(v == u32::from(b[o]) | u32::from(b[o + 1]) << 8 | u32::from(b[o + 2]) << 16 | u32::from(b[o + 3]) << 24);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    #[kani::stub(std::fmt::format, no_text)]
    fn any_boot_sector() {
        let bytes: [u8; 96] = kani::any();
        if let Ok(s) = BootSector::parse(part(&bytes)) {
            assert!(s.bytes_per_sector.is_power_of_two() && s.cluster_size.is_power_of_two());
            assert!(s.cluster_size >= s.bytes_per_sector && s.cluster_size <= 1 << 21);
            assert!(valid_record_size(s.record_size) && s.mft_lcn != 0);
        }
    }

    /// Records of two blocks (1024 bytes, what drives use): only the protected ends change,
    /// and only in a record that is whole.
    #[kani::proof]
    #[kani::unwind(4)]
    fn any_fixups() {
        let before: [u8; 2 * FIXUP_BLOCK] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= before.len());
        let mut rec = before;
        let whole = apply_fixups(&mut rec[..len]);
        let i: usize = kani::any();
        kani::assume(i < before.len());
        if i % FIXUP_BLOCK < FIXUP_BLOCK - 2 {
            assert!(rec[i] == before[i]);
        }
        if whole {
            let ofs = u16::from_le_bytes([before[4], before[5]]) as usize;
            assert!(len % FIXUP_BLOCK == 0 && len > 0);
            assert!(before[FIXUP_BLOCK - 2] == before[ofs] && before[FIXUP_BLOCK - 1] == before[ofs + 1]);
            assert!(rec[FIXUP_BLOCK - 2] == before[ofs + 2] && rec[FIXUP_BLOCK - 1] == before[ofs + 3]);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn any_record_header() {
        let bytes: [u8; 64] = kani::any();
        let rec = part(&bytes);
        if let Some(h) = record_header(rec) {
            let a = attributes(rec, &h);
            assert!(a.rec.len() <= rec.len());
        }
    }

    /// One step through the attributes, from any place in a record of any size up to 4096:
    /// the attribute is inside the record, and the next step starts at least 16 bytes later.
    /// So a walk always ends, after at most one step per 16 bytes.
    #[kani::proof]
    fn any_attribute_step() {
        let bytes: [u8; 4096] = kani::any();
        let rec = part(&bytes);
        let off: usize = kani::any();
        let mut all = Attributes { rec, off };
        if let Some(a) = all.next() {
            assert!(a.raw.len() >= 16 && all.off == off + a.raw.len() && all.off <= rec.len());
        }
    }

    #[kani::proof]
    fn any_attribute_value() {
        let bytes: [u8; 1024] = kani::any();
        let a = Attr { kind: kani::any(), raw: part(&bytes) };
        if let Some(v) = a.value() {
            assert!(!a.non_resident() && v.len() <= a.raw.len());
        }
        assert!(!(a.value().is_some() && a.mapping_pairs().is_some()));
        let _ = (a.is_unnamed(), a.non_resident_sizes());
    }

    #[kani::proof]
    fn any_file_name() {
        let bytes: [u8; 600] = kani::any();
        let value = part(&bytes);
        if let Some(n) = file_name(value) {
            assert!(n.name.len() == value[64] as usize * 2 && n.rank() <= 2);
        }
        let _ = (modified_time(value), si_hidden(value));
    }

    /// Any time a drive can hold is read without a crash, and never lands before 1601.
    /// Which second it is: see the test `every_second_starts_where_it_should`.
    #[kani::proof]
    fn any_time() {
        let t: u64 = kani::any();
        kani::assume(t != 0);
        assert!(filetime_to_unix(t) >= -11_644_473_600);
    }

    /// Any 12 bytes as data runs: the runs follow each other without a gap from the start.
    #[kani::proof]
    #[kani::unwind(10)]
    fn any_data_runs() {
        let bytes: [u8; 12] = kani::any();
        let start: u64 = kani::any();
        if let Some(runs) = decode_runs(&bytes, start) {
            let mut at = start;
            for r in &runs {
                assert!(r.vcn == at && r.len > 0);
                at += r.len;
            }
        }
    }

    /// One run is read as the format says: its length unsigned, its place signed.
    #[kani::proof]
    #[kani::unwind(10)]
    fn one_data_run_is_read_right() {
        let mut bytes: [u8; 18] = kani::any();
        let (ln, on): (usize, usize) = (kani::any(), kani::any());
        kani::assume((1..=8).contains(&ln) && (1..=8).contains(&on));
        bytes[0] = (on << 4 | ln) as u8;
        bytes[1 + ln + on] = 0;
        let number = |from: usize, n: usize| {
            let mut all = [0u8; 8];
            let mut i = 0;
            while i < n {
                all[i] = bytes[from + i];
                i += 1;
            }
            u64::from_le_bytes(all)
        };
        let len = number(1, ln);
        let unused = 64 - 8 * on as u32;
        let place = (number(1 + ln, on) << unused) as i64 >> unused;
        match decode_runs(&bytes, 0) {
            Some(runs) => assert!(runs.len() == 1 && runs[0].len == len && runs[0].lcn == Some(place as u64) && place >= 0),
            None => assert!(len == 0 || place < 0),
        }
    }
}
