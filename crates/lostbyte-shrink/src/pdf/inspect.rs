//! Loading a PDF with lopdf and the checks that decide whether it may be rewritten at all:
//! encryption, digital signatures (any rewrite breaks them), PDF/A, damaged xref tables.

use lopdf::xref::XrefEntry;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use crate::Skip;

/// What [`inspect`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfInfo {
    pub pages: usize,
    pub encrypted: bool,
    /// Has a signature value (`/ByteRange`, `/Type /Sig`, `/DocTimeStamp`), signature flags,
    /// or usage-rights/DocMDP permissions.
    pub signed: bool,
    /// XMP metadata declares PDF/A conformance (`pdfaid:part`).
    pub pdfa: bool,
    /// lopdf had to repair the cross-reference table to read the file.
    pub damaged: bool,
    /// An object the document uses that is in the file and could not be read.
    pub unreadable: Option<ObjectId>,
}

impl PdfInfo {
    /// Why the file must be left alone, if it must.
    pub fn refuse_reason(&self) -> Option<String> {
        if self.encrypted {
            Some("encrypted PDF".into())
        } else if self.signed {
            Some("digitally signed PDF (a rewrite would break the signature)".into())
        } else if self.pdfa {
            Some("PDF/A archival file; left untouched".into())
        } else if self.damaged {
            Some("damaged PDF (cross-reference table needed repair)".into())
        } else {
            self.unreadable.map(|(n, _)| format!("damaged PDF (part {n} of it cannot be read)"))
        }
    }
}

/// Parses `bytes`. An encrypted file whose password is unknown is reported as `NotWorthIt`.
pub fn load(bytes: &[u8]) -> Result<Document, Skip> {
    if !bytes.starts_with(b"%PDF-")
        && !bytes[..bytes.len().min(1024)]
            .windows(5)
            .any(|w| w == b"%PDF-")
    {
        return Err(Skip::Failed("not a PDF (no %PDF- header)".into()));
    }
    Document::load_mem(bytes).map_err(|e| {
        if contains(bytes, b"/Encrypt") {
            Skip::NotWorthIt("encrypted PDF".into())
        } else {
            Skip::Failed(format!("cannot parse PDF: {e}"))
        }
    })
}

/// Checks a loaded document; `raw` is the file it came from.
pub fn inspect(doc: &Document, raw: &[u8]) -> PdfInfo {
    PdfInfo {
        pages: doc.get_pages().len(),
        encrypted: doc.is_encrypted() || doc.was_encrypted(),
        signed: is_signed(doc, raw),
        pdfa: is_pdfa(doc),
        damaged: doc.xref_recovery.is_some(),
        unreadable: unreadable_object(doc),
    }
}

