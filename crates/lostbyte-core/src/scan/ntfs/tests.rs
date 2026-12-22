use super::format::*;
use super::synth::*;
use super::*;
use crate::scan::changes::tests::shape;

fn synthetic(records: u64, seed: u64) -> (Vec<u8>, SynthTotals) {
    let mut buf = Vec::new();
    let t = write_synthetic_mft(&mut buf, records, seed).unwrap();
    (buf, t)
}

fn parse_mem(buf: &[u8], opts: &ParseOptions) -> (RecordTable, ParseStats) {
    parse_mft(buf, 1024, buf.len() as u64, None, "S:\\", &Progress::default(), opts).unwrap()
}

fn check_totals(table: &RecordTable, t: &SynthTotals) {
    let tree = table.build().tree;
    let folders = (0..tree.len() as u32).filter(|&i| tree.node(i).is_dir).count() as u64;
    let root = tree.node(tree.root());
    assert_eq!((tree.len() as u64, folders, u64::from(root.files), root.size), (t.entries, t.folders, t.files, t.bytes));
    assert_eq!(tree.orphans, 0);
}

#[test]
fn synthetic_mft_parses_to_its_totals() {
    let (buf, t) = synthetic(30_000, 1);
    assert!(t.entries > 20_000);
    // Small reads and parse pieces so records spread over many threads and piece edges.
    for (piece, threads) in [(1024, 1), (3 * 1024, 4), (64 << 10, 7), (4 << 20, 0)] {
        let opts = ParseOptions { piece_bytes: piece, threads, bitmap: true };
        let (table, stats) = parse_mem(&buf, &opts);
        check_totals(&table, &t);
        assert_eq!(stats.files + 1, t.entries);
        assert_eq!(stats.corrupt, 0);
        assert!(stats.extensions > 0);
    }
    let (table, _) = parse_mem(&buf, &ParseOptions::default());
    let tree = table.build().tree;
    let mft = tree.children(tree.root()).find(|&c| tree.name(c) == "$MFT").unwrap();
    assert_eq!(tree.node(mft).size, 30_000 * 1024);
    assert!(!(0..tree.len() as u32).any(|i| tree.name(i).starts_with("link-")), "hard links count once");
    assert!(!(0..tree.len() as u32).any(|i| tree.name(i).contains('~')), "DOS names are not used");
}

#[test]
fn torn_records_are_counted_and_left_out() {
    let (mut buf, t) = synthetic(5_000, 2);
    let (table, _) = parse_mem(&buf, &ParseOptions::default());
    let victim = (100..5_000u64).find(|&n| table.get(n).is_some_and(|r| !r.is_dir)).unwrap();
    let size = table.get(victim).unwrap().size;
    buf[victim as usize * 1024 + 510] ^= 0x55;
    let (table, stats) = parse_mem(&buf, &ParseOptions::default());
    assert_eq!(stats.corrupt, 1);
    assert!(table.get(victim).is_none());
    let tree = table.build().tree;
    assert_eq!((tree.len() as u64, tree.node(0).size), (t.entries - 1, t.bytes - size));
}

#[test]
fn short_source_cancel_and_bad_sizes_are_errors() {
    let (buf, _) = synthetic(2_000, 3);
    let p = Progress::default();
    let opts = ParseOptions::default();
    assert!(matches!(parse_mft(&buf[..], 1024, buf.len() as u64 + 4096, None, "S:\\", &p, &opts), Err(ScanError::Mft(_))));
    assert!(matches!(parse_mft(&buf[..], 1000, buf.len() as u64, None, "S:\\", &p, &opts), Err(ScanError::Mft(_))));
    assert!(matches!(parse_mft(&buf[..], 1024, u64::MAX, None, "S:\\", &p, &opts), Err(ScanError::Mft(_))));
    p.cancel.store(true, Ordering::Relaxed);
    assert!(matches!(parse_mft(&buf[..], 1024, buf.len() as u64, None, "S:\\", &p, &opts), Err(ScanError::Cancelled)));
}

