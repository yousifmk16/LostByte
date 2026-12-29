//! The options for shrinking, saved as `key=value` lines in `options.txt` next to
//! the change log, so a demo journal (`LOSTBYTE_JOURNAL`) keeps its own options too.

use std::path::{Component, Path, PathBuf};

use lostbyte_shrink::image::{JpegShrinker, PngShrinker};
use lostbyte_shrink::video::{ExpertVideo, Quality, Tuning};
use serde::{Deserialize, Serialize};

pub const JPEG_CHOICES: [&str; 4] =
    ["Optimized JPEG (q82)", "Gentle (q90)", "Smaller (q75)", "Lossless only"];
pub const JPEG_PILLS: [&str; 4] = ["Balanced", "Gentle", "Smaller", "Lossless"];
pub const PNG_CHOICES: [&str; 3] = ["Lossless · balanced", "Lossless · fast", "Lossless · smallest (slow)"];
pub const PNG_PILLS: [&str; 3] = ["Balanced", "Fast", "Smallest"];
pub const OPTIONS_SCHEMA: u32 = 2;
pub const MIN_SAVING_PILLS: [&str; 5] = ["Any", "5%", "10%", "20%", "30%"];
pub const MIN_SAVING_PCT: [u32; 5] = [0, 5, 10, 20, 30];
const MIN_SAVING: [f64; 5] = [0.0, 0.05, 0.10, 0.20, 0.30];
pub const VMAF_PILLS: [&str; 4] = ["Off", "93+", "90+", "85+"];
const VMAF_MIN: [Option<f64>; 4] = [None, Some(93.0), Some(90.0), Some(85.0)];
pub const AUDIO_BITRATE_PILLS: [&str; 3] = ["96k", "128k", "192k"];
pub const AUDIO_BITRATES_KBPS: [u32; 3] = [96, 128, 192];
pub const VIDEO_MODE_COUNT: usize = 6;
pub const DEFAULT_VIDEO_MODE: usize = 1; // AV1 · Slow

/// How one video is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoSettings {
    /// Codec and speed, see [`Options::video_mode`].
    pub mode: usize,
    pub tuning: Tuning,
    pub expert: Option<ExpertVideo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub jpeg: usize,
    pub png: usize,
    pub min_saving: usize,
    pub tight_disk: bool,
    pub exclude: Vec<PathBuf>,
    pub vmaf: usize,
    /// 0=AV1 Fast, 1=AV1 Slow, 2=H.265 Fast, 3=H.265 Slow, 4=H.264 Fast, 5=H.264 Slow.
    pub video_mode: usize,
    /// Give up some quality for smaller videos.
    pub video_smaller: bool,
    /// Bring 45 fps and more down to about 30.
    pub lower_fps: bool,
    /// Expert mode CRF/CQ override (18..=40, lower = sharper).
    pub expert_crf: u32,
    /// Expert mode encoding speed preset (1 slowest ..= 10 fastest).
    pub expert_speed: u32,
    /// Expert mode audio bitrate index into `AUDIO_BITRATES_KBPS`.
    pub expert_audio: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            jpeg: 0,
            png: 0,
            min_saving: 2,
            tight_disk: false,
            exclude: Vec::new(),
            vmaf: 0,
            video_mode: DEFAULT_VIDEO_MODE,
            video_smaller: false,
            lower_fps: false,
            expert_crf: 33,
            expert_speed: 6,
            expert_audio: 0,
        }
    }
}

fn at<T: Copy>(table: &[T], i: usize) -> T {
    table[i.min(table.len() - 1)]
}

impl Options {
    pub fn jpeg_shrinker(&self) -> JpegShrinker {
        let mut j = JpegShrinker::default();
        match self.jpeg.min(3) {
            1 => {
                j.target_quality = 90;
                j.max_skip_quality = 92;
            }
            2 => {
                j.target_quality = 75;
                j.max_skip_quality = 80;
            }
            3 => j.allow_lossy = false,
            _ => {}
        }
        j
    }

    pub fn jpeg_lossy(&self) -> bool {
        self.jpeg.min(3) != 3
    }

    pub fn png_shrinker(&self) -> PngShrinker {
        PngShrinker { level: at(&[2, 1, 4], self.png), ..PngShrinker::default() }
    }

    pub fn min_saving(&self) -> f64 {
        at(&MIN_SAVING, self.min_saving)
    }