/// An object that `doc` refers to and that its file lists, but that lopdf could not read. lopdf
/// leaves such objects out (or a stream's data) and only logs it, so a page would lose its text
/// or a font without any error. A reference to an object no table lists is a plain null.
pub(crate) fn unreadable_object(doc: &Document) -> Option<ObjectId> {
    let listed = |id: &ObjectId| matches!(doc.reference_table.get(id.0), Some(XrefEntry::Normal { .. } | XrefEntry::Compressed { .. }));
    // A stream still at its place in the file: its length could not be read, nor its data.
    let no_data = |s: &Stream| {
        let length = s.dict.get(b"Length").and_then(|l| doc.dereference(l)).and_then(|(_, l)| l.as_i64());
        s.start_position.is_some() && s.content.is_empty() && length.ok() != Some(0)
    };
    if let Some((id, _)) = doc.objects.iter().find(|(_, o)| o.as_stream().is_ok_and(no_data)) {
        return Some(*id);
    }
    let mut open: Vec<&Object> = doc.trailer.iter().map(|(_, v)| v).chain(doc.objects.values()).collect();
    while let Some(o) = open.pop() {
        match o {
            Object::Reference(to) if !doc.objects.contains_key(to) && listed(to) => return Some(*to),
            Object::Array(items) => open.extend(items),
            Object::Dictionary(d) => open.extend(d.iter().map(|(_, v)| v)),
            Object::Stream(s) => open.extend(s.dict.iter().map(|(_, v)| v)),
            _ => {}
        }
    }
    None
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn is_signed(doc: &Document, raw: &[u8]) -> bool {
    // Signature dictionaries outside object streams are visible in the raw bytes.
    if contains(raw, b"/ByteRange") {
        return true;
    }
    if let Ok(catalog) = doc.catalog() {
        // Usage rights (Reader-extended forms) and certification signatures.
        if catalog.has(b"Perms") {
            return true;
        }
        if let Some(form) = deref_dict(doc, catalog.get(b"AcroForm").ok())
            && let Ok(flags) = form.get(b"SigFlags").and_then(Object::as_i64)
            && flags & 1 != 0
        {
            return true;
        }
    }
    doc.objects.values().any(|o| {
        let dict = match o {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => return false,
        };
        dict.has(b"ByteRange") || dict.has_type(b"Sig") || dict.has_type(b"DocTimeStamp")
    })
}

fn is_pdfa(doc: &Document) -> bool {
    let Ok(catalog) = doc.catalog() else {
        return false;
    };
    let Ok(id) = catalog.get(b"Metadata").and_then(Object::as_reference) else {
        return false;
    };
    let Ok(Object::Stream(s)) = doc.get_object(id) else {
        return false;
    };
    let Ok(xmp) = s.decompressed_content_with_limit(16 << 20) else {
        return false;
    };
    contains(&xmp, b"pdfaid:part") || contains(&xmp, b"http://www.aiim.org/pdfa/ns/id/")
}

/// Resolves an optional object that is a dictionary or a reference to one.
pub(crate) fn deref_dict<'a>(doc: &'a Document, obj: Option<&'a Object>) -> Option<&'a Dictionary> {
    match obj? {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    }
}

/// For each page, the image XObjects its resources name: (name, width, height), sorted by name.
fn page_image_dims(doc: &Document) -> Vec<Vec<(Vec<u8>, i64, i64)>> {
    doc.get_pages()
        .values()
        .map(|&page| {
            let Some(xobjects) = super::placement::page_resources(doc, page)
                .and_then(|r| deref_dict(doc, r.get(b"XObject").ok()))
            else {
                return Vec::new();
            };
            let mut imgs: Vec<(Vec<u8>, i64, i64)> = xobjects
                .iter()
                .filter_map(|(name, v)| {
                    let s = doc
                        .get_object(v.as_reference().ok()?)
                        .ok()?
                        .as_stream()
                        .ok()?;
                    if s.dict.get(b"Subtype").and_then(Object::as_name).ok()? != b"Image" {
                        return None;
                    }
                    let w = s.dict.get(b"Width").and_then(Object::as_i64).ok()?.max(1);
                    let h = s.dict.get(b"Height").and_then(Object::as_i64).ok()?.max(1);
                    Some((name.clone(), w, h))
                })
                .collect();
            imgs.sort_by(|a, b| a.0.cmp(&b.0));
            imgs
        })
        .collect()
}

/// Checks that every page still has the same drawing commands, which hold its text.
pub fn compare_page_contents(a: &Document, b: &Document) -> Result<(), String> {
    for ((n, pa), pb) in a.get_pages().iter().zip(b.get_pages().values()) {
        if a.get_page_content(*pa) != b.get_page_content(*pb) {
            return Err(format!("page {n}: the text or drawing changed"));
        }
    }
    Ok(())
}

/// Compares the image XObjects of two documents: same names per page, aspect ratio within 2 %
/// (or 1.5 pixels of integer rounding on narrow strips).
pub fn compare_page_images(a: &Document, b: &Document) -> Result<(), String> {
    for (n, (pa, pb)) in page_image_dims(a).iter().zip(page_image_dims(b).iter()).enumerate() {
        if pa.len() != pb.len() {
            return Err(format!(
                "page {}: image count changed: {} → {}",
                n + 1,
                pa.len(),
                pb.len()
            ));
        }
        for ((na, wa, ha), (nb, wb, hb)) in pa.iter().zip(pb) {
            if na != nb {
                return Err(format!("page {}: image names differ", n + 1));
            }
            let ra = *wa as f64 / *ha as f64;
            let rb = *wb as f64 / *hb as f64;
            let tol = 0.02_f64.max(1.5 / (*wb).min(*hb).max(1) as f64);
            if (ra / rb - 1.0).abs() > tol {
                return Err(format!(
                    "page {}: image aspect ratio changed: {ra:.3} → {rb:.3}",
                    n + 1
                ));
            }
        }
    }
    Ok(())
}
