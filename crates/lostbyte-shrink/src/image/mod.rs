//! Image shrinkers: lossless PNG optimization (oxipng) and JPEG re-encode or lossless
//! progressive transcode (mozjpeg). See `FOLDER.md` for the file map.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::{Shrinker, Skip};

#[cfg(feature = "jpeg")]
pub mod jpeg;
pub mod png;

#[cfg(feature = "jpeg")]
pub use self::jpeg::JpegShrinker;
pub use self::png::PngShrinker;

/// All image shrinkers with their default settings.
pub fn shrinkers() -> Vec<Box<dyn Shrinker>> {
    vec![
        Box::new(PngShrinker::default()),
        #[cfg(feature = "jpeg")]
        Box::new(JpegShrinker::default()),
    ]
}

/// Lowercased extension of `path`, if any.
pub(crate) fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// Writes `bytes` to `output` and flushes it to disk. Removes a partial file on failure.
pub(crate) fn write_output(output: &Path, bytes: &[u8]) -> Result<(), Skip> {
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(output)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    result.map_err(|e| {
        let _ = fs::remove_file(output);
        Skip::Failed(format!("writing {}: {e}", output.display()))
    })
}

/// Reads the whole input, mapping errors to `Skip::Failed`.
pub(crate) fn read_input(input: &Path) -> Result<Vec<u8>, Skip> {
    fs::read(input).map_err(|e| Skip::Failed(format!("reading {}: {e}", input.display())))
}
