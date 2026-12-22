//! CSV export of a scanned [`Tree`], shaped like WizTree's export so spreadsheets and scripts
//! that already read WizTree files can read ours.
//!
//! The file is UTF-8 with a byte-order mark (so Excel detects the encoding), RFC 4180 quoting
//! and CRLF line ends. Rows are streamed straight to the writer in tree order (each folder
//! followed by its contents, largest first), so exporting a whole drive never builds one big
//! string.

use std::io::{self, Write};

use std::path::MAIN_SEPARATOR;

use crate::tree::{NodeId, Tree, ends_with_separator};

/// UTF-8 byte-order mark, written first so Excel opens the file as UTF-8.
pub const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Column headers of [`export_csv`].
pub const HEADERS: [&str; 7] = ["File Name", "Size", "Size on disk", "Modified (UTC)", "Files", "Folders", "% of parent"];

/// Column headers of [`export_extensions_csv`].
pub const EXTENSION_HEADERS: [&str; 4] = ["Extension", "Size", "Files", "% of total"];

/// What [`export_csv`] writes.
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    /// Deepest level to write; the root is depth 0, its children depth 1. `None`: everything.
    pub max_depth: Option<usize>,
    /// Write only folders.
    pub folders_only: bool,
    /// Leave out anything smaller than this many bytes (and, for folders, everything inside).
    pub min_size: u64,
}

/// Writes `tree` as CSV with the columns in [`HEADERS`]:
///
/// - File Name: full path, as [`Tree::path`] spells it; folders end with the platform
///   separator (`\` on Windows, like WizTree; `/` elsewhere).
/// - Size: logical size in bytes (a folder's is the sum of its contents).
/// - Size on disk: blank until the scanners report allocated size.
/// - Modified (UTC): ISO 8601 in UTC, e.g. `2024-05-01T13:45:00Z`; blank when unknown.
///   For a folder it is the newest modification anywhere inside it.
/// - Files, Folders: counts of everything below a folder; blank for files.
/// - % of parent: share of the parent folder's size, one decimal; the root is 100.0.
pub fn export_csv<W: Write>(tree: &Tree, mut writer: W, opts: &ExportOptions) -> io::Result<()> {
    writer.write_all(UTF8_BOM)?;
    let mut csv = csv_writer(writer);
    csv.write_record(HEADERS)?;
    if tree.is_empty() {
        return flush(csv);
    }

    let folders = folder_counts(tree);
    let root = tree.root();

    // Pre-order walk. `path` holds the current path; `starts[d]` is where a depth-d name begins.
    let mut path = String::new();
    let mut starts: Vec<usize> = vec![0];
    let mut stack: Vec<(NodeId, usize)> = vec![(root, 0)];
    while let Some((id, depth)) = stack.pop() {
        let node = tree.node(id);
        if node.size < opts.min_size && id != root {
            continue; // Everything inside is at most as big, so the whole subtree is skipped.
        }
        path.truncate(starts[depth]);
        tree.with_name(id, |n| path.push_str(n));
        let is_real_root = depth == 0 || (tree.virtual_root && depth == 1);
        if node.is_dir {
            if tree.virtual_root && depth == 0 {
                starts.truncate(1);
                starts.push(0);
            } else {
                let has_sep = if is_real_root { ends_with_separator(&path) } else { path.ends_with(['/', MAIN_SEPARATOR]) };
                if !has_sep {
                    path.push(MAIN_SEPARATOR);
                }
                starts.truncate(depth + 1);
                starts.push(path.len());
            }
        }

        if node.is_dir || !opts.folders_only {
            let percent = if id == root {
                100.0
            } else {
                let parent = tree.node(node.parent).size;
                if parent == 0 { 0.0 } else { node.size as f64 / parent as f64 * 100.0 }
            };
            let (files, dirs) = if node.is_dir {
                (node.files.to_string(), folders[id as usize].to_string())
            } else {
                (String::new(), String::new())
            };
            let safe_path = csv_cell(&path);
            csv.write_record([
                safe_path.as_ref(),
                &node.size.to_string(),
                "",
                &iso8601_utc(node.modified).unwrap_or_default(),
                &files,
                &dirs,
                &format!("{percent:.1}"),
            ])?;
        }

        if node.is_dir && opts.max_depth.is_none_or(|m| depth < m) {
            // Push in reverse so the largest child is written first.
            for c in tree.children(id).rev() {
                stack.push((c, depth + 1));
            }
        }
    }
    flush(csv)
}

