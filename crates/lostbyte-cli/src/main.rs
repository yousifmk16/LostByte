//! `lostbyte-cli <path> [options]`: scans a drive or folder and prints how long it took,
//! which scanner ran, how much memory the tree uses, and the biggest folders and file types.
//! Used to measure the spike: run it once normally and once from an elevated terminal.
//! It can also export the scan as CSV.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use lostbyte_core::export::{self, ExportOptions};
use lostbyte_core::tree::Tree;
use lostbyte_core::{elevation, format, scan};

const USAGE: &str = "usage: lostbyte-cli <drive-or-folder> [options]
  --top N                 how many items to list (default 15)
  --csv FILE              write every file and folder as CSV (UTF-8, opens in Excel)
  --extensions-csv FILE   write totals per file type as CSV
  --repeat N              scan N times and print each time plus the fastest and the median
  --cache-dir DIR         scan through the cache in DIR (journal rescan when it can), then
                          time loading the saved result the way the app does at startup
  --load-only             with --cache-dir: only time loading the saved result, N times
  --labels                time Deep scan: reading installed programs, labelling the tree,
                          saving and loading the labels; print bytes per label
  --compare-mft           (admin, drive root) scan with LostByte's MFT reader and with
                          ntfs-reader and report any difference
  e.g. lostbyte-cli C:\\ --csv C:\\scan.csv

$MFT tools (to tune the MFT reader on a copy of a real $MFT):
  lostbyte-cli --dump-mft C: FILE            (admin) copy the raw $MFT of C: into FILE
  lostbyte-cli --parse-mft-dump FILE         parse a dump and print time and totals
                                             (also --repeat N, --top N)
  MFT reader settings, for normal scans too (or LOSTBYTE_MFT_PIECE_KIB, _THREADS, _BITMAP):
  --piece-kib N    bytes per read and parse task, in KiB (default 1024)
  --threads N      threads of a dedicated scan pool (default 0: the shared pool)
  --bitmap on|off  skip 64 KiB blocks the $MFT bitmap marks free (default on)
  lostbyte-cli --make-synthetic-mft FILE N   write a synthetic dump of N records";

/// What to do.
#[derive(Debug, PartialEq)]
enum Mode {
    Scan,
    DumpMft { drive: String, out: PathBuf },
    ParseDump(PathBuf),
    MakeSynthetic { out: PathBuf, records: u64 },
}

#[derive(Debug, PartialEq)]
struct Args {
    path: PathBuf,
    top: usize,
    csv: Option<PathBuf>,
    extensions_csv: Option<PathBuf>,
    repeat: usize,
    cache_dir: Option<PathBuf>,
    load_only: bool,
    mode: Mode,
    compare_mft: bool,
    labels: bool,
    piece_kib: Option<usize>,
    threads: Option<usize>,
    bitmap: Option<bool>,
}

