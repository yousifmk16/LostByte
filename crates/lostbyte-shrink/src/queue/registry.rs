//! Which shrinker handles which file, and the quick "what would we save" plan.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use crate::Shrinker;
use crate::image::PngShrinker;
#[cfg(feature = "jpeg")]
use crate::image::JpegShrinker;
use crate::video::{VideoConfig, VideoShrinker};

/// What the queue will do to one file.
#[derive(Clone)]
pub enum Action {
    /// Write a smaller copy with this shrinker and swap it in through `pipeline::run`.
    Shrink(Arc<dyn Shrinker>),
    /// Re-encode a video. Kept apart from [`Action::Shrink`] because the queue runs videos one
    /// at a time, reports their progress and can cancel the running encode.
    Video(Arc<VideoShrinker>),
}

impl Action {
    /// Short label for the UI, e.g. "png (oxipng)".
    pub fn label(&self) -> String {
        match self {
            Action::Shrink(s) => s.name().to_string(),
            Action::Video(v) => format!("{} – {}", v.name(), v.config().preset.label()),
        }
    }

    /// Video jobs run on their own single worker (encoders are already multi-threaded).
    pub fn is_video(&self) -> bool {
        matches!(self, Action::Video(_))
    }

    /// Expected output size as a fraction of the input.
    pub fn estimate_ratio(&self, path: &Path) -> f64 {
        let r = match self {
            Action::Shrink(s) => s.estimate_ratio(path),
            Action::Video(v) => v.estimate_ratio(path),
        };
        if r.is_finite() { r.clamp(0.0, 1.0) } else { 1.0 }
    }
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Action({})", self.label())
    }
}

/// Whether a shrinker's result loses information, as far as can be told before running it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lossy {
    Never,
    Always,
    /// Lossy when `estimate_ratio` is below this (JPEG: re-encode ≈ 0.7, lossless ≈ 0.93).
    WhenRatioBelow(f64),
}

struct Registered {
    shrinker: Arc<dyn Shrinker>,
    lossy: Lossy,
}

/// The shrinkers the queue may use, tried in the order they were added; then video.
pub struct Registry {
    shrinkers: Vec<Registered>,
    video: Option<Arc<VideoShrinker>>,
}

impl Default for Registry {
    /// PNG, JPEG, PDF and video ("Keep quality").
    fn default() -> Self {
        Registry::with_defaults(VideoConfig::default())
    }
}

impl Registry {
    /// No shrinkers at all; add them with [`Registry::add`].
    pub fn empty() -> Registry {
        Registry { shrinkers: Vec::new(), video: None }
    }

    /// The default shrinkers, with `video` as the video settings (preset, ffmpeg path...).
    pub fn with_defaults(video: VideoConfig) -> Registry {
        let mut r = Registry::empty();
        register_defaults(&mut r);
        r.set_video(Some(video));
        r
    }

    /// Adds a shrinker; it is tried after the ones already added.
    pub fn add(&mut self, shrinker: Arc<dyn Shrinker>, lossy: Lossy) -> &mut Self {
        self.shrinkers.push(Registered { shrinker, lossy });
        self
    }

    /// Video settings, or `None` to leave videos alone.
    pub fn set_video(&mut self, config: Option<VideoConfig>) -> &mut Self {
        self.video = config.map(|c| Arc::new(VideoShrinker::new(c)));
        self
    }

    /// Whether ffmpeg/ffprobe were found, so videos can be shrunk.
    pub fn video_available(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.tools().is_some())
    }

    /// The action for `path`, by extension. `None`: nothing useful to do (no shrinker takes it,
    /// or a video without ffmpeg).
    pub fn pick(&self, path: &Path) -> Option<Action> {
        if let Some(r) = self.shrinkers.iter().find(|r| r.shrinker.accepts(path)) {
            return Some(Action::Shrink(Arc::clone(&r.shrinker)));
        }
        if let Some(v) = &self.video
            && v.accepts(path)
        {
            return v.tools().is_some().then(|| Action::Video(Arc::clone(v)));
        }
        None
    }

    fn lossy(&self, action: &Action, ratio: f64) -> bool {
        match action {
            Action::Video(_) => true,
            Action::Shrink(s) => {
                let hint = self
                    .shrinkers
                    .iter()
                    .find(|r| Arc::ptr_eq(&r.shrinker, s))
                    .map_or(Lossy::Always, |r| r.lossy);
                match hint {
                    Lossy::Never => false,
                    Lossy::Always => true,
                    Lossy::WhenRatioBelow(t) => ratio < t,
                }
            }
        }
    }

    /// Plans `paths` in parallel: picks an action and estimates the saving for each regular,
    /// non-empty file. Nothing is encoded (video runs ffprobe, ≈ 50 ms a file). Paths with no
    /// action are left out; the order of the rest is kept.
    pub fn plan<P: AsRef<Path> + Sync>(&self, paths: &[P]) -> Vec<PlannedJob> {
        paths
            .par_iter()
            .filter_map(|p| {
                let path = p.as_ref();
                let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
                if crate::is_protected_str(&abs) {
                    return None;
                }
                let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file() && m.len() > 0)?;
                if crate::pipeline::meta::unsafe_to_read(&meta).is_some() {
                    return None;
                }
                if crate::pipeline::has_symlink_ancestor_strict(&abs) || crate::is_protected_path(path) {
                    return None;
                }
                let action = self.pick(path)?;
                let size = meta.len();
                let ratio = action.estimate_ratio(path);
                let estimated_saving = ((size as f64) * (1.0 - ratio)).round() as u64;
                Some(PlannedJob {
                    path: path.to_path_buf(),
                    size,
                    label: action.label(),
                    lossy: self.lossy(&action, ratio),
                    estimated_ratio: ratio,
                    estimated_saving,
                    action,
                    tag: String::new(),
                })
            })
            .collect()
    }
}

/// Registers the default shrinkers. Adding a new file type is one line here.
fn register_defaults(r: &mut Registry) {
    r.add(Arc::new(PngShrinker::default()), Lossy::Never);
    #[cfg(feature = "jpeg")]
    r.add(Arc::new(JpegShrinker::default()), Lossy::WhenRatioBelow(0.9));
    // Lossless PDF repack (qpdf, lopdf fallback). The lossy image mode is opt-in.
    r.add(Arc::new(crate::pdf::PdfShrinker::lossless()), Lossy::Never);
}

/// One file the queue can work on, with what it is expected to save.
#[derive(Debug, Clone)]
pub struct PlannedJob {
    pub path: PathBuf,
    /// Size in bytes when planned.
    pub size: u64,
    pub action: Action,
    /// [`Action::label`], precomputed for the UI.
    pub label: String,
    /// The result may lose information (the original stays in the Recycle Bin until confirmed).
    pub lossy: bool,
    /// Expected output size as a fraction of `size`.
    pub estimated_ratio: f64,
    /// `size × (1 − estimated_ratio)`.
    pub estimated_saving: u64,
    /// The caller's own note on how to rebuild `action`, kept in the saved run
    /// ([`super::SavedRun`]) so a stopped run can be resumed after a restart.
    pub tag: String,
}