    pub fn min_saving_pct(&self) -> u32 {
        at(&MIN_SAVING_PCT, self.min_saving)
    }

    pub fn vmaf_min(&self) -> Option<f64> {
        at(&VMAF_MIN, self.vmaf)
    }

    /// The settings of a video without its own; expert mode's CRF takes the place of the search.
    pub fn video(&self, expert: bool) -> VideoSettings {
        let expert = self.expert_video(expert);
        let quality = match expert {
            Some(e) => Quality::Fixed(e.crf),
            None if self.video_smaller => Quality::Smaller,
            None => Quality::NearLossless,
        };
        VideoSettings { mode: self.video_mode, tuning: Tuning { quality, lower_fps: self.lower_fps, ..Tuning::default() }, expert }
    }

    pub fn expert_video(&self, enabled: bool) -> Option<ExpertVideo> {
        enabled.then(|| ExpertVideo {
            crf: self.expert_crf.clamp(18, 40),
            speed: self.expert_speed.clamp(1, 10),
            audio_kbps: at(&AUDIO_BITRATES_KBPS, self.expert_audio),
        })
    }

    /// `path` is one of the folders to leave out, or inside one (case-insensitive on Windows).
    #[cfg(test)]
    pub fn is_excluded(&self, path: &Path) -> bool {
        self.exclude_matcher().matches(path)
    }

    /// Pre-normalises `exclude` once so tree walks do not repeat it per folder.
    pub fn exclude_matcher(&self) -> ExcludeMatcher {
        ExcludeMatcher {
            prefixes: self.exclude.iter().map(|f| norm_components(f)).filter(|v| !v.is_empty()).collect(),
        }
    }

    pub fn to_text(&self) -> String {
        format!(
            "schema={}\njpeg={}\npng={}\nmin_saving={}\nmin_saving_pct={}\ntight_disk={}\nexclude={}\nvmaf={}\nvideo_mode={}\nvideo_smaller={}\nlower_fps={}\nexpert_crf={}\nexpert_speed={}\nexpert_audio={}\n",
            OPTIONS_SCHEMA,
            self.jpeg,
            self.png,
            self.min_saving,
            self.min_saving_pct(),
            u8::from(self.tight_disk),
            folders_text(&self.exclude),
            self.vmaf,
            self.video_mode,
            u8::from(self.video_smaller),
            u8::from(self.lower_fps),
            self.expert_crf,
            self.expert_speed,
            self.expert_audio,
        )
    }

