//! PDF shrinker. Two modes:
//!
//! - [`PdfMode::Lossless`]: repacks the file with the qpdf sidecar (object streams, every Flate
//!   stream recompressed at level 9). Without qpdf it falls back to lopdf's own stream
//!   compression and object streams. Nothing visible changes.
//! - [`PdfMode::Images`]: rewrites embedded images with lopdf (downsamples those shown above
//!   `max_dpi`, re-encodes DCT/Flate images as JPEG when that is clearly smaller), then repacks
//!   like the lossless mode. Lossy.
//!
//! Encrypted, signed, PDF/A and damaged files are skipped. See `FOLDER.md` for the file map.

pub mod codec;
pub mod images;
pub mod inspect;
pub mod lossless;
pub mod placement;
pub mod qpdf;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use lopdf::Document;

use crate::{Candidate, Shrinker, Skip};

pub use images::ImageStats;
pub use inspect::{PdfInfo, inspect};
pub use qpdf::Qpdf;

/// What [`PdfShrinker`] does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PdfMode {
    /// Lossless repack only.
    Lossless,
    /// Downsample images shown above `max_dpi` and re-encode them as JPEG at `quality`
    /// (1..=100), then repack.
    Images { max_dpi: f64, quality: u8 },
}

impl PdfMode {
    /// The usual lossy settings: 150 dpi, JPEG quality 80.
    pub const IMAGES_DEFAULT: PdfMode = PdfMode::Images {
        max_dpi: 150.0,
        quality: 80,
    };
}

/// Settings for [`PdfShrinker`].
#[derive(Debug, Clone)]
pub struct PdfConfig {
    pub mode: PdfMode,
    /// Folder holding qpdf (or qpdf's own path), tried after the app's folder.
    pub qpdf_path: Option<PathBuf>,
    /// Use qpdf when it is found. When false (or qpdf is missing), lopdf repacks the file.
    pub use_qpdf: bool,
}

impl Default for PdfConfig {
    fn default() -> Self {
        PdfConfig {
            mode: PdfMode::Lossless,
            qpdf_path: None,
            use_qpdf: true,
        }
    }
}

/// The PDF [`Shrinker`].
pub struct PdfShrinker {
    config: PdfConfig,
    qpdf: OnceLock<Option<Qpdf>>,
}

impl Default for PdfShrinker {
    fn default() -> Self {
        Self::new(PdfConfig::default())
    }
}

impl PdfShrinker {
    pub fn new(config: PdfConfig) -> Self {
        PdfShrinker {
            config,
            qpdf: OnceLock::new(),
        }
    }

    /// A lossless shrinker with default settings.
    pub fn lossless() -> Self {
        Self::default()
    }

    /// An image-rewriting shrinker with the given settings.
    pub fn images(max_dpi: f64, quality: u8) -> Self {
        Self::new(PdfConfig {
            mode: PdfMode::Images { max_dpi, quality },
            ..PdfConfig::default()
        })
    }

    pub fn config(&self) -> &PdfConfig {
        &self.config
    }

    /// The located qpdf, found once and cached; `None` when disabled or missing.
    pub fn qpdf(&self) -> Option<&Qpdf> {
        if !self.config.use_qpdf {
            return None;
        }
        self.qpdf
            .get_or_init(|| Qpdf::locate(self.config.qpdf_path.as_deref()))
            .as_ref()
    }

    /// Loads `bytes` and refuses files that must not be rewritten.
    fn load_checked(&self, bytes: &[u8]) -> Result<(Document, PdfInfo), Skip> {
        let doc = inspect::load(bytes)?;
        let info = inspect(&doc, bytes);
        info.refuse_reason()
            .map_or(Ok(()), |r| Err(Skip::NotWorthIt(r)))?;
        Ok((doc, info))
    }

    fn shrink_inner(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let bytes = fs::read(input)
            .map_err(|e| Skip::Failed(format!("reading {}: {e}", input.display())))?;
        let (mut doc, _info) = self.load_checked(&bytes)?;
        let in_len = bytes.len() as u64;

        let lossy = match self.config.mode {
            PdfMode::Lossless => {
                match self.qpdf() {
                    Some(q) => {
                        drop(doc);
                        q.optimize(input, output).map_err(Skip::Failed)?;
                    }
                    None => lossless::save_with_lopdf(&mut doc, output)?,
                }
                false
            }
            PdfMode::Images { max_dpi, quality } => {
                let stats = images::rewrite_images(&mut doc, max_dpi, quality);
                if stats.changed() == 0 {
                    match self.qpdf() {
                        Some(q) => {
                            drop(doc);
                            q.optimize(input, output).map_err(Skip::Failed)?;
                        }
                        None => lossless::save_with_lopdf(&mut doc, output)?,
                    }
                    false
                } else {
                    lossless::repack_document(self.qpdf(), &mut doc, output)?;
                    true
                }
            }
        };

        let out_len = fs::metadata(output).map(|m| m.len()).unwrap_or(u64::MAX);
        if out_len >= in_len {
            let _ = fs::remove_file(output);
            return Err(Skip::NotWorthIt(format!(
                "rewrite was not smaller ({out_len} vs {in_len} bytes)"
            )));
        }
        Ok(Candidate {
            output: output.to_path_buf(),
            lossy,
            target_extension: None,
        })
    }

    /// Checks `candidate`: it parses, is not encrypted, has the same number of pages as
    /// `original`, the same drawing commands and images on each page (same aspect ratio), and (when qpdf is
    /// available) passes `qpdf --check`.
    pub fn verify_files(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        let a = fs::read(original).map_err(|e| format!("reading original: {e}"))?;
        let b = fs::read(candidate).map_err(|e| format!("reading candidate: {e}"))?;
        let da = inspect::load(&a).map_err(|e| format!("original: {e}"))?;
        let db = inspect::load(&b).map_err(|e| format!("output unreadable: {e}"))?;
        if db.xref_recovery.is_some() {
            return Err("output has a damaged cross-reference table".into());
        }
        if db.is_encrypted() {
            return Err("output is encrypted".into());
        }
        let (pa, pb) = (da.get_pages().len(), db.get_pages().len());
        if pa != pb {
            return Err(format!("page count changed: {pa} → {pb}"));
        }
        if let Some((n, _)) = inspect::unreadable_object(&db) {
            return Err(format!("part {n} of the output cannot be read"));
        }
        inspect::compare_page_contents(&da, &db)?;
        inspect::compare_page_images(&da, &db)?;
        if let Some(q) = self.qpdf() {
            q.check(candidate)?;
        }
        Ok(())
    }
}

impl Shrinker for PdfShrinker {
    fn name(&self) -> &'static str {
        match self.config.mode {
            PdfMode::Lossless => "pdf (lossless)",
            PdfMode::Images { .. } => "pdf (images)",
        }
    }

    fn accepts(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
    }

    fn estimate_ratio(&self, _path: &Path) -> f64 {
        match self.config.mode {
            PdfMode::Lossless => 0.9,
            PdfMode::Images { .. } => 0.6,
        }
    }

    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let result = self.shrink_inner(input, output);
        if result.is_err() {
            let _ = fs::remove_file(output);
        }
        result
    }

    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        self.verify_files(original, candidate)
    }
}
