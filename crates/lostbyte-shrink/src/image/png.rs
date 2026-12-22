//! Lossless PNG shrinker built on the `oxipng` library.
//!
//! oxipng re-filters and re-deflates the image data and may reduce bit depth, color type or
//! palette, all losslessly. Only the `tIME` chunk (last-modified stamp) is stripped; color
//! management chunks (iCCP, sRGB, gAMA, cHRM, cICP), text chunks and eXIf are kept.
//! `verify` decodes both files and compares every pixel as 16-bit RGBA.

use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Seek};
use std::path::Path;
use std::time::Duration;

use oxipng::{IndexSet, Options, StripChunks};

use super::{extension_lower, read_input, write_output};
use crate::{Candidate, Shrinker, Skip};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Lossless PNG optimizer (oxipng).
#[derive(Debug, Clone)]
pub struct PngShrinker {
    /// oxipng preset 0..=6. 2 is a good speed/size balance for bulk work.
    pub level: u8,
    /// Upper bound on oxipng's work per file; it keeps the best result found so far.
    pub timeout: Option<Duration>,
    /// Refuse images whose raw pixel data would exceed this many bytes.
    pub max_decompressed_size: Option<usize>,
}

impl Default for PngShrinker {
    fn default() -> Self {
        Self {
            level: 2,
            timeout: Some(Duration::from_secs(120)),
            max_decompressed_size: Some(2 << 30),
        }
    }
}

impl PngShrinker {
    fn options(&self) -> Options {
        let mut opts = Options::from_preset(self.level);
        // Only the modification stamp is stripped; everything else that carries meaning stays.
        let mut strip = IndexSet::new();
        strip.insert(*b"tIME");
        opts.strip = StripChunks::Strip(strip);
        // Never touch color values under fully transparent pixels: keeps the pixel compare exact.
        opts.optimize_alpha = false;
        opts.fix_errors = false;
        opts.force = false;
        opts.timeout = self.timeout;
        opts.max_decompressed_size = self.max_decompressed_size;
        opts
    }
}

impl Shrinker for PngShrinker {
    fn name(&self) -> &'static str {
        "png (oxipng)"
    }

    fn accepts(&self, path: &Path) -> bool {
        extension_lower(path).as_deref() == Some("png")
    }

    fn estimate_ratio(&self, _path: &Path) -> f64 {
        0.8
    }

    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let data = read_input(input)?;
        if !data.starts_with(&PNG_SIGNATURE) {
            return Err(Skip::NotWorthIt("not a PNG file".into()));
        }
        // Animated PNGs: the pixel check below only covers the first frame, so leave them alone.
        let reader = decoder(Cursor::new(&data[..]))
            .read_info()
            .map_err(|e| Skip::Failed(format!("PNG does not decode: {e}")))?;
        if reader.info().animation_control.is_some() {
            return Err(Skip::NotWorthIt("animated PNG (APNG)".into()));
        }
        drop(reader);

        let optimized = oxipng::optimize_from_memory(&data, &self.options())
            .map_err(|e| Skip::Failed(format!("oxipng: {e}")))?;
        if optimized.len() >= data.len() {
            return Err(Skip::NotWorthIt(
                "PNG is already optimally compressed".into(),
            ));
        }
        write_output(output, &optimized)?;
        Ok(Candidate {
            output: output.to_path_buf(),
            lossy: false,
            target_extension: None,
        })
    }

    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        let open = |p: &Path| {
            File::open(p)
                .map(BufReader::new)
                .map_err(|e| format!("opening {}: {e}", p.display()))
        };
        compare_pngs(open(original)?, open(candidate)?)
    }
}

fn decoder<R: BufRead + Seek>(r: R) -> png::Decoder<R> {
    let mut d = png::Decoder::new_with_limits(r, png::Limits { bytes: 512 << 20 });
    // Palette -> RGB(A), tRNS -> alpha, low bit depths -> 8 bits. 16-bit stays 16-bit.
    d.set_transformations(png::Transformations::EXPAND);
    d
}

