//! Lossless repack: qpdf when available (object streams, Flate recompressed at level 9),
//! otherwise lopdf (compresses unfiltered streams, writes object and xref streams).

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use lopdf::{Document, SaveOptions};

use super::inspect;
use super::qpdf::Qpdf;
use crate::Skip;

/// Repacks the unmodified file `input` (whose contents are `bytes`) into `output`.
pub fn repack_file(
    qpdf: Option<&Qpdf>,
    input: &Path,
    bytes: &[u8],
    output: &Path,
) -> Result<(), Skip> {
    match qpdf {
        Some(q) => q.optimize(input, output).map_err(Skip::Failed),
        None => {
            let mut doc = inspect::load(bytes)?;
            save_with_lopdf(&mut doc, output)
        }
    }
}

/// Writes a modified `doc` to `output`, repacked.
pub fn repack_document(qpdf: Option<&Qpdf>, doc: &mut Document, output: &Path) -> Result<(), Skip> {
    let Some(q) = qpdf else {
        return save_with_lopdf(doc, output);
    };
    struct StageGuard(PathBuf);
    impl Drop for StageGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let stage = stage_path(output);
    let _ = fs::remove_file(&stage);
    let _guard = StageGuard(stage.clone());
    save_plain(doc, &stage).and_then(|()| q.optimize(&stage, output).map_err(Skip::Failed))
}

/// lopdf-only repack: compresses unfiltered streams and writes object + xref streams.
pub fn save_with_lopdf(doc: &mut Document, output: &Path) -> Result<(), Skip> {
    doc.compress();
    let options = SaveOptions::builder()
        .use_object_streams(true)
        .use_xref_streams(true)
        .compression_level(9)
        .build();
    write_doc(output, |w| doc.save_with_options(w, options))
}

/// Plain lopdf save (input for qpdf).
fn save_plain(doc: &mut Document, output: &Path) -> Result<(), Skip> {
    write_doc(output, |w| doc.save_to(w))
}

fn write_doc(
    output: &Path,
    save: impl FnOnce(&mut BufWriter<File>) -> std::io::Result<()>,
) -> Result<(), Skip> {
    let result = (|| -> Result<(), String> {
        let file = File::create(output).map_err(|e| e.to_string())?;
        let mut w = BufWriter::new(file);
        save(&mut w).map_err(|e| e.to_string())?;
        let file = w.into_inner().map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())
    })();
    result.map_err(|e| {
        let _ = fs::remove_file(output);
        Skip::Failed(format!("writing {}: {e}", output.display()))
    })
}

/// Intermediate file next to `output`, removed after qpdf has read it.
fn stage_path(output: &Path) -> PathBuf {
    let mut name = output
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".stage");
    output.with_file_name(name)
}
