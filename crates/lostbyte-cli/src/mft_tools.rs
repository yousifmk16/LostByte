//! `--dump-mft`, `--parse-mft-dump`, `--make-synthetic-mft` and `--compare-mft`: tools for
//! measuring LostByte's own `$MFT` reader on a copy of a real `$MFT`.

use std::path::Path;
use std::time::Instant;

use lostbyte_core::scan::ntfs::{self, ParseOptions};
use lostbyte_core::scan::records::RecordTable;
use lostbyte_core::scan::{self, Progress};
use lostbyte_core::{elevation, format};

use crate::Args;

/// The existing scanner's numbers on the owner's C: (ntfs-reader, admin), to check a dump against.
const REFERENCE: &str = "about 1,162,07x entries, 195,51x folders, 874 GB in 966,55x files";

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1);
}

fn device(drive: &str) -> String {
    let Some(letter) = scan::mft::drive_root_letter(Path::new(drive)) else { fail(format!("{drive} is not a drive like C:")) };
    format!(r"\\.\{letter}:")
}

pub fn dump(drive: &str, out: &Path) {
    let dev = device(drive);
    if !elevation::is_elevated() {
        eprintln!("warning: not running as administrator; opening {dev} will probably fail");
    }
    let start = Instant::now();
    match ntfs::dump_volume(Path::new(&dev), out) {
        Ok(h) => println!(
            "Dumped $MFT of {dev}: {} records of {} bytes ({}), cluster {} bytes, serial {:016X}, in {:.2} s to {}",
            format::count(h.mft_bytes / u64::from(h.record_size)),
            h.record_size,
            format::bytes(h.mft_bytes),
            h.cluster_size,
            h.volume_serial,
            start.elapsed().as_secs_f64(),
            out.display()
        ),
        Err(e) => fail(e),
    }
}

/// The reader settings: environment variables, then the command line flags.
pub fn options(args: &Args) -> ParseOptions {
    let mut o = ParseOptions::from_env();
    if let Some(k) = args.piece_kib {
        o.piece_bytes = k << 10;
    }
    if let Some(n) = args.threads {
        o.threads = n;
    }
    if let Some(b) = args.bitmap {
        o.bitmap = b;
    }
    o
}

/// Makes normal scans use the reader settings given on the command line.
pub fn export_options(args: &Args) {
    if args.piece_kib.is_some() || args.threads.is_some() || args.bitmap.is_some() {
        ntfs::set_scan_options(Some(options(args)));
    }
}