/// Parses the arguments after the program name. `Ok(None)` means help was asked for.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut args = args.into_iter();
    let mut path = None;
    let mut top = 15usize;
    let mut csv = None;
    let mut extensions_csv = None;
    let mut repeat = 1usize;
    let mut cache_dir = None;
    let mut load_only = false;
    let mut mode = Mode::Scan;
    let mut compare_mft = false;
    let mut labels = false;
    let (mut piece_kib, mut threads, mut bitmap) = (None, None, None);
    while let Some(a) = args.next() {
        let mut value = |flag: &str| args.next().ok_or_else(|| format!("{flag} needs a value"));
        match a.as_str() {
            "--top" => {
                let v = value("--top")?;
                top = v.parse().map_err(|_| format!("--top: not a number: {v}"))?;
            }
            "--csv" => csv = Some(PathBuf::from(value("--csv")?)),
            "--extensions-csv" => extensions_csv = Some(PathBuf::from(value("--extensions-csv")?)),
            "--repeat" => {
                let v = value("--repeat")?;
                repeat = v.parse().ok().filter(|&n| n > 0).ok_or_else(|| format!("--repeat: not a positive number: {v}"))?;
            }
            "--cache-dir" => cache_dir = Some(PathBuf::from(value("--cache-dir")?)),
            "--load-only" => load_only = true,
            "--compare-mft" => compare_mft = true,
            "--labels" => labels = true,
            "--piece-kib" => {
                let v = value("--piece-kib")?;
                piece_kib = Some(v.parse().ok().filter(|&n| n > 0).ok_or_else(|| format!("--piece-kib: not a positive number: {v}"))?);
            }
            "--threads" => {
                let v = value("--threads")?;
                threads = Some(v.parse().map_err(|_| format!("--threads: not a number: {v}"))?);
            }
            "--bitmap" => {
                let v = value("--bitmap")?;
                bitmap = Some(scan::ntfs::parse_switch(&v).ok_or_else(|| format!("--bitmap: on or off, not {v}"))?);
            }
            "--dump-mft" => {
                let drive = value("--dump-mft")?;
                let out = PathBuf::from(args.next().ok_or("--dump-mft needs a drive and an output file")?);
                mode = Mode::DumpMft { drive, out };
            }
            "--parse-mft-dump" => mode = Mode::ParseDump(PathBuf::from(value("--parse-mft-dump")?)),
            "--make-synthetic-mft" => {
                let out = PathBuf::from(value("--make-synthetic-mft")?);
                let n = args.next().ok_or("--make-synthetic-mft needs a file and a record count")?;
                let records = n.parse().ok().filter(|&r| r > 24).ok_or_else(|| format!("--make-synthetic-mft: bad record count {n}"))?;
                mode = Mode::MakeSynthetic { out, records };
            }
            "-h" | "--help" => return Ok(None),
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => path = Some(PathBuf::from(&*scan::whole_drive(&a))),
        }
    }
    let path = match (&mode, path) {
        (Mode::Scan, p) => p.ok_or("missing drive or folder")?,
        (_, Some(p)) => return Err(format!("unexpected argument {}", p.display())),
        (_, None) => PathBuf::new(),
    };
    if load_only && cache_dir.is_none() {
        return Err("--load-only needs --cache-dir".into());
    }
    Ok(Some(Args {
        path,
        top,
        csv,
        extensions_csv,
        repeat,
        cache_dir,
        load_only,
        mode,
        compare_mft,
        labels,
        piece_kib,
        threads,
        bitmap,
    }))
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => {
            println!("{USAGE}");
            return;
        }
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let top = args.top;
    match &args.mode {
        Mode::Scan => {}
        Mode::DumpMft { drive, out } => return mft_tools::dump(drive, out),
        Mode::ParseDump(file) => return mft_tools::parse_dump(file, &args),
        Mode::MakeSynthetic { out, records } => return mft_tools::make_synthetic(out, *records),
    }
    if args.compare_mft {
        return mft_tools::compare(&args.path, &args);
    }
    mft_tools::export_options(&args);

    println!("Scanning {} (administrator: {})", args.path.display(), elevation::is_elevated());
    if let (true, Some(dir)) = (args.load_only, &args.cache_dir) {
        for _ in 0..args.repeat {
            time_cache_load(dir, &args.path);
        }
        return;
    }
    let mut times = Vec::with_capacity(args.repeat);
    let mut last = None;
    for run in 0..args.repeat {
        let timed = match run_scan(&args) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
        if args.repeat > 1 {
            println!("Run {}: {:.3} s", run + 1, timed.elapsed.as_secs_f64());
        }
        times.push(timed.elapsed.as_secs_f64());
        last = Some(timed);
    }
    let timed = last.expect("at least one run");
    if let Some((fastest, median)) = summary(&times) {
        println!("Fastest:  {fastest:.3} s  Median: {median:.3} s  ({} runs)", times.len());
    }
    if let Some(dir) = &args.cache_dir {
        time_cache_load(dir, &args.path);
    }
    let tree = &timed.result.tree;
    println!("Method:   {}", timed.result.method.label());
    if let Some(note) = &timed.fast_scan_note {
        println!("          (fast scan not used: {note})");
    }
    if let Some(note) = scan::mft::fallback_note().filter(|_| timed.result.method == scan::Method::Mft) {
        println!("          ({note})");
    }
    println!("Time:     {:.2} s", timed.elapsed.as_secs_f64());
    print_totals(tree, timed.result.skipped);
    print_biggest(tree, top);

    if args.labels {
        print_labels(tree, &args.path);
    }

    let mut failed = false;
    if let Some(file) = &args.csv {
        failed |= !write_file(file, "scan", |w| export::export_csv(tree, w, &ExportOptions::default()));
    }
    if let Some(file) = &args.extensions_csv {
        failed |= !write_file(file, "file types", |w| export::export_extensions_csv(tree, w));
    }
    if failed {
        std::process::exit(1);
    }
}

