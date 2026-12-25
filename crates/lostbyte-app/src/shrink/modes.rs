//! Encode, Compress and Encode + compress: what the right-click menu offers for picked files,
//! and which shrinker each file gets. Every mode still runs through the engine queue and
//! `pipeline::run`, so free-space checks, the change log and undo all apply.
//!
//! - Encode: lossy re-encode. Videos with the Shrink page's preset, JPEG re-encoded by
//!   mozjpeg, PDF images downsampled.
//! - Compress: lossless. PNG through oxipng, JPEG lossless transcode, PDF repack.
//! - Both: the encode, then the lossless pass on its result. mozjpeg output and the PDF
//!   image rewrite are already packed losslessly, so one shrinker covers both steps; PNG
//!   (no encode) gets the lossless pass and video (no lossless pass) the encode.

use std::path::Path;
use std::sync::Arc;

use lostbyte_shrink::Shrinker;
use lostbyte_shrink::image::{JpegShrinker, PngShrinker};
use lostbyte_shrink::pdf::{PdfMode, PdfShrinker};
use lostbyte_shrink::video::{Preset, VideoConfig, VideoShrinker};

use super::options::Options;
use super::plan::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Encode,
    Compress,
    Both,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Encode, Mode::Compress, Mode::Both];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Encode => "Encode",
            Mode::Compress => "Compress",
            Mode::Both => "Encode + compress",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Mode::Encode => "encode",
            Mode::Compress => "compress",
            Mode::Both => "both",
        }
    }

    pub fn from_id(id: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.id() == id)
    }

    /// Whether files of `kind` can go through this mode.
    pub fn applies(self, kind: Kind) -> bool {
        match self {
            Mode::Encode => matches!(kind, Kind::Video | Kind::Jpeg | Kind::Pdf),
            Mode::Compress => matches!(kind, Kind::Jpeg | Kind::Png | Kind::Pdf),
            Mode::Both => true,
        }
    }

    pub fn lossy(self, kind: Kind) -> bool {
        !matches!((self, kind), (_, Kind::Png) | (Mode::Compress, _))
    }
}

/// The menu's modes for picked files of these kinds. "Both" only shows when it differs from
/// the other two: some file can be encoded and some (maybe another) compressed.
pub fn menu_modes(kinds: &[Kind]) -> Vec<Mode> {
    let any = |m: Mode| kinds.iter().any(|&k| m.applies(k));
    let mut out = Vec::new();
    if any(Mode::Encode) {
        out.push(Mode::Encode);
    }
    if any(Mode::Compress) {
        out.push(Mode::Compress);
    }
    if out.len() == 2 {
        out.push(Mode::Both);
    }
    out
}

/// Shrink-page kind of a file by its extension, or `None` for files no shrinker takes.
pub fn kind_of(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if lostbyte_shrink::video::presets::VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        return Some(Kind::Video);
    }
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => Some(Kind::Jpeg),
        "png" => Some(Kind::Png),
        "pdf" => Some(Kind::Pdf),
        _ => None,
    }
}

/// The JPEG shrinker for `mode`, keeping the page's quality setting.
pub fn jpeg(mode: Mode, opts: &Options) -> JpegShrinker {
    let mut j = opts.jpeg_shrinker();
    match mode {
        Mode::Encode => {
            j.allow_lossy = true;
            j.allow_lossless = false;
        }
        Mode::Compress => {
            j.allow_lossy = false;
            j.allow_lossless = true;
        }
        Mode::Both => {
            j.allow_lossy = true;
            j.allow_lossless = true;
        }
    }
    j
}

pub fn pdf(mode: Mode) -> PdfShrinker {
    match mode {
        Mode::Compress => PdfShrinker::lossless(),
        Mode::Encode | Mode::Both => match PdfMode::IMAGES_DEFAULT {
            PdfMode::Images { max_dpi, quality } => PdfShrinker::images(max_dpi, quality),
            PdfMode::Lossless => PdfShrinker::lossless(),
        },
    }
}

pub fn png(opts: &Options) -> PngShrinker {
    opts.png_shrinker()
}

/// The shrinker a file of `kind` gets in `mode` (videos have their own queue action).
pub fn shrinker(kind: Kind, mode: Mode, opts: &Options) -> Option<Arc<dyn Shrinker>> {
    if !mode.applies(kind) {
        return None;
    }
    Some(match kind {
        Kind::Video => return None,
        Kind::Jpeg => Arc::new(jpeg(mode, opts)),
        Kind::Png => Arc::new(png(opts)),
        Kind::Pdf => Arc::new(pdf(mode)),
    })
}

