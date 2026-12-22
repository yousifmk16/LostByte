//! Lossy image rewrite inside a loaded PDF: downsamples images drawn above `max_dpi` and
//! re-encodes 8-bit gray/RGB images as JPEG when that is clearly smaller. Only image XObjects
//! whose meaning survives the change are touched: no masks or soft-mask images, no /Decode
//! arrays, no Indexed/CMYK/Lab/Separation colour, no JBIG2/JPX/CCITT data.

use std::collections::HashSet;

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::codec;
use super::placement::{self, Placements};

/// Downsample only when the image is at least this much sharper than `max_dpi`.
const DOWNSAMPLE_THRESHOLD: f64 = 1.25;
/// Images whose stream is smaller than this are left alone.
const MIN_STREAM_BYTES: usize = 4096;
/// Largest image (in pixels) that is decoded.
const MAX_PIXELS: usize = 100_000_000;

/// What [`rewrite_images`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageStats {
    /// Image XObjects in the document.
    pub images: usize,
    /// Images downsampled (and stored as JPEG or Flate).
    pub downsampled: usize,
    /// Images re-encoded as JPEG at their own size.
    pub reencoded: usize,
    /// Stream bytes of the changed images before and after.
    pub bytes_before: u64,
    pub bytes_after: u64,
}

impl ImageStats {
    pub fn changed(&self) -> usize {
        self.downsampled + self.reencoded
    }
}

/// How the image's samples are stored.
#[derive(Clone, Copy)]
enum Source {
    /// Lossless filters only (or none): samples via lopdf.
    Lossless,
    /// A single /DCTDecode with no parameters.
    Jpeg,
}