fn print_labels(tree: &Tree, scanned: &std::path::Path) {
    use lostbyte_core::classify::{self, Label, store};
    use std::time::Instant;
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let installed = classify::installed::read_installed();
    let read_ms = ms(t);
    let ctx = classify::Context { places: classify::Places::this_pc(), installed };
    let mut best = f64::MAX;
    let mut labels = classify::Labels::default();
    for _ in 0..3 {
        let t = Instant::now();
        labels = classify::label_tree(tree, &ctx);
        best = best.min(ms(t));
    }
    let t = Instant::now();
    let stamp = classify::installed::installed_stamp();
    let stamp_ms = ms(t);
    let dir = std::env::temp_dir().join(format!("lostbyte-cli-labels-{}", std::process::id()));
    let t = Instant::now();
    let saved = store::save(&dir, scanned, &labels, tree, stamp).is_ok();
    let save_ms = ms(t);
    let t = Instant::now();
    let loaded = store::load(&dir, scanned, tree, stamp).is_some();
    let load_ms = ms(t);
    let _ = std::fs::remove_dir_all(&dir);
    println!("\nDeep scan labels:");
    println!("  installed programs: {} read in {read_ms:.1} ms (change stamp {stamp_ms:.1} ms)", ctx.installed.len());
    println!("  labelling pass:     {best:.1} ms (best of 3), {} owners", labels.owners.len());
    println!("  save {save_ms:.1} ms ({saved}), load + check {load_ms:.1} ms ({loaded})");
    println!("  added to a fresh scan: about {:.0} ms; with saved labels: about {:.0} ms", read_ms + best + save_ms, stamp_ms + load_ms);
    let totals = labels.totals(tree);
    let mut starts: Vec<(u64, Label, u32)> = (0..tree.len() as u32)
        .filter(|&i| {
            let n = tree.node(i);
            n.is_dir && classify::parent(tree, i).is_none_or(|p| labels.label(tree, p) != labels.label(tree, i))
        })
        .map(|i| (tree.node(i).size, labels.label(tree, i), i))
        .collect();
    starts.sort_by_key(|s| std::cmp::Reverse(s.0));
    for l in Label::ALL {
        let name = if l == Label::Unknown { "Not recognised" } else { l.tag() };
        println!("  {:>10}  {name}", format::bytes(totals[l as usize]));
        for &(size, _, id) in starts.iter().filter(|s| s.1 == l).take(4) {
            let owner = labels.owner(tree, id).map(|(_, o)| format!("  [{}]", o.name)).unwrap_or_default();
            println!("      {:>10}  {}{owner}", format::bytes(size), tree.path(id));
        }
    }
}