/// Zero-I/O fallback ratio for UI-thread queueing (`start_files`).
pub fn fallback_ratio(kind: Kind, mode: Mode, preset: Preset) -> f64 {
    if !mode.applies(kind) {
        return 1.0;
    }
    let r = match kind {
        Kind::Video => lostbyte_shrink::video::presets::fallback_ratio("", preset, lostbyte_shrink::video::Quality::NearLossless),
        Kind::Jpeg => match mode {
            Mode::Compress => 0.93,
            Mode::Encode | Mode::Both => 0.70,
        },
        Kind::Png | Kind::Pdf => 0.85,
    };
    if r.is_finite() { r.clamp(0.0, 1.0) } else { 1.0 }
}

/// Expected size after `mode`, as a fraction. Reads JPEG headers and, with `probe`, runs
/// ffprobe on videos; call it off the UI thread.
pub fn ratio(kind: Kind, mode: Mode, path: &Path, preset: Preset, opts: &Options, probe: bool) -> f64 {
    if !mode.applies(kind) {
        return 1.0;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if lostbyte_shrink::is_protected_str(&abs) {
        return 1.0;
    }
    if let Ok(m) = std::fs::symlink_metadata(path)
        && (!m.is_file() || lostbyte_shrink::is_unsafe_to_read(&m))
    {
        return 1.0;
    }
    if lostbyte_shrink::is_protected_path(path) {
        return 1.0;
    }
    let r = match kind {
        Kind::Video => VideoShrinker::new(VideoConfig { preset, probe_for_estimate: probe, ..VideoConfig::default() })
            .estimate_ratio(path),
        _ => shrinker(kind, mode, opts).map_or(1.0, |s| s.estimate_ratio(path)),
    };
    if r.is_finite() { r.clamp(0.0, 1.0) } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn kinds_by_extension() {
        assert_eq!(kind_of(Path::new(r"C:\v\clip.MP4")), Some(Kind::Video));
        assert_eq!(kind_of(Path::new("a.jpeg")), Some(Kind::Jpeg));
        assert_eq!(kind_of(Path::new("a.png")), Some(Kind::Png));
        assert_eq!(kind_of(Path::new("doc.PDF")), Some(Kind::Pdf));
        assert_eq!(kind_of(Path::new("notes.txt")), None);
        assert_eq!(kind_of(Path::new("noext")), None);
    }

    #[test]
    fn menu_shows_only_what_applies() {
        assert_eq!(menu_modes(&[Kind::Video]), vec![Mode::Encode]);
        assert_eq!(menu_modes(&[Kind::Png, Kind::Png]), vec![Mode::Compress]);
        assert_eq!(menu_modes(&[Kind::Jpeg]), vec![Mode::Encode, Mode::Compress, Mode::Both]);
        assert_eq!(menu_modes(&[Kind::Video, Kind::Png]), vec![Mode::Encode, Mode::Compress, Mode::Both]);
        assert!(menu_modes(&[]).is_empty());
    }

    #[test]
    fn modes_pick_lossy_or_lossless_shrinkers() {
        let o = Options::default();
        let e = jpeg(Mode::Encode, &o);
        assert!(e.allow_lossy && !e.allow_lossless);
        let c = jpeg(Mode::Compress, &o);
        assert!(!c.allow_lossy && c.allow_lossless);
        assert_eq!(pdf(Mode::Compress).name(), "pdf (lossless)");
        assert_eq!(pdf(Mode::Encode).name(), "pdf (images)");
        assert_eq!(pdf(Mode::Both).name(), "pdf (images)");
        assert!(shrinker(Kind::Png, Mode::Encode, &o).is_none(), "PNG has no lossy encode");
        assert!(shrinker(Kind::Png, Mode::Both, &o).is_some());
        assert!(!Mode::Compress.lossy(Kind::Jpeg) && Mode::Encode.lossy(Kind::Video) && !Mode::Both.lossy(Kind::Png));
        for m in Mode::ALL {
            assert_eq!(Mode::from_id(m.id()), Some(m));
        }
    }

    #[test]
    fn ratios_stay_in_range_and_skip_what_does_not_apply() {
        let o = Options::default();
        let p = PathBuf::from("missing.png");
        assert_eq!(ratio(Kind::Png, Mode::Encode, &p, Preset::KeepQuality, &o, false), 1.0);
        let r = ratio(Kind::Png, Mode::Compress, &p, Preset::KeepQuality, &o, false);
        assert!(r > 0.0 && r <= 1.0);
        let v = ratio(Kind::Video, Mode::Encode, Path::new("x.mp4"), Preset::KeepQuality, &o, false);
        assert!(v > 0.0 && v < 1.0);
    }
}