    pub fn from_text(text: &str) -> Options {
        let mut o = Options::default();
        let mut schema: Option<u32> = None;
        let mut min_saving_pct: Option<u32> = None;
        let mut min_saving_raw: Option<usize> = None;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let n = |max: usize| v.parse::<usize>().ok().filter(|n| *n < max);
            match k {
                "schema" => schema = v.parse::<u32>().ok(),
                "jpeg" => o.jpeg = n(JPEG_CHOICES.len()).unwrap_or(o.jpeg),
                "png" => o.png = n(PNG_CHOICES.len()).unwrap_or(o.png),
                "min_saving" => min_saving_raw = v.parse::<usize>().ok(),
                "min_saving_pct" => min_saving_pct = v.parse::<u32>().ok(),
                "tight_disk" => o.tight_disk = v == "1",
                "exclude" => o.exclude = parse_folders(v),
                // Lines of removed options (wof, wof_age, keep_rule, ...) are ignored.
                "vmaf" => o.vmaf = n(VMAF_MIN.len()).unwrap_or(o.vmaf),
                "video_mode" => o.video_mode = n(VIDEO_MODE_COUNT).unwrap_or(o.video_mode),
                "video_smaller" => o.video_smaller = v == "1",
                "lower_fps" => o.lower_fps = v == "1",
                "expert_crf" => {
                    o.expert_crf = v
                        .parse::<u32>()
                        .ok()
                        .filter(|c| (18..=40).contains(c))
                        .unwrap_or(o.expert_crf);
                }
                "expert_speed" => {
                    o.expert_speed = v
                        .parse::<u32>()
                        .ok()
                        .filter(|s| (1..=10).contains(s))
                        .unwrap_or(o.expert_speed);
                }
                "expert_audio" => o.expert_audio = n(AUDIO_BITRATES_KBPS.len()).unwrap_or(o.expert_audio),
                _ => {}
            }
        }
        o.min_saving = resolve_min_saving(schema, min_saving_pct, min_saving_raw, o.min_saving);
        o
    }

    pub fn load(path: &Path) -> Options {
        std::fs::read_to_string(path).map(|t| Options::from_text(&t)).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("txt.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut file, self.to_text().as_bytes())?;
        // On the drive before it takes the old one's place: after a power cut an empty file
        // would mean that no folder is left out.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    }
}

pub fn min_saving_index_from_pct(pct: u32) -> usize {
    if let Some(idx) = MIN_SAVING_PCT.iter().position(|&p| p == pct) {
        return idx;
    }
    MIN_SAVING_PCT
        .iter()
        .enumerate()
        .min_by_key(|&(_, &p)| p.abs_diff(pct))
        .map_or(2, |(i, _)| i)
}

/// Maps v0.1.0 `min_saving` pill indices (`0..=3` = 5%, 10%, 20%, 30%) to v0.1.1+ indices (`1..=4`).
pub fn migrate_legacy_min_saving(old_index: usize) -> usize {
    (old_index + 1).min(MIN_SAVING.len() - 1)
}

pub fn resolve_min_saving(schema: Option<u32>, min_saving_pct: Option<u32>, min_saving_raw: Option<usize>, default: usize) -> usize {
    if let Some(pct) = min_saving_pct {
        min_saving_index_from_pct(pct)
    } else if schema.is_none()
        && let Some(old) = min_saving_raw
        && old <= 3
    {
        migrate_legacy_min_saving(old)
    } else if let Some(idx) = min_saving_raw
        && idx < MIN_SAVING.len()
    {
        idx
    } else {
        default
    }
}

/// Pre-normalised exclude folders for repeated prefix checks during tree walks.
pub struct ExcludeMatcher {
    prefixes: Vec<Vec<String>>,
}

impl ExcludeMatcher {
    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    pub fn matches(&self, path: &Path) -> bool {
        if self.prefixes.is_empty() {
            return false;
        }
        let p = norm_components(path);
        self.prefixes.iter().any(|f| p.len() >= f.len() && p[..f.len()] == f[..])
    }
}

/// The parts of a path from its drive on, so that `..\Photos` is known as the folder it is.
fn norm_components(p: &Path) -> Vec<String> {
    let full = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    full.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| {
            let s = c.as_os_str().to_string_lossy().trim_end_matches(['\\', '/']).to_string();
            if cfg!(windows) { s.to_lowercase() } else { s }
        })
        .collect()
}

/// Folders typed by the user or saved by [`folders_text`], separated by `;`, `|` or new lines.
/// Only absolute paths are kept, without duplicates.
///
/// Names can hold a `;`. In quotes, `"C:\Photos; 2024"` is that one folder. Without them, as in
/// lists of older versions, it can also mean `C:\Photos`, so both are kept: a list that can be
/// read in two ways protects more, not less.
pub fn parse_folders(text: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |part: &str| {
        let p = PathBuf::from(part.trim());
        if p.is_absolute() && !out.contains(&p) {
            out.push(p);
        }
    };
    for line in text.split(['|', '\n', '\r']) {
        // Every second piece is in quotes; one that is never closed is not.
        let pieces: Vec<&str> = line.split('"').collect();
        for (i, piece) in pieces.iter().enumerate() {
            let places = lostbyte_core::scan::place_texts(piece);
            // `"C:\A; D:\B"` is two folders: no name can hold the second.
            if i % 2 == 1 && i + 1 < pieces.len() && !places.iter().skip(1).any(|p| Path::new(p).is_absolute()) {
                add(piece);
                continue;
            }
            places.into_iter().for_each(&mut add);
            piece.split(';').for_each(&mut add);
        }
    }
    out
}

/// `v` as one line that [`parse_folders`] reads back as the same folders.
pub fn folders_text(v: &[PathBuf]) -> String {
    let one = |p: &PathBuf| {
        let p = p.display().to_string();
        if p.contains(';') { format!("\"{p}\"") } else { p }
    };
    v.iter().map(one).collect::<Vec<_>>().join("; ")
}

pub fn options_path() -> PathBuf {
    super::jobs::journal_path().parent().map_or_else(|| PathBuf::from("options.txt"), |d| d.join("options.txt"))
}

thread_local! {
    static CURRENT: std::cell::RefCell<Option<Options>> = const { std::cell::RefCell::new(None) };
}