/// Checks that two PNG streams decode to the same size and the same RGBA pixels, and that the
/// candidate still carries color management if the original had any.
pub(crate) fn compare_pngs<A, B>(a: A, b: B) -> Result<(), String>
where
    A: BufRead + Seek,
    B: BufRead + Seek,
{
    let mut ra = decoder(a)
        .read_info()
        .map_err(|e| format!("original does not decode: {e}"))?;
    let mut rb = decoder(b)
        .read_info()
        .map_err(|e| format!("candidate does not decode: {e}"))?;

    let (ia, ib) = (ra.info(), rb.info());
    if (ia.width, ia.height) != (ib.width, ib.height) {
        return Err(format!(
            "size changed: {}x{} -> {}x{}",
            ia.width, ia.height, ib.width, ib.height
        ));
    }
    let has_color = |i: &png::Info| {
        i.icc_profile.is_some() || i.srgb.is_some() || i.coding_independent_code_points.is_some()
    };
    if has_color(ia) && !has_color(ib) {
        return Err("color profile was dropped".into());
    }
    let same_interlace = ia.interlaced == ib.interlaced;

    let (cta, bda) = ra.output_color_type();
    let (ctb, bdb) = rb.output_color_type();

    if same_interlace {
        // Stream row by row: memory stays at two rows however large the image is.
        let mut rows = 0u64;
        loop {
            let row_a = ra
                .next_row()
                .map_err(|e| format!("original row {rows}: {e}"))?;
            let row_a = row_a.map(|r| to_rgba16(r.data(), cta, bda));
            let row_b = rb
                .next_row()
                .map_err(|e| format!("candidate row {rows}: {e}"))?;
            let row_b = row_b.map(|r| to_rgba16(r.data(), ctb, bdb));
            match (row_a, row_b) {
                (None, None) => break,
                (Some(x), Some(y)) if x == y => rows += 1,
                (Some(_), Some(_)) => return Err(format!("pixels differ in row {rows}")),
                _ => return Err("row count differs".into()),
            }
        }
        Ok(())
    } else {
        let pa = full_frame(&mut ra, "original")?;
        let pb = full_frame(&mut rb, "candidate")?;
        if pa == pb {
            Ok(())
        } else {
            Err("pixels differ".into())
        }
    }
}

const MAX_DECODED_BYTES: usize = 512 << 20;

/// Decodes the whole (first) frame as 16-bit RGBA.
fn full_frame<R: BufRead + Seek>(r: &mut png::Reader<R>, which: &str) -> Result<Vec<u16>, String> {
    let (ct, bd) = r.output_color_type();
    let size = r
        .output_buffer_size()
        .ok_or_else(|| format!("{which} too large"))?;
    let w = r.info().width as usize;
    let h = r.info().height as usize;
    let rgba16_bytes = w
        .checked_mul(h)
        .and_then(|p| p.checked_mul(8))
        .ok_or_else(|| format!("{which} dimensions overflow"))?;
    if size > MAX_DECODED_BYTES || rgba16_bytes > MAX_DECODED_BYTES {
        return Err(format!("{which} too large to decode ({w}x{h})"));
    }
    let mut buf = vec![0u8; size];
    let info = r
        .next_frame(&mut buf)
        .map_err(|e| format!("{which} does not decode: {e}"))?;
    buf.truncate(info.buffer_size());
    Ok(to_rgba16(&buf, ct, bd))
}