fn print_totals(tree: &Tree, skipped: u64) {
    let root = tree.root();
    let folders = (0..tree.len() as u32).filter(|&i| tree.node(i).is_dir).count() as u64;
    println!("Entries:  {} ({} folders)", format::count(tree.len() as u64), format::count(folders));
    println!("Total:    {} in {} files", format::bytes(tree.node(root).size), format::count(u64::from(tree.node(root).files)));
    println!("Tree RAM: {}", format::bytes(tree.approx_bytes() as u64));
    println!("Skipped:  {skipped}  Orphans: {}", tree.orphans);
}

fn print_biggest(tree: &Tree, top: usize) {
    let root = tree.root();
    println!("\nBiggest items in {}:", tree.name(root));
    let total = tree.node(root).size.max(1) as f64;
    for c in tree.children(root).take(top) {
        let n = tree.node(c);
        println!("  {:>10}  {:5.1}%  {}{}", format::bytes(n.size), n.size as f64 / total * 100.0, tree.name(c), if n.is_dir { std::path::MAIN_SEPARATOR_STR } else { "" });
    }

    println!("\nBiggest file types:");
    for (ext, size, count) in tree.extension_breakdown().into_iter().take(top) {
        println!("  {:>10}  {:>10} files  .{ext}", format::bytes(size), format::count(count));
    }
}

/// One scan: plain, or through the cache in `--cache-dir`.
fn run_scan(args: &Args) -> Result<scan::Timed, scan::ScanError> {
    let progress = scan::Progress::default();
    let Some(dir) = &args.cache_dir else { return scan::scan(&args.path, &progress) };
    let cached = scan::scan_with_cache_in(&args.path, &progress, dir)?;
    // Saved in the background, which ends with the program.
    scan::flush_cache_saves();
    let from = match &cached.source {
        scan::Source::FullScan => "full scan".to_string(),
        scan::Source::Journal(s) => format!("journal ({} records)", s.records),
    };
    println!("Source:   {from}{}", cached.cache_note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default());
    Ok(cached.timed)
}

/// Fastest and median of `times`, when there is more than one.
fn summary(times: &[f64]) -> Option<(f64, f64)> {
    if times.len() < 2 {
        return None;
    }
    let mut sorted = times.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) { (sorted[mid - 1] + sorted[mid]) / 2.0 } else { sorted[mid] };
    Some((sorted[0], median))
}

fn time_cache_load(dir: &std::path::Path, path: &std::path::Path) {
    let file = lostbyte_core::cache::VolumeCache::path_in(dir, path);
    let bytes = std::fs::metadata(&file).map_or(0, |m| m.len());
    let start = std::time::Instant::now();
    match lostbyte_core::cache::load_result_in(dir, path) {
        Ok(Some((result, _))) => println!(
            "Cache:    loaded {} entries from {} ({}) in {:.0} ms",
            format::count(result.tree.len() as u64),
            file.display(),
            format::bytes(bytes),
            start.elapsed().as_secs_f64() * 1e3
        ),
        Ok(None) => println!("Cache:    nothing saved in {}", dir.display()),
        Err(e) => println!("Cache:    {e}"),
    }
}

/// Creates `file` and runs `write` on it; reports the outcome and returns whether it worked.
fn write_file(file: &PathBuf, what: &str, write: impl FnOnce(BufWriter<File>) -> std::io::Result<()>) -> bool {
    let result = File::create(file).and_then(|f| write(BufWriter::new(f)));
    match result {
        Ok(()) => {
            println!("Wrote {what} CSV to {}", file.display());
            true
        }
        Err(e) => {
            eprintln!("error: could not write {}: {e}", file.display());
            false
        }
    }
}