#[test]
fn garbage_mft_never_panics() {
    let (mut buf, _) = synthetic(3_000, 4);
    let mut rng = Rng::new(99);
    for _ in 0..30_000 {
        let i = rng.below(buf.len() as u64) as usize;
        buf[i] = rng.next_u64() as u8;
    }
    let (table, stats) = parse_mem(&buf, &ParseOptions { piece_bytes: 8192, ..ParseOptions::default() });
    assert!(stats.corrupt > 0);
    let _ = table.build();
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lostbyte-ntfs-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn dump_file_round_trips() {
    let dir = temp("dump");
    let file = dir.join("mft.bin");
    let t = write_synthetic_dump(&file, 20_000, 5).unwrap();
    let (table, stats, header) = parse_dump(&file, "S:\\", &Progress::default(), &ParseOptions::default()).unwrap();
    assert_eq!((header.record_size, header.mft_bytes, stats.records), (1024, 20_000 * 1024, 20_000));
    check_totals(&table, &t);
    let (mem, _) = synthetic(20_000, 5);
    assert_eq!(shape(&table.build().tree), shape(&parse_mem(&mem, &ParseOptions::default()).0.build().tree));

    std::fs::write(dir.join("bad.bin"), b"not a dump").unwrap();
    assert!(parse_dump(&dir.join("bad.bin"), "S:\\", &Progress::default(), &ParseOptions::default()).is_err());
    let full = std::fs::read(&file).unwrap();
    std::fs::write(dir.join("short.bin"), &full[..full.len() / 2]).unwrap();
    assert!(parse_dump(&dir.join("short.bin"), "S:\\", &Progress::default(), &ParseOptions::default()).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Mapping pairs of one run: `len` clusters at `delta` from the previous run's LCN.
fn run(len: u32, delta: i32) -> Vec<u8> {
    let mut v = vec![0x44];
    v.extend_from_slice(&len.to_le_bytes());
    v.extend_from_slice(&delta.to_le_bytes());
    v
}

/// A flat volume image: boot sector, and the synthetic `$MFT` split in two fragments, the
/// second described by an extension record that `$MFT`'s `$ATTRIBUTE_LIST` points at.
#[test]
fn volume_image_with_fragmented_mft() {
    const CS: usize = 4096;
    let records = 4096u64;
    let (mut mft, _) = synthetic(records, 6);
    // Records 1024..2048 free, so the bitmap can skip them.
    mft[1024 * 1024..2048 * 1024].fill(0);
    let mut bitmap = vec![0u8; records as usize / 8];
    for (n, rec) in mft.as_chunks::<1024>().0.iter().enumerate() {
        if record_header(rec).is_some_and(|h| h.flags & RECORD_IN_USE != 0) {
            bitmap[n / 8] |= 1 << (n % 8);
        }
    }
    let bitmap_lcn = 5u32;
    let clusters = (records as usize * 1024 / CS) as u32;
    let (first_len, lcn1, lcn2) = (600u32, 10u32, 2000u32);

    let mut list = Vec::new();
    for (vcn, number) in [(0u64, 0u64), (u64::from(first_len), 16)] {
        let mut e = vec![0u8; 32];
        e[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        e[4..6].copy_from_slice(&32u16.to_le_bytes());
        e[8..16].copy_from_slice(&vcn.to_le_bytes());
        e[16..24].copy_from_slice(&file_ref(number, 1).to_le_bytes());
        list.extend(e);
    }
    let rec0 = RecordBuilder::new(1024, 0, 1, RECORD_IN_USE, 0)
        .std_info(UNIX_EPOCH_FILETIME)
        .resident(ATTR_ATTRIBUTE_LIST, &[], &list)
        .file_name(file_ref(5, 5), "$MFT", NS_WIN32_AND_DOS)
        .non_resident(ATTR_DATA, "", 0, records * 1024, &run(first_len, lcn1 as i32))
        .non_resident(ATTR_BITMAP, "", 0, bitmap.len() as u64, &run(1, bitmap_lcn as i32))
        .finish();
    let rec16 = RecordBuilder::new(1024, 16, 1, RECORD_IN_USE, file_ref(0, 1))
        .non_resident(ATTR_DATA, "", u64::from(first_len), 0, &run(clusters - first_len, lcn2 as i32))
        .finish();
    mft[..1024].copy_from_slice(&rec0);
    mft[16 * 1024..17 * 1024].copy_from_slice(&rec16);

    let mut image = vec![0u8; (lcn2 + clusters - first_len) as usize * CS];
    let b = &mut image[..512];
    b[3..11].copy_from_slice(b"NTFS    ");
    b[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    b[0x0D] = 8;
    b[0x30..0x38].copy_from_slice(&u64::from(lcn1).to_le_bytes());
    b[0x40] = 0xF6;
    b[0x48..0x50].copy_from_slice(&0x1234_5678u64.to_le_bytes());
    image[bitmap_lcn as usize * CS..][..bitmap.len()].copy_from_slice(&bitmap);
    let split = first_len as usize * CS;
    image[lcn1 as usize * CS..lcn1 as usize * CS + split].copy_from_slice(&mft[..split]);
    image[lcn2 as usize * CS..lcn2 as usize * CS + mft.len() - split].copy_from_slice(&mft[split..]);

    let dir = temp("image");
    let path = dir.join("vol.img");
    std::fs::write(&path, &image).unwrap();
    let (table, stats) = scan_volume(&path, "S:\\", &Progress::default(), &ParseOptions { piece_bytes: 256 << 10, threads: 3, bitmap: true }).unwrap();
    assert_eq!(stats.records, records);
    assert_eq!(stats.bytes_read, (records - 1024) * 1024, "the free blocks are skipped");
    let expected = shape(&parse_mem(&mft, &ParseOptions::default()).0.build().tree);
    assert_eq!(shape(&table.build().tree), expected);
    let no_bitmap = ParseOptions { bitmap: false, ..ParseOptions::default() };
    let (all, stats) = scan_volume(&path, "S:\\", &Progress::default(), &no_bitmap).unwrap();
    assert_eq!(stats.bytes_read, records * 1024);
    assert_eq!(shape(&all.build().tree), expected);

    let dump = dir.join("dump.bin");
    let h = dump_volume(&path, &dump).unwrap();
    assert_eq!((h.record_size, h.cluster_size, h.volume_serial, h.mft_bytes), (1024, 4096, 0x1234_5678, records * 1024));
    assert_eq!(std::fs::read(&dump).unwrap()[read::DUMP_HEADER_LEN..], mft[..]);

    // A damaged boot sector or record 0 is an error, not a panic.
    let mut broken = image.clone();
    broken[lcn1 as usize * CS + 510] ^= 1;
    std::fs::write(&path, &broken).unwrap();
    assert!(scan_volume(&path, "S:\\", &Progress::default(), &ParseOptions::default()).is_err());
    broken[3] = b'X';
    std::fs::write(&path, &broken).unwrap();
    assert!(dump_volume(&path, &dump).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `cargo test --release -p lostbyte-core -- --ignored --nocapture bench_synthetic_mft`
#[test]
#[ignore]
fn bench_synthetic_mft() {
    let (buf, t) = synthetic(1_200_000, 7);
    for _ in 0..3 {
        let start = Instant::now();
        let (table, stats) = parse_mem(&buf, &ParseOptions::default());
        let parsed = start.elapsed();
        let built = table.into_built();
        eprintln!(
            "parse {:.0} ms (pieces {:.0} ms, merge {:.1} ms), parse+build {:.0} ms, {} entries",
            parsed.as_secs_f64() * 1e3,
            stats.read_and_parse.as_secs_f64() * 1e3,
            stats.merge.as_secs_f64() * 1e3,
            start.elapsed().as_secs_f64() * 1e3,
            built.tree.len()
        );
        assert_eq!(built.tree.len() as u64, t.entries);
    }
}

#[test]
fn plan_skips_free_blocks_and_splits_reads() {
    let r = |first, count| Req { first, count };
    assert_eq!(plan(10, 4, 2, None), vec![r(0, 4), r(4, 4), r(8, 2)]);
    // Records 2..6 free: blocks [2,4) and [4,6) are skipped; records 8 and 9 are past the bitmap.
    let bm = [0b1100_0011u8];
    assert_eq!(plan(10, 3, 2, Some(&bm)), vec![r(0, 2), r(6, 3), r(9, 1)]);
    assert_eq!(plan(0, 4, 2, None), vec![]);
    assert_eq!(plan(8, 4, 2, Some(&[0u8])), vec![]);
}

#[test]
fn options_from_environment_variables() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        ParseOptions::from_vars(move |k| pairs.iter().find(|p| p.0 == k).map(|p| p.1.to_string()))
    };
    assert_eq!(vars(&[]), ParseOptions::default());
    let o = vars(&[("LOSTBYTE_MFT_PIECE_KIB", "4096"), ("LOSTBYTE_MFT_THREADS", "48"), ("LOSTBYTE_MFT_BITMAP", "off")]);
    assert_eq!(o, ParseOptions { piece_bytes: 4 << 20, threads: 48, bitmap: false });
    assert_eq!(vars(&[("LOSTBYTE_MFT_PIECE_KIB", "0"), ("LOSTBYTE_MFT_BITMAP", "maybe")]), ParseOptions::default());
}
