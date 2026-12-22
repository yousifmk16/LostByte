//! Embedded per-palette app icons (`assets/icons/<palette>.png`) for the Slint UI and
//! Windows titlebar/taskbar icons, pre-downscaled with Lanczos3 to exact physical pixels so
//! software rendering and Windows GDI blit 1:1 without nearest-neighbor aliasing.

use image::imageops::{FilterType, resize};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

fn png_bytes(palette_id: &str) -> &'static [u8] {
    match palette_id {
        "midnight" => include_bytes!("../../assets/icons/midnight.png"),
        "nord" => include_bytes!("../../assets/icons/nord.png"),
        "ember" => include_bytes!("../../assets/icons/ember.png"),
        "neon" => include_bytes!("../../assets/icons/neon.png"),
        "forest" => include_bytes!("../../assets/icons/forest.png"),
        "daylight" => include_bytes!("../../assets/icons/daylight.png"),
        "contrast" => include_bytes!("../../assets/icons/contrast.png"),
        _ => include_bytes!("../../assets/icons/graphite.png"),
    }
}

pub fn decode_rgba_sized(palette_id: &str, size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory_with_format(png_bytes(palette_id), image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let mut img = if size > 0 && (img.width() != size || img.height() != size) {
        resize(&img, size, size, FilterType::Lanczos3)
    } else {
        img
    };
    let (w, h) = img.dimensions();
    if size > 0 && size < 256 {
        apply_rounded_alpha(&mut img, w as f32 * (48.0 / 256.0));
    }
    Some((img.into_raw(), w, h))
}

fn apply_rounded_alpha(img: &mut image::RgbaImage, radius: f32) {
    let (w, h) = img.dimensions();
    let (half_w, half_h) = (w as f32 * 0.5, h as f32 * 0.5);
    let (bx, by) = (half_w - radius, half_h - radius);
    for (y, row) in img.enumerate_rows_mut() {
        for (x, _, px) in row {
            let mut inside = 0u32;
            for sy in 0..4 {
                let py = y as f32 + (sy as f32 + 0.5) * 0.25 - half_h;
                let qy = py.abs() - by;
                let qy_pos = qy.max(0.0);
                for sx in 0..4 {
                    let px_c = x as f32 + (sx as f32 + 0.5) * 0.25 - half_w;
                    let qx = px_c.abs() - bx;
                    let qx_pos = qx.max(0.0);
                    let dist = (qx_pos * qx_pos + qy_pos * qy_pos).sqrt() + qx.max(qy).min(0.0) - radius;
                    if dist <= 0.0 {
                        inside += 1;
                    }
                }
            }
            px.0[3] = ((inside * 255 + 8) / 16) as u8;
        }
    }
}

pub fn slint_image(palette_id: &str, size_px: u32) -> Image {
    let Some((rgba, w, h)) = decode_rgba_sized(palette_id, size_px.clamp(16, 256)) else {
        return Image::default();
    };
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
    Image::from_rgba8(buf)
}

fn wordmark_png_bytes(dark: bool) -> &'static [u8] {
    if dark {
        include_bytes!("../../assets/wordmark_dark.png")
    } else {
        include_bytes!("../../assets/wordmark_light.png")
    }
}

pub fn decode_wordmark_rgba(dark: bool, height_px: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory_with_format(wordmark_png_bytes(dark), image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let target_h = height_px.clamp(20, 160);
    let img = if img.height() != target_h {
        let target_w = ((img.width() as f32 * target_h as f32 / img.height() as f32).round() as u32).max(1);
        resize(&img, target_w, target_h, FilterType::Lanczos3)
    } else {
        img
    };
    let (w, h) = img.dimensions();
    Some((img.into_raw(), w, h))
}

pub fn wordmark_slint_image(dark: bool, height_px: u32) -> Image {
    let Some((rgba, w, h)) = decode_wordmark_rgba(dark, height_px) else {
        return Image::default();
    };
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
    Image::from_rgba8(buf)
}

#[cfg(windows)]
pub fn winit_icons(
    palette_id: &str,
    scale: f32,
) -> Option<(
    slint::winit_030::winit::window::Icon,
    slint::winit_030::winit::window::Icon,
)> {
    use slint::winit_030::winit::window::Icon;
    let small_px = (16.0 * scale).round().clamp(16.0, 64.0) as u32;
    let big_px = (32.0 * scale).round().clamp(32.0, 128.0) as u32;
    let (s_rgba, sw, sh) = decode_rgba_sized(palette_id, small_px)?;
    let (b_rgba, bw, bh) = decode_rgba_sized(palette_id, big_px)?;
    let small = Icon::from_rgba(s_rgba, sw, sh).ok()?;
    let big = Icon::from_rgba(b_rgba, bw, bh).ok()?;
    Some((small, big))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::palette::PALETTES;

    #[test]
    fn every_palette_icon_decodes_with_transparent_corners() {
        for p in PALETTES {
            let (rgba, w, h) = decode_rgba_sized(p.id, 256).expect(p.id);
            assert_eq!((w, h), (256, 256), "{}", p.id);
            assert_eq!(rgba[3], 0, "{} top-left corner should be transparent", p.id);
            let center = ((128 * 256 + 128) * 4) + 3;
            assert_eq!(rgba[center], 255, "{} center should be opaque", p.id);

            let (s32, sw, sh) = decode_rgba_sized(p.id, 32).expect(p.id);
            assert_eq!((sw, sh), (32, 32), "{}", p.id);
            assert_eq!(s32[3], 0, "{} 32px corner should be transparent", p.id);
            assert_eq!(s32[((16 * 32 + 16) * 4) + 3], 255, "{} 32px center should be opaque", p.id);
        }
    }

    #[test]
    fn both_wordmarks_decode_with_transparent_corner() {
        for dark in [true, false] {
            let (rgba, w, h) = decode_wordmark_rgba(dark, 28).expect("wordmark");
            assert_eq!(h, 28);
            assert!(w > h * 3, "expected wide wordmark, got {w}x{h}");
            assert_eq!(rgba[3], 0, "dark={dark} top-left corner should be transparent");
        }
    }
}