/// Converts one decoded (already EXPANDed) buffer to 16-bit RGBA samples.
fn to_rgba16(data: &[u8], ct: png::ColorType, bd: png::BitDepth) -> Vec<u16> {
    use png::ColorType::*;
    let samples: Vec<u16> = match bd {
        png::BitDepth::Sixteen => data
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect(),
        // After EXPAND everything below 16 bits is 8 bits; widen exactly (0xAB -> 0xABAB).
        _ => data.iter().map(|&v| u16::from(v) * 257).collect(),
    };
    let max = u16::MAX;
    match ct {
        Rgba => samples,
        Rgb => samples
            .as_chunks::<3>().0.iter()
            .flat_map(|p| [p[0], p[1], p[2], max])
            .collect(),
        GrayscaleAlpha => samples
            .as_chunks::<2>().0.iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        Grayscale => samples.iter().flat_map(|&g| [g, g, g, max]).collect(),
        // EXPAND turns palette images into RGB(A); kept for completeness.
        Indexed => samples.iter().flat_map(|&g| [g, g, g, max]).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};
    use std::fs;

    fn gradient_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(&[
                    (x * 255 / w) as u8,
                    (y * 255 / h) as u8,
                    ((x + y) * 255 / (w + h)) as u8,
                    if (x / 32 + y / 32) % 4 == 0 { 0 } else { 255 },
                ]);
            }
        }
        px
    }

    /// A gradient PNG saved the way many apps do: fast deflate, no filtering.
    fn write_gradient_png(path: &Path, w: u32, h: u32) {
        let mut buf = Vec::new();
        PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, FilterType::NoFilter)
            .write_image(&gradient_rgba(w, h), w, h, ExtendedColorType::Rgba8)
            .unwrap();
        fs::write(path, buf).unwrap();
    }

    fn chunk_names(data: &[u8]) -> Vec<[u8; 4]> {
        let mut names = Vec::new();
        let mut pos = 8;
        while pos + 8 <= data.len() {
            let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            names.push(data[pos + 4..pos + 8].try_into().unwrap());
            pos += 12 + len;
        }
        names
    }

    #[test]
    fn shrinks_gradient_png_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("gradient.png");
        write_gradient_png(&input, 1024, 768);
        let output = crate::temp_output_for(&input);
        let before = fs::metadata(&input).unwrap().len();
        let s = PngShrinker::default();
        assert!(s.accepts(&input));
        let c = s.shrink(&input, &output).expect("shrink");
        assert!(!c.lossy);
        let after = fs::metadata(&output).unwrap().len();
        eprintln!(
            "png gradient 1024x768: {before} -> {after} bytes ({:.1}% saved)",
            100.0 * (1.0 - after as f64 / before as f64)
        );
        assert!(after < before);
        s.verify(&input, &output).expect("verify");
    }

    #[test]
    fn keeps_text_and_color_chunks_and_drops_time() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("meta.png");
        let (w, h) = (300u32, 200u32);
        {
            let mut buf = Vec::new();
            let mut enc = ::png::Encoder::new(&mut buf, w, h);
            enc.set_color(::png::ColorType::Rgba);
            enc.set_depth(::png::BitDepth::Eight);
            enc.set_compression(::png::Compression::Fastest);
            enc.set_source_srgb(::png::SrgbRenderingIntent::Perceptual);
            enc.add_text_chunk("Author".into(), "LostByte test".into())
                .unwrap();
            let mut wr = enc.write_header().unwrap();
            wr.write_chunk(::png::chunk::ChunkType(*b"tIME"), &[7, 0xE9, 1, 2, 3, 4, 5])
                .unwrap();
            wr.write_image_data(&gradient_rgba(w, h)).unwrap();
            wr.finish().unwrap();
            fs::write(&input, buf).unwrap();
        }
        let output = crate::temp_output_for(&input);
        let s = PngShrinker::default();
        s.shrink(&input, &output).expect("shrink");
        s.verify(&input, &output).expect("verify");
        let names = chunk_names(&fs::read(&output).unwrap());
        assert!(names.contains(b"tEXt"), "text chunk kept: {names:?}");
        assert!(names.contains(b"sRGB"), "sRGB kept");
        assert!(!names.contains(b"tIME"), "tIME stripped");
    }

    #[test]
    fn verify_rejects_changed_pixel() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_gradient_png(&a, 64, 64);
        let mut px = gradient_rgba(64, 64);
        px[4 * (10 * 64 + 10)] ^= 1;
        let mut buf = Vec::new();
        PngEncoder::new(&mut buf)
            .write_image(&px, 64, 64, ExtendedColorType::Rgba8)
            .unwrap();
        fs::write(&b, buf).unwrap();
        let err = PngShrinker::default().verify(&a, &b).unwrap_err();
        assert!(err.contains("pixels differ"), "{err}");
    }

    #[test]
    fn already_optimal_png_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("g.png");
        write_gradient_png(&input, 256, 256);
        let once = dir.path().join("once.png");
        let s = PngShrinker::default();
        s.shrink(&input, &once).unwrap();
        let again = dir.path().join("again.png");
        assert!(matches!(s.shrink(&once, &again), Err(Skip::NotWorthIt(_))));
        assert!(!again.exists());
    }

    #[test]
    fn full_frame_rejects_oversized_png_before_allocating() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        raw.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        raw.extend_from_slice(b"IHDR");
        raw.extend_from_slice(&ihdr);
        let crc = crc32_ieee(b"IHDR", &ihdr);
        raw.extend_from_slice(&crc.to_be_bytes());
        let idat = [0x78u8, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
        raw.extend_from_slice(&(idat.len() as u32).to_be_bytes());
        raw.extend_from_slice(b"IDAT");
        raw.extend_from_slice(&idat);
        raw.extend_from_slice(&crc32_ieee(b"IDAT", &idat).to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(b"IEND");
        raw.extend_from_slice(&0xAE42_6082u32.to_be_bytes());
        let mut dec = png::Decoder::new(std::io::Cursor::new(raw));
        dec.set_transformations(png::Transformations::EXPAND);
        let mut reader = dec.read_info().unwrap();
        let err = full_frame(&mut reader, "bomb").unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    fn crc32_ieee(tag: &[u8], data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in tag.iter().chain(data.iter()) {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
        }
        !c
    }
}