/// Writes the per-extension totals ([`Tree::extension_breakdown`]) as CSV with the columns in
/// [`EXTENSION_HEADERS`]. Extensions are lower case without the dot; files without one are
/// listed as `(none)`. "% of total" is the share of all file bytes, one decimal.
pub fn export_extensions_csv<W: Write>(tree: &Tree, mut writer: W) -> io::Result<()> {
    writer.write_all(UTF8_BOM)?;
    let mut csv = csv_writer(writer);
    csv.write_record(EXTENSION_HEADERS)?;
    let rows = tree.extension_breakdown();
    let total: u64 = rows.iter().map(|r| r.1).sum();
    for (ext, size, count) in rows {
        let percent = if total == 0 { 0.0 } else { size as f64 / total as f64 * 100.0 };
        let safe_ext = csv_cell(&ext);
        csv.write_record([safe_ext.as_ref(), &size.to_string(), &count.to_string(), &format!("{percent:.1}")])?;
    }
    flush(csv)
}

/// Formats seconds since the Unix epoch as ISO 8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
/// `None` for 0, which the scanners use for "unknown".
pub fn iso8601_utc(secs: i64) -> Option<String> {
    if secs == 0 {
        return None;
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    Some(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60))
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian calendar
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Number of folders strictly below each node (0 for files and unreachable nodes).
fn folder_counts(tree: &Tree) -> Vec<u32> {
    let mut counts = vec![0u32; tree.len()];
    let mut order = Vec::new();
    let mut stack = vec![tree.root()];
    while let Some(id) = stack.pop() {
        order.push(id);
        stack.extend(tree.children(id));
    }
    for &id in order.iter().rev() {
        let node = tree.node(id);
        if id != tree.root() {
            let add = counts[id as usize] + u32::from(node.is_dir);
            counts[node.parent as usize] += add;
        }
    }
    counts
}

/// Prefixes values that spreadsheet apps treat as formulas so untrusted file names cannot execute.
fn csv_cell(s: &str) -> std::borrow::Cow<'_, str> {
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        std::borrow::Cow::Owned(format!("'{s}"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

fn csv_writer<W: Write>(w: W) -> csv::Writer<W> {
    csv::WriterBuilder::new().terminator(csv::Terminator::CRLF).from_writer(w)
}

fn flush<W: Write>(csv: csv::Writer<W>) -> io::Result<()> {
    let mut inner = csv.into_inner().map_err(|e| e.into_error())?;
    inner.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NO_PARENT, RawEntry};

    fn e(name: &str, parent: NodeId, size: u64, is_dir: bool, modified: i64) -> RawEntry {
        RawEntry { name: name.into(), parent, size, is_dir, hidden: false, modified }
    }

    /// A Windows-style expectation with the platform separator, so the tests read like
    /// WizTree output but pass on every OS (unchanged on Windows).
    fn p(s: &str) -> String {
        s.replace('\\', std::path::MAIN_SEPARATOR_STR)
    }

    fn sample() -> Tree {
        Tree::build(
            vec![
                e(&p("C:\\"), NO_PARENT, 0, true, 0),                // 0
                e("Videos", 0, 0, true, 0),                          // 1
                e("a, \"quoted\".mp4", 1, 600, false, 1_700_000_000), // 2
                e("日本語.txt", 1, 100, false, 86_400),              // 3
                e("Docs", 0, 0, true, 0),                            // 4
                e("note.md", 4, 50, false, 0),                       // 5
                e("Inner", 4, 0, true, 0),                           // 6
                e("tiny", 6, 10, false, 0),                          // 7
                e("top.bin", 0, 240, false, 0),                      // 8
            ],
            0,
        )
    }

    fn export(tree: &Tree, opts: &ExportOptions) -> String {
        let mut out = Vec::new();
        export_csv(tree, &mut out, opts).unwrap();
        assert!(out.starts_with(UTF8_BOM));
        String::from_utf8(out[UTF8_BOM.len()..].to_vec()).unwrap()
    }

    fn read_rows(text: &str) -> Vec<Vec<String>> {
        csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(text.as_bytes())
            .records()
            .map(|r| r.unwrap().iter().map(str::to_owned).collect())
            .collect()
    }

    fn names(rows: &[Vec<String>]) -> Vec<String> {
        rows[1..].iter().map(|r| r[0].clone()).collect()
    }

    fn all(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| p(s)).collect()
    }

    #[test]
    fn writes_all_rows_in_tree_order() {
        let t = sample();
        let text = export(&t, &ExportOptions::default());
        assert!(text.contains("\r\n"));
        let rows = read_rows(&text);
        assert_eq!(rows[0], HEADERS);
        assert_eq!(
            names(&rows),
            all(&[
                "C:\\",
                "C:\\Videos\\",
                "C:\\Videos\\a, \"quoted\".mp4",
                "C:\\Videos\\日本語.txt",
                "C:\\top.bin",
                "C:\\Docs\\",
                "C:\\Docs\\note.md",
                "C:\\Docs\\Inner\\",
                "C:\\Docs\\Inner\\tiny",
            ])
        );
        // Root: size, blank size on disk, newest modified, files, folders, 100%.
        assert_eq!(rows[1], [p("C:\\").as_str(), "1000", "", "2023-11-14T22:13:20Z", "5", "3", "100.0"]);
        assert_eq!(rows[2], [p("C:\\Videos\\").as_str(), "700", "", "2023-11-14T22:13:20Z", "2", "0", "70.0"]);
        assert_eq!(rows[4][3], "1970-01-02T00:00:00Z");
        assert_eq!(rows[4][4..], ["", "", "14.3"]);
        assert_eq!(rows[6][3], "", "unknown date is blank");
        assert_eq!(rows[6][4..6], ["2".to_string(), "1".to_string()]);
    }

    #[test]
    fn quotes_commas_and_quotes() {
        let text = export(&sample(), &ExportOptions::default());
        assert!(text.contains(&p("\"C:\\Videos\\a, \"\"quoted\"\".mp4\",600,")));
        assert!(text.contains(&p("C:\\Videos\\日本語.txt,100,")));
    }

    #[test]
    fn file_paths_match_tree_paths() {
        let t = sample();
        let rows = read_rows(&export(&t, &ExportOptions::default()));
        for id in 0..t.len() as NodeId {
            if t.node(id).is_dir {
                // Folder rows are the tree path plus one trailing separator (root already has one).
                let p = t.path(id);
                let want = if id == t.root() { p } else { format!("{p}{}", std::path::MAIN_SEPARATOR) };
                assert!(rows.iter().any(|r| r[0] == want), "{want}");
            } else {
                assert!(rows.iter().any(|r| r[0] == t.path(id)), "{}", t.path(id));
            }
        }
    }

    #[test]
    fn root_without_trailing_separator_gets_one() {
        let t = Tree::build(vec![e("/data", NO_PARENT, 0, true, 0), e("sub", 0, 0, true, 0), e("f", 1, 1, false, 0)], 0);
        let s = std::path::MAIN_SEPARATOR;
        assert_eq!(names(&read_rows(&export(&t, &ExportOptions::default()))), [
            format!("/data{s}"),
            format!("/data{s}sub{s}"),
            format!("/data{s}sub{s}f"),
        ]);
    }

    #[test]
    fn honours_depth_folders_only_and_min_size() {
        let t = sample();
        let rows = read_rows(&export(&t, &ExportOptions { max_depth: Some(1), ..Default::default() }));
        assert_eq!(names(&rows), all(&["C:\\", "C:\\Videos\\", "C:\\top.bin", "C:\\Docs\\"]));

        let rows = read_rows(&export(&t, &ExportOptions { folders_only: true, ..Default::default() }));
        assert_eq!(names(&rows), all(&["C:\\", "C:\\Videos\\", "C:\\Docs\\", "C:\\Docs\\Inner\\"]));

        let rows = read_rows(&export(&t, &ExportOptions { max_depth: Some(0), ..Default::default() }));
        assert_eq!(rows.len(), 2);

        let rows = read_rows(&export(&t, &ExportOptions { min_size: 100, ..Default::default() }));
        assert_eq!(
            names(&rows),
            all(&["C:\\", "C:\\Videos\\", "C:\\Videos\\a, \"quoted\".mp4", "C:\\Videos\\日本語.txt", "C:\\top.bin"])
        );
    }

    #[test]
    fn empty_tree_has_only_headers() {
        let rows = read_rows(&export(&Tree::default(), &ExportOptions::default()));
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn extensions_csv() {
        let mut out = Vec::new();
        export_extensions_csv(&sample(), &mut out).unwrap();
        let rows = read_rows(std::str::from_utf8(&out[UTF8_BOM.len()..]).unwrap());
        assert_eq!(rows[0], EXTENSION_HEADERS);
        assert_eq!(rows[1], ["mp4", "600", "1", "60.0"]);
        assert_eq!(rows[2], ["bin", "240", "1", "24.0"]);
        assert!(rows.iter().any(|r| r[0] == "(none)" && r[1] == "10"));

        let t = Tree::build(
            vec![
                e(&p("C:\\"), NO_PARENT, 0, true, 0),
                e("a.=cmd", 0, 100, false, 0),
                e("b.+1", 0, 90, false, 0),
                e("c.-2", 0, 80, false, 0),
                e("d.@sum", 0, 70, false, 0),
            ],
            0,
        );
        let mut formula_out = Vec::new();
        export_extensions_csv(&t, &mut formula_out).unwrap();
        let frows = read_rows(std::str::from_utf8(&formula_out[UTF8_BOM.len()..]).unwrap());
        let exts: Vec<&str> = frows[1..].iter().map(|r| r[0].as_str()).collect();
        assert_eq!(exts, ["'=cmd", "'+1", "'-2", "'@sum"]);
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso8601_utc(0), None);
        assert_eq!(iso8601_utc(1).unwrap(), "1970-01-01T00:00:01Z");
        assert_eq!(iso8601_utc(951_782_400).unwrap(), "2000-02-29T00:00:00Z");
        assert_eq!(iso8601_utc(-1).unwrap(), "1969-12-31T23:59:59Z");
        assert_eq!(iso8601_utc(4_102_444_800).unwrap(), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn virtual_root_and_formula_cells_export_cleanly() {
        let a = Tree::build(vec![e(&p("C:\\"), NO_PARENT, 0, true, 0), e("a.bin", 0, 200, false, 0)], 0);
        let b = Tree::build(vec![e(&p("D:\\"), NO_PARENT, 0, true, 0), e("b.bin", 0, 100, false, 0)], 0);
        let combined = Tree::combine("All drives", vec![a, b]);
        let rows = read_rows(&export(&combined, &ExportOptions::default()));
        assert_eq!(names(&rows), vec!["All drives".into(), p("C:\\"), p("C:\\a.bin"), p("D:\\"), p("D:\\b.bin")]);

        let formula = Tree::build(vec![e("=cmd", NO_PARENT, 0, true, 0), e("x.=evil", 0, 5, false, 0)], 0);
        let rows = read_rows(&export(&formula, &ExportOptions::default()));
        assert_eq!(rows[1][0], format!("'=cmd{}", std::path::MAIN_SEPARATOR));
    }
}
