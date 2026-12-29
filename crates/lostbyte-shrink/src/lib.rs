//! LostByte shrink engine.
//!
//! Every shrinker only *writes a smaller copy*; it never touches the original. The shared
//! pipeline (`pipeline` module) then verifies the copy, carries over timestamps, skips it if the
//! saving is under the threshold, journals the swap, swaps it in, and moves the original to the
//! Recycle Bin. Keeping that logic in one place is what makes every shrink safe and undoable.
//!
//! Module owners (parallel work):
//! - `pipeline`, `journal`: safe replace pipeline, crash journal
//! - `image`: PNG (oxipng) and JPEG (mozjpeg) shrinkers
//! - `video`: FFmpeg sidecar shrinker (SVT-AV1 + Opus)
//! - `pdf`: qpdf / lopdf PDF shrinker
//! - `queue`: the UI-facing shrink queue (plan, run, pause, cancel, confirm, undo)

use std::path::{Path, PathBuf};

// `image::jpeg` and `pdf::codec` catch what libjpeg says about a damaged photo. With "abort" the
// first such photo would close the whole app, and only in release builds, where no test runs.
#[cfg(panic = "abort")]
compile_error!("lostbyte-shrink needs panic = \"unwind\"");

pub mod cpu;
pub mod image;
pub mod journal;
pub mod pdf;
pub mod pipeline;
pub mod queue;
pub mod video;

/// What a shrinker produced.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The smaller copy, written next to the original (same volume) with a `.lostbyte-tmp`
    /// extension so a crash never leaves it looking like a real file.
    pub output: PathBuf,
    /// Whether the change loses information (re-encode) or not (lossless optimization).
    /// Lossy candidates keep their original in the Recycle Bin until the user confirms.
    pub lossy: bool,
    /// Optional replacement file extension (without leading dot, e.g. `"mp4"` when converting a
    /// legacy `.avi`/`.wmv`/`.ts` container). `None` keeps the original path and name.
    pub target_extension: Option<&'static str>,
}

/// Why a shrinker did not produce a candidate.
#[derive(Debug)]
pub enum Skip {
    /// The file is not a type this shrinker handles, or it is already well compressed.
    NotWorthIt(String),
    /// Something failed; the original is untouched.
    Failed(String),
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::NotWorthIt(s) => write!(f, "skipped: {s}"),
            Skip::Failed(s) => write!(f, "failed: {s}"),
        }
    }
}

/// One way to make a file smaller by writing a new copy.
pub trait Shrinker: Send + Sync {
    /// Short name for logs and the UI, e.g. "png (oxipng)".
    fn name(&self) -> &'static str;
    /// Whether this shrinker wants to try `path` (usually by extension).
    fn accepts(&self, path: &Path) -> bool;
    /// Rough expected output size as a fraction of the input (0.7 = 30% smaller), for the
    /// "estimated saving" column before anything runs.
    fn estimate_ratio(&self, path: &Path) -> f64;
    /// Writes a smaller copy to `output` and returns it. Must not modify `input`.
    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip>;
    /// Checks that `candidate` is a valid, complete replacement for `original`
    /// (decodes fully, same pixel size or duration). Called by the pipeline before swapping.
    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String>;
}

/// The temp path a shrinker should write to for `input`.
pub fn temp_output_for(input: &Path) -> PathBuf {
    let mut name = input.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".lostbyte-tmp");
    input.with_file_name(name)
}

/// The absolute folders of a PATH-style list. Relative entries (`.`, empty, `bin`) are dropped,
/// so a tool is never picked up from the current folder.
pub(crate) fn absolute_search_dirs(var: Option<std::ffi::OsString>) -> Vec<PathBuf> {
    var.iter().flat_map(std::env::split_paths).filter(|d| d.is_absolute()).collect()
}

/// A file path as a child-process argument: absolute, so it can never be read as an option
/// (`-x`) or, for FFmpeg, as a protocol URL (`concat:`, `http:`).
pub(crate) fn path_arg(p: &Path) -> std::ffi::OsString {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).into_os_string()
}

/// Whether `meta` marks a file that must not be read (cloud placeholder or offline file).
pub fn is_unsafe_to_read(meta: &std::fs::Metadata) -> bool {
    pipeline::meta::unsafe_to_read(meta).is_some()
}

/// Folders the engine never changes files in: the Windows folder, the Recycle Bin, System
/// Volume Information and Windows upgrade leftovers.
pub fn is_protected_path(path: &Path) -> bool {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if is_protected_str(&abs) {
        return true;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&abs)
        && pipeline::meta::unsafe_to_read(&meta).is_some()
    {
        if let Some(parent) = abs.parent()
            && let Ok(canon_parent) = std::fs::canonicalize(parent)
        {
            let full = match abs.file_name() {
                Some(name) => canon_parent.join(name),
                None => canon_parent,
            };
            if is_protected_str(&full) {
                return true;
            }
        }
        return false;
    }
    if let Ok(canon) = std::fs::canonicalize(&abs)
        && is_protected_str(&canon)
    {
        return true;
    }
    false
}

pub fn is_protected_str(abs: &Path) -> bool {
    let lower = abs.to_string_lossy().to_lowercase().replace('/', "\\");
    let lower = lower.strip_prefix(r"\\?\").or_else(|| lower.strip_prefix(r"\\.\")).unwrap_or(&lower);
    if cfg!(windows) {
        let windir = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("windir"))
            .map(|w| w.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| r"c:\windows".into());
        let windir = windir.trim_end_matches('\\');
        if !windir.is_empty() && (lower == windir || lower.starts_with(&format!("{windir}\\"))) {
            return true;
        }
    }
    lower
        .split(['\\', '/'])
        .any(|c| matches!(c, "$recycle.bin" | "system volume information" | "$windows.~bt" | "$windows.~ws" | "$winreagent"))
}

#[cfg(test)]
mod protected_tests {
    use super::{absolute_search_dirs, is_protected_path, path_arg};
    use std::path::{Path, PathBuf};

    #[test]
    fn relative_path_entries_are_never_searched() {
        let here = std::env::current_dir().unwrap();
        let var = std::env::join_paths([PathBuf::from("."), PathBuf::from("bin"), here.clone(), PathBuf::from("")]).unwrap();
        assert_eq!(absolute_search_dirs(Some(var)), vec![here]);
        assert!(absolute_search_dirs(None).is_empty());
    }

    #[test]
    fn path_args_cannot_look_like_options_or_urls() {
        for name in ["-y.mp4", "--check.pdf", "concat:a.mp4", "http:x"] {
            let a = path_arg(Path::new(name));
            let s = a.to_string_lossy();
            assert!(Path::new(&a).is_absolute(), "{s}");
            assert!(!s.starts_with('-'), "{s}");
        }
    }

    #[test]
    fn system_folders_are_protected() {
        assert!(is_protected_path(Path::new(r"D:\$Recycle.Bin\S-1-5\x.png")));
        assert!(is_protected_path(Path::new(r"D:\System Volume Information\a.bin")));
        assert!(!is_protected_path(Path::new(r"D:\Photos\a.png")));
        #[cfg(windows)]
        {
            let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            assert!(is_protected_path(&Path::new(&windir).join("Web").join("x.jpg")));
            assert!(!is_protected_path(Path::new(&format!("{windir}Old\\x.jpg"))));
        }
    }
}