/// The options in use on the UI thread, loaded on first use.
pub fn current() -> Options {
    CURRENT.with(|c| c.borrow_mut().get_or_insert_with(|| Options::load(&options_path())).clone())
}

/// Changes the options in use and saves them.
pub fn change(f: impl FnOnce(&mut Options)) -> Options {
    let o = CURRENT.with(|c| {
        let mut c = c.borrow_mut();
        let o = c.get_or_insert_with(|| Options::load(&options_path()));
        f(o);
        o.clone()
    });
    let _ = o.save(&options_path());
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(s: &str) -> PathBuf {
        if cfg!(windows) { PathBuf::from(format!("C:\\{s}")) } else { PathBuf::from(format!("/{s}")) }
    }

    #[test]
    fn round_trips_through_text() {
        let o = Options {
            jpeg: 3,
            png: 2,
            min_saving: 3,
            tight_disk: true,
            exclude: vec![abs("a b"), abs("c")],
            vmaf: 2,
            video_mode: 4,
            video_smaller: true,
            lower_fps: true,
            expert_crf: 24,
            expert_speed: 7,
            expert_audio: 2,
        };
        assert_eq!(Options::from_text(&o.to_text()), o);
        assert_eq!(o.expert_video(false), None);
        assert_eq!(
            o.expert_video(true),
            Some(ExpertVideo { crf: 24, speed: 7, audio_kbps: 192 })
        );
        assert_eq!(o.video(false).tuning.quality, Quality::Smaller);
        assert_eq!(o.video(true).tuning.quality, Quality::Fixed(24));
        assert!(!Options::default().video(false).tuning.lower_fps, "the frame rate stays unless asked");
    }

    #[test]
    fn bad_or_missing_values_fall_back_to_defaults() {
        let o = Options::from_text("jpeg=99\npng=x\nnonsense\nmin_saving=-1\nwof_age=4\nkeep_rule=2\n=\n");
        let d = Options::default();
        assert_eq!(o, d, "bad values and lines of removed options are ignored");
        assert_eq!(Options::from_text(""), d);
        assert_eq!(Options::from_text("vmaf=7").vmaf, 0);
        assert_eq!(Options::from_text("vmaf=1").vmaf_min(), Some(93.0));
        assert_eq!(d.vmaf_min(), None);
    }

    #[test]
    fn choices_map_to_engine_settings() {
        let o = Options { jpeg: 0, png: 0, min_saving: 0, ..Options::default() };
        assert!((o.min_saving() - 0.0).abs() < 1e-9);
        let mut o = Options::default();
        assert_eq!(o.jpeg_shrinker().target_quality, 82);
        assert!((o.min_saving() - 0.10).abs() < 1e-9);
        assert_eq!(o.png_shrinker().level, 2);
        o.jpeg = 3;
        assert!(!o.jpeg_shrinker().allow_lossy && !o.jpeg_lossy());
        o.jpeg = 1;
        let j = o.jpeg_shrinker();
        assert!(j.target_quality < j.max_skip_quality && j.allow_lossy);
    }

    /// The absolute folders with these names, as one text and as paths.
    fn listed(text: &str, names: &[&str]) -> (String, Vec<PathBuf>) {
        let root = abs("").display().to_string();
        (text.replace('@', &root), names.iter().map(|n| abs(n)).collect())
    }

    fn check(text: &str, names: &[&str]) {
        let (text, want) = listed(text, names);
        assert_eq!(parse_folders(&text), want, "{text}");
        // Saved and read again, as often as you like.
        assert_eq!(parse_folders(&folders_text(&want)), want, "{text} saved");
    }

    #[test]
    fn left_out_folders_in_quotes_are_one_each() {
        check("\"@A\"; \"@B\"", &["A", "B"]);
        check("\"@A\";\"@B; 2024\" ;@C", &["A", "B; 2024", "C"]);
        check("\"@A; @B\"", &["A", "B"]);
        check("@A; \"@B", &["A", "B"]);
        check("\"@A; B", &["A; B", "A"]);
    }

    #[test]
    fn left_out_folders_can_be_separated_in_every_way() {
        check("@A|@B\r\n@C ; @D|\"@E; 1\"\n@F", &["A", "B", "C", "D", "E; 1", "F"]);
        check("@A; 1|@B", &["A; 1", "A", "B"]);
    }

    #[test]
    fn a_list_of_an_older_version_still_leaves_out_all_it_did() {
        let old = |text: &str| -> Vec<PathBuf> {
            let parts = text.split([';', '|', '\n', '\r']).map(|p| PathBuf::from(p.trim().trim_matches('"')));
            parts.filter(|p| p.is_absolute()).collect()
        };
        // Also when a folder with the whole name is there.
        let tmp = tempfile::tempdir().unwrap();
        let whole = tmp.path().join("Photos; old stuff");
        std::fs::create_dir(&whole).unwrap();
        // As an older version wrote it.
        let o = Options::from_text(&format!("exclude={}\n", whole.display()));
        assert!(o.is_excluded(&whole.join("f.png")));
        assert!(o.is_excluded(&tmp.path().join("Photos").join("f.png")));
        // Every list of up to five of these pieces.
        let pieces = ["@A", "@B b", "c", ";", "; ", "|"];
        let mut texts = vec![String::new()];
        let mut from = 0;
        for _ in 0..5 {
            let end = texts.len();
            for t in from..end {
                texts.extend(pieces.map(|p| format!("{}{p}", texts[t])));
            }
            from = end;
        }
        for text in texts {
            let (text, _) = listed(&text, &[]);
            let now = parse_folders(&text);
            assert!(old(&text).iter().all(|p| now.contains(p)), "{text}: {now:?}");
            assert_eq!(parse_folders(&folders_text(&now)), now, "{text} saved");
        }
    }

    #[test]
    fn left_out_folders_are_the_same_after_saving() {
        for names in [&["Photos; 2024", "c"][..], &["a;"], &["a;b;c", "a", ";x"], &["1; all drives", "x y"]] {
            let o = Options { exclude: names.iter().map(|n| abs(n)).collect(), ..Options::default() };
            assert_eq!(parse_folders(&folders_text(&o.exclude)), o.exclude);
            assert_eq!(Options::from_text(&o.to_text()).exclude, o.exclude);
        }
    }

    #[test]
    fn folder_lists_keep_absolute_paths_only() {
        let text = format!("{} ; relative\\x;\"{}\" ;;{}", abs("A").display(), abs("B").display(), abs("A").display());
        // "A ; relative\\x" could be one name.
        let first = PathBuf::from(format!("{} ; relative\\x", abs("A").display()));
        assert_eq!(parse_folders(&text), vec![first, abs("A"), abs("B")]);
        let o = Options { exclude: vec![abs("Skip")], ..Options::default() };
        assert!(o.is_excluded(&abs("Skip").join("f.png")));
        assert!(!o.is_excluded(&abs("Skipped").join("f.png")));
        let here = std::env::current_dir().unwrap();
        let o = Options { exclude: vec![here.join("Skip")], ..Options::default() };
        assert!(o.is_excluded(Path::new("Skip").join("f.png").as_path()), "a path from the folder LostByte was started in");
        assert!(o.is_excluded(Path::new(".").join("Skip").as_path()));
        assert!(!o.is_excluded(Path::new("Other").join("f.png").as_path()));
    }

    #[test]
    fn saves_and_loads_atomically() {
        let dir = std::env::temp_dir().join(format!("lostbyte-options-{}", std::process::id()));
        let path = dir.join("options.txt");
        let o = Options { jpeg: 2, tight_disk: true, ..Options::default() };
        o.save(&path).unwrap();
        assert_eq!(Options::load(&path), o);
        assert!(!path.with_extension("txt.tmp").exists());
        assert_eq!(Options::load(&dir.join("missing.txt")), Options::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v010_min_saving_indices_and_reads_schema_2_pct() {
        assert_eq!(Options::from_text("min_saving=0\n").min_saving, 1); // 5%
        assert_eq!(Options::from_text("min_saving=1\n").min_saving, 2); // 10%
        assert_eq!(Options::from_text("min_saving=2\n").min_saving, 3); // 20%
        assert_eq!(Options::from_text("min_saving=3\n").min_saving, 4); // 30%
        assert_eq!(Options::from_text("schema=2\nmin_saving_pct=0\n").min_saving, 0); // Any
        assert_eq!(Options::from_text("schema=2\nmin_saving=0\n").min_saving, 0);
        assert_eq!(Options::from_text("schema=2\nmin_saving_pct=10\n").min_saving, 2);
        assert_eq!(Options::from_text("schema=2\nmin_saving_pct=12\n").min_saving, 2); // nearest
    }
}
