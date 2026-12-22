//! Pixel helpers for the image rewriter: area-average downsampling, and JPEG decode/encode
//! through mozjpeg (feature `jpeg`; without it JPEG work reports "unavailable").

/// Downsamples 8-bit interleaved pixels (`comps` channels) from `w`×`h` to `nw`×`nh` by
/// averaging the source area under each output pixel. `nw <= w` and `nh <= h`.
pub fn downsample(src: &[u8], w: usize, h: usize, comps: usize, nw: usize, nh: usize) -> Vec<u8> {
    assert!(nw >= 1 && nh >= 1 && nw <= w && nh <= h && src.len() >= w * h * comps);
    let xs = spans(w, nw);
    let ys = spans(h, nh);
    // Horizontal pass into f32 rows, then vertical.
    let mut tmp = vec![0f32; nw * h * comps];
    for y in 0..h {
        let row = &src[y * w * comps..(y + 1) * w * comps];
        let out = &mut tmp[y * nw * comps..(y + 1) * nw * comps];
        for (ox, taps) in xs.iter().enumerate() {
            for c in 0..comps {
                out[ox * comps + c] = taps
                    .iter()
                    .map(|&(x, wt)| f32::from(row[x * comps + c]) * wt)
                    .sum();
            }
        }
    }
    let mut dst = vec![0u8; nw * nh * comps];
    for (oy, taps) in ys.iter().enumerate() {
        let out = &mut dst[oy * nw * comps..(oy + 1) * nw * comps];
        for (i, px) in out.iter_mut().enumerate() {
            let v: f32 = taps
                .iter()
                .map(|&(y, wt)| tmp[y * nw * comps + i] * wt)
                .sum();
            *px = v.round().clamp(0.0, 255.0) as u8;
        }
    }
    dst
}

/// For each output index, the source indices it covers and their weights (summing to 1).
fn spans(n: usize, nn: usize) -> Vec<Vec<(usize, f32)>> {
    let scale = n as f64 / nn as f64;
    (0..nn)
        .map(|o| {
            let (a, b) = (o as f64 * scale, (o + 1) as f64 * scale);
            let mut taps = Vec::new();
            let mut i = a.floor() as usize;
            while (i as f64) < b && i < n {
                let cover = (b.min(i as f64 + 1.0) - a.max(i as f64)).max(0.0);
                if cover > 0.0 {
                    taps.push((i, (cover / scale) as f32));
                }
                i += 1;
            }
            taps
        })
        .collect()
}

#[cfg(feature = "jpeg")]
mod jpeg {
    use std::os::raw::c_int;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use mozjpeg::{ColorSpace, Compress, Decompress};
    use mozjpeg_sys as ffi;

    extern "C-unwind" fn error_exit(_cinfo: &mut ffi::jpeg_common_struct) {
        std::panic::resume_unwind(Box::new("libjpeg error".to_string()));
    }

    // Warnings (corrupt data, premature end) are fatal: a damaged image is never re-encoded.
    extern "C-unwind" fn emit_message(_cinfo: &mut ffi::jpeg_common_struct, level: c_int) {
        if level < 0 {
            std::panic::resume_unwind(Box::new("libjpeg: corrupt JPEG data".to_string()));
        }
    }

    extern "C-unwind" fn output_message(_cinfo: &mut ffi::jpeg_common_struct) {}

    fn strict_err() -> ffi::jpeg_error_mgr {
        // SAFETY: jpeg_error_mgr is a plain C struct; jpeg_std_error fills every field.
        unsafe {
            let mut err: ffi::jpeg_error_mgr = std::mem::zeroed();
            ffi::jpeg_std_error(&mut err);
            err.error_exit = Some(error_exit);
            err.emit_message = Some(emit_message);
            err.output_message = Some(output_message);
            err
        }
    }

    fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| {
            Err(p
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "libjpeg failed".into()))
        })
    }

    /// Decodes to `comps` (1 = gray, 3 = RGB) channels; returns (width, height, pixels).
    pub fn decode(data: &[u8], comps: usize) -> Result<(usize, usize, Vec<u8>), String> {
        guarded(|| {
            let d = Decompress::builder()
                .with_err(strict_err())
                .from_mem(data)
                .map_err(|e| e.to_string())?;
            let mut s =
                if comps == 1 { d.grayscale() } else { d.rgb() }.map_err(|e| e.to_string())?;
            let (w, h) = (s.width(), s.height());
            let px: Vec<u8> = s.read_scanlines().map_err(|e| e.to_string())?;
            s.finish().map_err(|e| e.to_string())?;
            if px.len() != w * h * comps {
                return Err("JPEG decoded only partially".into());
            }
            Ok((w, h, px))
        })
    }

    /// Encodes gray or RGB pixels at `quality`.
    pub fn encode(
        px: &[u8],
        w: usize,
        h: usize,
        comps: usize,
        quality: u8,
    ) -> Result<Vec<u8>, String> {
        guarded(|| {
            let mut c = Compress::new(if comps == 1 {
                ColorSpace::JCS_GRAYSCALE
            } else {
                ColorSpace::JCS_RGB
            });
            c.set_size(w, h);
            c.set_quality(f32::from(quality.clamp(1, 100)));
            c.set_optimize_coding(true);
            let mut s = c.start_compress(Vec::new()).map_err(|e| e.to_string())?;
            s.write_scanlines(px).map_err(|e| e.to_string())?;
            s.finish().map_err(|e| e.to_string())
        })
    }
}

/// Decodes a JPEG to `comps` channels: (width, height, pixels).
pub fn decode_jpeg(data: &[u8], comps: usize) -> Result<(usize, usize, Vec<u8>), String> {
    #[cfg(feature = "jpeg")]
    return jpeg::decode(data, comps);
    #[cfg(not(feature = "jpeg"))]
    {
        let _ = (data, comps);
        Err("built without JPEG support".into())
    }
}

/// Encodes gray (`comps` 1) or RGB (3) pixels as JPEG.
pub fn encode_jpeg(
    px: &[u8],
    w: usize,
    h: usize,
    comps: usize,
    quality: u8,
) -> Result<Vec<u8>, String> {
    #[cfg(feature = "jpeg")]
    return jpeg::encode(px, w, h, comps, quality);
    #[cfg(not(feature = "jpeg"))]
    {
        let _ = (px, w, h, comps, quality);
        Err("built without JPEG support".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsample_averages_areas() {
        // 4x2 gray -> 2x1: each output pixel averages a 2x2 block.
        let src = [0, 100, 200, 255, 0, 100, 200, 255];
        assert_eq!(downsample(&src, 4, 2, 1, 2, 1), vec![50, 228]);
        // Non-integer factor keeps a flat image flat.
        let flat = vec![77u8; 7 * 5 * 3];
        assert!(downsample(&flat, 7, 5, 3, 3, 2).iter().all(|&v| v == 77));
    }
}