mod mft_tools;

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &[&str]) -> Result<Option<Args>, String> {
        parse_args(s.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_defaults() {
        let a = parse(&["C:\\"]).unwrap().unwrap();
        assert_eq!(a.path, PathBuf::from("C:\\"));
        assert_eq!(a.top, 15);
        assert_eq!((a.csv, a.extensions_csv), (None, None));
        assert_eq!((a.repeat, a.cache_dir), (1, None));
    }

    #[test]
    fn parses_all_options() {
        let a = parse(&[
            "--top", "5", "D:\\", "--csv", "out.csv", "--extensions-csv", "ext.csv",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(a.path, PathBuf::from("D:\\"));
        assert_eq!(a.top, 5);
        assert_eq!(a.csv, Some(PathBuf::from("out.csv")));
        assert_eq!(a.extensions_csv, Some(PathBuf::from("ext.csv")));
        let a = parse(&["C:\\", "--repeat", "3", "--cache-dir", "cache"]).unwrap().unwrap();
        assert_eq!((a.repeat, a.cache_dir), (3, Some(PathBuf::from("cache"))));
    }

    #[test]
    fn summarises_runs() {
        assert_eq!(summary(&[2.0]), None);
        assert_eq!(summary(&[3.0, 1.0, 2.0]), Some((1.0, 2.0)));
        assert_eq!(summary(&[4.0, 1.0, 2.0, 3.0]), Some((1.0, 2.5)));
    }

    #[test]
    fn scans_through_a_cache_dir() {
        let dir = std::env::temp_dir().join(format!("lostbyte-cli-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("f.bin"), [0u8; 10]).unwrap();
        let args = parse(&[data.to_str().unwrap(), "--cache-dir", dir.join("cache").to_str().unwrap()]).unwrap().unwrap();
        let timed = run_scan(&args).unwrap();
        assert_eq!(timed.result.tree.node(timed.result.tree.root()).size, 10);
        let (loaded, _) = lostbyte_core::cache::load_result_in(&dir.join("cache"), &data).unwrap().unwrap();
        assert_eq!(loaded.tree.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(parse(&["--help"]), Ok(None));
        assert!(parse(&[]).is_err());
        assert!(parse(&["C:\\", "--untouched", "12"]).is_err(), "removed option");
        assert!(parse(&["C:\\", "--frobnicate"]).is_err());
        assert!(parse(&["C:\\", "--top", "x"]).is_err());
        assert!(parse(&["C:\\", "--repeat", "0"]).is_err());
        assert!(parse(&["C:\\", "--cache-dir"]).is_err());
        assert!(parse(&["C:\\", "--load-only"]).is_err());
        assert!(parse(&["C:\\", "--load-only", "--cache-dir", "x"]).unwrap().unwrap().load_only);
        assert!(parse(&["--dump-mft", "C:"]).is_err());
        assert!(parse(&["--dump-mft", "C:", "out", "extra"]).is_err());
        assert!(parse(&["--make-synthetic-mft", "f", "ten"]).is_err());
        assert!(parse(&["C:\\", "--piece-kib", "0"]).is_err());
        assert!(parse(&["C:\\", "--threads", "x"]).is_err());
        assert!(parse(&["C:\\", "--bitmap", "maybe"]).is_err());
        let a = parse(&["C:\\", "--threads", "48", "--bitmap", "off"]).unwrap().unwrap();
        assert_eq!((a.threads, a.bitmap), (Some(48), Some(false)));
    }

    #[test]
    fn parses_mft_tool_modes() {
        let a = parse(&["--dump-mft", "C:", "D:\\mft.bin"]).unwrap().unwrap();
        assert_eq!(a.mode, Mode::DumpMft { drive: "C:".into(), out: PathBuf::from("D:\\mft.bin") });
        let a = parse(&["--parse-mft-dump", "m.bin", "--repeat", "3", "--piece-kib", "1024"]).unwrap().unwrap();
        assert_eq!((a.mode, a.repeat, a.piece_kib), (Mode::ParseDump("m.bin".into()), 3, Some(1024)));
        let a = parse(&["--make-synthetic-mft", "s.bin", "1200000"]).unwrap().unwrap();
        assert_eq!(a.mode, Mode::MakeSynthetic { out: "s.bin".into(), records: 1_200_000 });
        assert!(parse(&["C:\\", "--compare-mft"]).unwrap().unwrap().compare_mft);
    }
}
