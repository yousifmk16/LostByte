//! Pictures: decoded with the `image` crate, turned upright from the EXIF orientation and
//! scaled down to the preview size.

use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageReader, Limits};

use super::Pixels;

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(32_768);
    l.max_image_height = Some(32_768);
    l.max_alloc = Some(256 << 20);
    l
}

/// The picture at `path`, at most `max` pixels on its long side, and its full size.
pub fn load(path: &Path, max: u32) -> Result<(Pixels, u32, u32), String> {
    let mut reader = ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.limits(limits());
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    let (w, h) = (img.width(), img.height());
    Ok((pixels(img, max), w, h))
}

/// Encoded picture bytes (a PDF page Windows rendered to PNG) as pixels.
pub fn decode(bytes: &[u8], max: u32) -> Result<Pixels, String> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.limits(limits());
    let img = reader.decode().map_err(|e| e.to_string())?;
    Ok(pixels(img, max))
}

fn pixels(img: DynamicImage, max: u32) -> Pixels {
    let img = if img.width() > max || img.height() > max { img.thumbnail(max, max) } else { img };
    let rgba = img.into_rgba8();
    Pixels::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_scales_down_keeping_the_shape() {
        let dir = std::env::temp_dir().join(format!("lostbyte-preview-pic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("wide.png");
        image::RgbImage::from_pixel(400, 100, image::Rgb([10, 200, 30])).save(&p).unwrap();
        let (px, w, h) = load(&p, 200).unwrap();
        assert_eq!((w, h), (400, 100));
        assert_eq!((px.width(), px.height()), (200, 50));
        let first = px.as_slice()[0];
        assert_eq!((first.r, first.g, first.b, first.a), (10, 200, 30, 255));
        let (small, ..) = load(&p, 1000).unwrap();
        assert_eq!(small.width(), 400, "never scaled up");
        std::fs::write(dir.join("bad.png"), b"not a picture").unwrap();
        assert!(load(&dir.join("bad.png"), 100).is_err());
        assert!(load(&dir.join("missing.png"), 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_rejects_oversized_png_dimensions() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&40_000u32.to_be_bytes());
        ihdr.extend_from_slice(&40_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        raw.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        raw.extend_from_slice(b"IHDR");
        raw.extend_from_slice(&ihdr);
        let mut c = !0u32;
        for &b in b"IHDR".iter().chain(ihdr.iter()) {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
        }
        raw.extend_from_slice(&(!c).to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(b"IEND");
        raw.extend_from_slice(&0xAE42_6082u32.to_be_bytes());
        assert!(decode(&raw, 400).is_err());
    }
}