pub fn parse_dump(file: &Path, args: &Args) {
    let opts = options(args);
    let mut times = Vec::new();
    let mut last = None;
    for run in 0..args.repeat {
        let start = Instant::now();
        let (table, stats, header) = ntfs::parse_dump(file, "C:\\", &Progress::default(), &opts).unwrap_or_else(|e| fail(e));
        let parsed = start.elapsed();
        let built = table.into_built();
        let total = start.elapsed();
        println!(
            "Run {}: {:.0} ms = parse {:.0} ms (read+parse {:.0} ms, merge {:.1} ms) + tree {:.0} ms",
            run + 1,
            total.as_secs_f64() * 1e3,
            parsed.as_secs_f64() * 1e3,
            stats.read_and_parse.as_secs_f64() * 1e3,
            stats.merge.as_secs_f64() * 1e3,
            (total - parsed).as_secs_f64() * 1e3
        );
        times.push(total.as_secs_f64());
        last = Some((built, stats, header));
    }
    let Some((built, stats, header)) = last else { return };
    if let Some((fastest, median)) = crate::summary(&times) {
        println!("Fastest:  {:.0} ms  Median: {:.0} ms  ({} runs)", fastest * 1e3, median * 1e3, times.len());
    }
    println!(
        "Dump:     {} records of {} bytes, cluster {}, serial {:016X}; {} pieces, pool {} ({} CPUs)",
        format::count(stats.records),
        header.record_size,
        header.cluster_size,
        header.volume_serial,
        format::bytes(opts.piece_bytes as u64),
        if opts.threads == 0 { "shared".to_string() } else { opts.threads.to_string() },
        threads()
    );
    println!("Records:  {} files and folders, {} torn, {} extension records", format::count(stats.files), stats.corrupt, stats.extensions);
    crate::print_totals(&built.tree, built.skipped);
    println!("Expected: {REFERENCE} (if this is the owner's C:)");
    crate::print_biggest(&built.tree, args.top);
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub fn make_synthetic(out: &Path, records: u64) {
    let start = Instant::now();
    match ntfs::write_synthetic_dump(out, records, 42) {
        Ok(t) => println!(
            "Wrote {} synthetic records to {} in {:.2} s: expect {} entries ({} folders), {} in {} files",
            format::count(records),
            out.display(),
            start.elapsed().as_secs_f64(),
            format::count(t.entries),
            format::count(t.folders),
            format::bytes(t.bytes),
            format::count(t.files)
        ),
        Err(e) => fail(format!("{}: {e}", out.display())),
    }
}

#[cfg(windows)]
pub fn compare(path: &Path, args: &Args) {
    let Some(letter) = path.to_str().and_then(|p| scan::mft::drive_root_letter(Path::new(p))) else {
        fail("--compare-mft needs a drive root like C:\\")
    };
    let dev = format!(r"\\.\{letter}:");
    let root = format!("{letter}:\\");
    let start = Instant::now();
    let (own, stats) = ntfs::scan_volume(Path::new(&dev), &root, &Progress::default(), &options(args))
        .unwrap_or_else(|e| fail(e));
    let own_time = start.elapsed();
    let start = Instant::now();
    let reference = scan::mft::scan_records_ntfs_reader(letter, &Progress::default()).unwrap_or_else(|e| fail(e));
    let ref_time = start.elapsed();
    println!(
        "LostByte reader: {:.2} s (read+parse {:.2} s, {} read), {} records, {} torn, {} extension records",
        own_time.as_secs_f64(),
        stats.read_and_parse.as_secs_f64(),
        format::bytes(stats.bytes_read),
        format::count(stats.records),
        stats.corrupt,
        stats.extensions
    );
    println!("ntfs-reader:     {:.2} s", ref_time.as_secs_f64());
    report_differences(&own, &reference);
    for (name, table) in [("LostByte reader", &own), ("ntfs-reader", &reference)] {
        println!("\n{name}:");
        let built = table.build();
        crate::print_totals(&built.tree, built.skipped);
    }
}

#[cfg(not(windows))]
pub fn compare(_: &Path, _: &Args) {
    fail("--compare-mft works on Windows only");
}

/// Prints how two record tables of the same volume differ (a live volume changes a little
/// between the two scans).
pub fn report_differences(own: &RecordTable, reference: &RecordTable) {
    let (mut only_own, mut only_ref, mut differ) = (0u64, 0u64, 0u64);
    let mut examples = Vec::new();
    for (n, r) in own.iter() {
        match reference.get(n) {
            None => {
                only_own += 1;
                if examples.len() < 10 {
                    examples.push(format!("  #{n} only in LostByte's: {r:?}"));
                }
            }
            Some(x) if x != r => {
                differ += 1;
                if examples.len() < 10 {
                    examples.push(format!("  #{n} LostByte {r:?}\n        ntfs-reader {x:?}"));
                }
            }
            Some(_) => {}
        }
    }
    for (n, r) in reference.iter() {
        if own.get(n).is_none() {
            only_ref += 1;
            if examples.len() < 10 {
                examples.push(format!("  #{n} only in ntfs-reader's: {r:?}"));
            }
        }
    }
    println!("Differences: {only_own} only in LostByte's, {only_ref} only in ntfs-reader's, {differ} differ");
    for e in examples {
        println!("{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::scan::records::FileRecord;

    #[test]
    fn differences_are_counted() {
        let rec = |name: &str| FileRecord { name: name.into(), parent: 5, size: 1, is_dir: false, hidden: false, modified: 0 };
        let mut a = RecordTable::new(5, "C:\\");
        let mut b = RecordTable::new(5, "C:\\");
        a.insert(30, rec("same")).unwrap();
        b.insert(30, rec("same")).unwrap();
        a.insert(31, rec("a")).unwrap();
        b.insert(31, rec("b")).unwrap();
        a.insert(32, rec("only a")).unwrap();
        report_differences(&a, &b);
    }

    #[test]
    fn synthetic_dump_parses() {
        let dir = std::env::temp_dir().join(format!("lostbyte-cli-mft-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.bin");
        make_synthetic(&file, 5_000);
        let args = crate::parse_args(["--parse-mft-dump".to_string(), file.display().to_string()]).unwrap().unwrap();
        parse_dump(&file, &args);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