/// Number of colour components for colour spaces whose meaning does not depend on the
/// encoding: DeviceGray/RGB, CalGray/RGB, ICCBased with N 1 or 3.
fn components(doc: &Document, cs: &Object) -> Option<usize> {
    let cs = doc.dereference(cs).ok()?.1;
    match cs {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" => Some(1),
            b"DeviceRGB" | b"RGB" => Some(3),
            _ => None,
        },
        Object::Array(a) => {
            let family = a.first()?.as_name().ok()?;
            match family {
                b"CalGray" => Some(1),
                b"CalRGB" => Some(3),
                b"ICCBased" => {
                    let s = doc.dereference(a.get(1)?).ok()?.1.as_stream().ok()?;
                    match s.dict.get(b"N").ok()?.as_i64().ok()? {
                        1 => Some(1),
                        3 => Some(3),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn source_kind(s: &Stream) -> Option<Source> {
    let filters: Vec<&[u8]> = if s.dict.has(b"Filter") {
        s.filters().ok()?
    } else {
        Vec::new()
    };
    if filters == [b"DCTDecode".as_slice()] || filters == [b"DCT".as_slice()] {
        return (!s.dict.has(b"DecodeParms")).then_some(Source::Jpeg);
    }
    let lossless = [
        b"FlateDecode".as_slice(),
        b"Fl",
        b"LZWDecode",
        b"LZW",
        b"ASCII85Decode",
        b"A85",
        b"ASCIIHexDecode",
        b"AHx",
        b"RunLengthDecode",
        b"RL",
    ];
    filters
        .iter()
        .all(|f| lossless.contains(f))
        .then_some(Source::Lossless)
}

/// Images used as another image's /SMask or /Mask: alpha/stencil data, never re-encoded.
fn mask_images(doc: &Document) -> HashSet<ObjectId> {
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .flat_map(|s| [s.dict.get(b"SMask"), s.dict.get(b"Mask")])
        .filter_map(|o| o.ok().and_then(|o| o.as_reference().ok()))
        .collect()
}

/// A replacement for one image stream.
struct Replacement {
    width: usize,
    height: usize,
    /// Encoded data and whether it is JPEG (else Flate).
    data: Vec<u8>,
    jpeg: bool,
    downsampled: bool,
}

/// Plans and encodes the replacement for one image, or `None` to leave it.
fn rewrite_one(
    doc: &Document,
    s: &Stream,
    shown: Option<placement::Shown>,
    max_dpi: f64,
    quality: u8,
) -> Option<Replacement> {
    let d = &s.dict;
    let int = |k: &[u8]| d.get(k).ok().and_then(|o| o.as_i64().ok());
    if d.get(b"ImageMask")
        .and_then(Object::as_bool)
        .unwrap_or(false)
        || d.has(b"Mask")
        || d.has(b"Decode")
        || d.has(b"SMaskInData")
        || int(b"BitsPerComponent") != Some(8)
        || s.content.len() < MIN_STREAM_BYTES
    {
        return None;
    }
    let (w, h) = (
        usize::try_from(int(b"Width")?).ok()?,
        usize::try_from(int(b"Height")?).ok()?,
    );
    if w == 0 || h == 0 || w > 65_000 || h > 65_000 || w * h > MAX_PIXELS {
        return None;
    }
    let comps = components(doc, d.get(b"ColorSpace").ok()?)?;
    let kind = source_kind(s)?;

    // Target size from the effective resolution.
    let (mut nw, mut nh) = (w, h);
    if let Some(shown) = shown
        && shown.width_pt > 0.5
        && shown.height_pt > 0.5
    {
        let dpi_x = w as f64 / (shown.width_pt / 72.0);
        let dpi_y = h as f64 / (shown.height_pt / 72.0);
        let dpi = dpi_x.min(dpi_y);
        if dpi > max_dpi * DOWNSAMPLE_THRESHOLD {
            let scale = max_dpi / dpi;
            nw = ((w as f64 * scale).round() as usize).clamp(1, w);
            nh = ((h as f64 * scale).round() as usize).clamp(1, h);
        }
    }
    let downsampled = (nw, nh) != (w, h);

    let pixels = match kind {
        Source::Lossless => {
            let raw = s
                .decompressed_content_with_limit(w * h * comps + 4096)
                .ok()?;
            if raw.len() < w * h * comps {
                return None;
            }
            raw[..w * h * comps].to_vec()
        }
        #[cfg(not(feature = "jpeg"))]
        Source::Jpeg => return None,
        #[cfg(feature = "jpeg")]
        Source::Jpeg => {
            let info = crate::image::jpeg::parse_header(&s.content).ok()?;
            if info.components.len() != comps
                || info.width as usize != w
                || info.height as usize != h
            {
                return None;
            }
            // A JPEG at or below the target quality is only worth redoing when downsampling.
            if !downsampled && info.quality.is_none_or(|q| q <= f64::from(quality) + 5.0) {
                return None;
            }
            let (dw, dh, px) = codec::decode_jpeg(&s.content, comps).ok()?;
            if (dw, dh) != (w, h) {
                return None;
            }
            px
        }
    };
    let pixels = if downsampled {
        codec::downsample(&pixels, w, h, comps, nw, nh)
    } else {
        pixels
    };

    let old = s.content.len();
    let jpeg = codec::encode_jpeg(&pixels, nw, nh, comps, quality).ok();
    // Lossless alternative at the new size (Flate); at the old size the stream itself.
    let flate = match (kind, downsampled) {
        (_, true) => {
            let mut st = Stream::new(Dictionary::new(), pixels.clone());
            st.compress().ok()?;
            Some(st.content)
        }
        _ => None,
    };
    let lossless_len = flate.as_ref().map_or(old, Vec::len);
    match (jpeg, flate) {
        // A Flate source becomes JPEG only when that halves it (keeps sharp graphics lossless).
        (Some(j), _) if matches!(kind, Source::Jpeg) && j.len() * 10 < old * 9 => {
            Some(Replacement {
                width: nw,
                height: nh,
                data: j,
                jpeg: true,
                downsampled,
            })
        }
        (Some(j), _) if matches!(kind, Source::Lossless) && j.len() * 2 <= lossless_len => {
            Some(Replacement {
                width: nw,
                height: nh,
                data: j,
                jpeg: true,
                downsampled,
            })
        }
        (_, Some(f)) if matches!(kind, Source::Lossless) && f.len() * 10 < old * 9 => {
            Some(Replacement {
                width: nw,
                height: nh,
                data: f,
                jpeg: false,
                downsampled,
            })
        }
        _ => None,
    }
}

/// Rewrites the document's images in place. Returns what changed.
pub fn rewrite_images(doc: &mut Document, max_dpi: f64, quality: u8) -> ImageStats {
    let places: Placements = placement::find_placements(doc);
    let masks = mask_images(doc);
    let ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, o)| matches!(o, Object::Stream(s) if s.dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == b"Image")))
        .map(|(id, _)| *id)
        .collect();
    let mut stats = ImageStats {
        images: ids.len(),
        ..ImageStats::default()
    };
    for id in ids {
        if masks.contains(&id) {
            continue;
        }
        let rep = match doc.get_object(id) {
            Ok(Object::Stream(s)) => rewrite_one(doc, s, places.get(id), max_dpi, quality),
            _ => None,
        };
        let Some(rep) = rep else { continue };
        let Ok(Object::Stream(s)) = doc.get_object_mut(id) else {
            continue;
        };
        stats.bytes_before += s.content.len() as u64;
        stats.bytes_after += rep.data.len() as u64;
        if rep.downsampled {
            stats.downsampled += 1;
        } else {
            stats.reencoded += 1;
        }
        s.dict.remove(b"DecodeParms");
        s.dict.set(
            "Filter",
            Object::Name(if rep.jpeg {
                b"DCTDecode".to_vec()
            } else {
                b"FlateDecode".to_vec()
            }),
        );
        s.dict.set("Width", rep.width as i64);
        s.dict.set("Height", rep.height as i64);
        s.set_content(rep.data);
        // Already encoded: lopdf must not deflate it again.
        s.allows_compression = false;
    }
    stats
}
