//! JPEG shrinker built on mozjpeg (libjpeg-turbo fork, statically linked).
//!
//! Two paths:
//! - **Re-encode (lossy)** when the source was saved at high quality (estimated from its
//!   quantization tables, IJG scale): decode to pixels, encode at `target_quality` with
//!   progressive scans, optimized Huffman tables and trellis quantization. Uses the standard
//!   IJG (Annex K) tables so the result estimates at `target_quality` and is never re-encoded
//!   a second time.
//! - **Lossless transcode** otherwise: the DCT coefficients are copied unchanged into a
//!   progressive file with optimized Huffman tables (what `jpegtran -progressive -optimize`
//!   does). Decoded pixels are bit-identical.
//!
//! Both paths copy APPn/COM markers (EXIF, ICC, XMP, IPTC, comments) byte for byte. Pixels are
//! never rotated and EXIF is untouched, so orientation is preserved. Files with data after
//! the end-of-image marker (motion photos, MPF multi-picture files) are skipped, because
//! re-encoding would silently drop that data.

use std::fs;
use std::io::Read;
use std::os::raw::{c_int, c_uint, c_ulong};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;

use mozjpeg::qtable::{AnnexK_Chroma, AnnexK_Luma};
use mozjpeg::{ColorSpace, Compress, Decompress, Marker, PixelDensity, PixelDensityUnit};
use mozjpeg_sys as ffi;

use super::{extension_lower, read_input, write_output};
use crate::{Candidate, Shrinker, Skip};

/// JPEG shrinker: lossy re-encode of high-quality sources, lossless transcode otherwise.
#[derive(Debug, Clone)]
pub struct JpegShrinker {
    /// Quality for re-encoding (IJG scale, 1..=100).
    pub target_quality: u8,
    /// Re-encode only when the source's estimated quality is strictly above this.
    pub max_skip_quality: u8,
    /// Allow the lossy path at all. When false only the lossless transcode runs.
    pub allow_lossy: bool,
    /// Allow the lossless progressive transcode when re-encoding is not worth it.
    pub allow_lossless: bool,
}

impl Default for JpegShrinker {
    fn default() -> Self {
        Self {
            target_quality: 82,
            max_skip_quality: 85,
            allow_lossy: true,
            allow_lossless: true,
        }
    }
}

impl Shrinker for JpegShrinker {
    fn name(&self) -> &'static str {
        "jpeg (mozjpeg)"
    }

    fn accepts(&self, path: &Path) -> bool {
        matches!(
            extension_lower(path).as_deref(),
            Some("jpg" | "jpeg" | "jpe" | "jfif")
        )
    }

    fn estimate_ratio(&self, path: &Path) -> f64 {
        // Only the header is needed: read up to 512 KiB (metadata can be large).
        let mut head = Vec::new();
        let ok = fs::File::open(path)
            .and_then(|f| f.take(512 * 1024).read_to_end(&mut head))
            .is_ok();
        let Some(info) = ok.then(|| parse_header(&head).ok()).flatten() else {
            return 1.0;
        };
        match self.plan(&info) {
            Plan::Reencode => 0.7,
            Plan::Lossless if info.progressive => 0.98,
            Plan::Lossless => 0.93,
            Plan::Skip(_) => 1.0,
        }
    }

    fn shrink(&self, input: &Path, output: &Path) -> Result<Candidate, Skip> {
        let data = read_input(input)?;
        let info = parse_jpeg(&data).map_err(Skip::NotWorthIt)?;
        if info.trailing_bytes > 0 {
            return Err(Skip::NotWorthIt(format!(
                "{} bytes after end of image (motion photo or multi-picture JPEG)",
                info.trailing_bytes
            )));
        }

        let lossless = |why: &str| -> Result<Candidate, Skip> {
            if !self.allow_lossless {
                return Err(Skip::NotWorthIt(why.to_string()));
            }
            let out = transcode_lossless(&data, &info).map_err(Skip::Failed)?;
            if out.len() >= data.len() {
                return Err(Skip::NotWorthIt(format!(
                    "{why}; lossless transcode is not smaller"
                )));
            }
            write_output(output, &out)?;
            Ok(Candidate {
                output: output.to_path_buf(),
                lossy: false,
                target_extension: None,
            })
        };

        match self.plan(&info) {
            Plan::Skip(why) => Err(Skip::NotWorthIt(why)),
            Plan::Lossless => lossless(&format!(
                "estimated quality {:.0} is not above {}",
                info.quality.unwrap_or(0.0),
                self.max_skip_quality
            )),
            Plan::Reencode => {
                let out = reencode(&data, &info, self.target_quality).map_err(Skip::Failed)?;
                if out.len() < data.len() {
                    write_output(output, &out)?;
                    Ok(Candidate {
                        output: output.to_path_buf(),
                        lossy: true,
                        target_extension: None,
                    })
                } else {
                    lossless("re-encode was not smaller")
                }
            }
        }
    }

    fn verify(&self, original: &Path, candidate: &Path) -> Result<(), String> {
        let a = fs::read(original).map_err(|e| format!("reading original: {e}"))?;
        let b = fs::read(candidate).map_err(|e| format!("reading candidate: {e}"))?;
        verify_jpegs(&a, &b)
    }
}

enum Plan {
    Reencode,
    Lossless,
    Skip(String),
}

impl JpegShrinker {
    fn plan(&self, info: &JpegInfo) -> Plan {
        if !info.transcodable() {
            return Plan::Skip(format!("unsupported JPEG type (SOF{})", info.sof - 0xC0));
        }
        let q = info.quality.unwrap_or(0.0);
        let reencodable = matches!(info.components.len(), 1 | 3) && info.precision == 8;
        if self.allow_lossy && reencodable && q > f64::from(self.max_skip_quality) {
            Plan::Reencode
        } else if self.allow_lossless {
            Plan::Lossless
        } else {
            Plan::Skip(format!(
                "estimated quality {q:.0} is not above {}",
                self.max_skip_quality
            ))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Marker parsing and quality estimation (pure Rust, no libjpeg).
// ---------------------------------------------------------------------------------------------

/// One image component from the SOF header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Component {
    pub id: u8,
    pub h: u8,
    pub v: u8,
    pub tq: u8,
}

/// What `parse_jpeg` learns from a JPEG's markers.
#[derive(Debug, Clone)]
pub struct JpegInfo {
    pub width: u32,
    pub height: u32,
    /// SOF marker byte (0xC0 baseline, 0xC1 extended, 0xC2 progressive, ...).
    pub sof: u8,
    pub progressive: bool,
    pub precision: u8,
    pub components: Vec<Component>,
    /// Quantization tables by slot, in file (zigzag) order.
    pub qtables: [Option<[u16; 64]>; 4],
    /// Estimated IJG quality of the luma table (1..=100).
    pub quality: Option<f64>,
    /// APPn and COM segments in file order: (marker byte, payload without length).
    pub segments: Vec<(u8, Vec<u8>)>,
    /// Bytes after the first EOI marker that are not zero padding.
    pub trailing_bytes: usize,
}

impl JpegInfo {
    /// Huffman-coded, 8-bit, sequential or progressive: what libjpeg can transcode.
    fn transcodable(&self) -> bool {
        matches!(self.sof, 0xC0..=0xC2) && self.precision == 8
    }

    /// Segments to copy into the new file. The encoder writes its own JFIF (APP0) and Adobe
    /// (APP14) headers, so those are left out to avoid duplicates; everything else is kept.
    fn segments_to_copy(&self) -> impl Iterator<Item = &(u8, Vec<u8>)> {
        self.segments.iter().filter(|(m, p)| {
            !((*m == 0xE0 && p.starts_with(b"JFIF\0")) || (*m == 0xEE && p.starts_with(b"Adobe")))
        })
    }

    fn jfif_density(&self) -> Option<PixelDensity> {
        let (_, p) = self
            .segments
            .iter()
            .find(|(m, p)| *m == 0xE0 && p.starts_with(b"JFIF\0"))?;
        if p.len() < 12 {
            return None;
        }
        let unit = match p[7] {
            1 => PixelDensityUnit::Inches,
            2 => PixelDensityUnit::Centimeters,
            _ => PixelDensityUnit::PixelAspectRatio,
        };
        let x = u16::from_be_bytes([p[8], p[9]]);
        let y = u16::from_be_bytes([p[10], p[11]]);
        (x > 0 && y > 0).then_some(PixelDensity { unit, x, y })
    }

    fn has_mpf(&self) -> bool {
        self.segments
            .iter()
            .any(|(m, p)| *m == 0xE2 && p.starts_with(b"MPF\0"))
    }
}

/// Standard IJG / JPEG Annex K luminance table (order does not matter for its sum).
const STD_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// Estimates the IJG quality (1..=100) a quantization table was made with: the IJG encoder
/// scales the standard table by `S` percent, where `S = 5000/q` below 50 and `200 - 2q` above.
/// `S` is recovered from the ratio of table sums and inverted.
pub fn estimate_quality(table: &[u16; 64]) -> f64 {
    let sum: f64 = table.iter().map(|&v| f64::from(v)).sum();
    let std: f64 = STD_LUMA.iter().map(|&v| f64::from(v)).sum();
    let s = sum * 100.0 / std;
    let q = if s <= 100.0 {
        (200.0 - s) / 2.0
    } else {
        5000.0 / s
    };
    q.clamp(1.0, 100.0)
}

/// Parses markers up to the first scan only (enough for quality and size). Does not look for
/// trailing data.
pub fn parse_header(data: &[u8]) -> Result<JpegInfo, String> {
    parse(data, false)
}

/// Parses the whole file, walking every scan, to also find data after the EOI marker.
pub fn parse_jpeg(data: &[u8]) -> Result<JpegInfo, String> {
    parse(data, true)
}

fn parse(data: &[u8], full: bool) -> Result<JpegInfo, String> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err("not a JPEG file".into());
    }
    let mut info = JpegInfo {
        width: 0,
        height: 0,
        sof: 0,
        progressive: false,
        precision: 0,
        components: Vec::new(),
        qtables: [None; 4],
        quality: None,
        segments: Vec::new(),
        trailing_bytes: 0,
    };
    let mut pos = 2usize;
    let mut saw_scan = false;
    let mut end = None;
    while pos < data.len() {
        if data[pos] != 0xFF {
            return Err(format!("expected marker at byte {pos}"));
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1; // fill bytes
        }
        let Some(&m) = data.get(pos) else { break };
        pos += 1;
        match m {
            0xD9 => {
                end = Some(pos);
                break;
            }
            0xD0..=0xD7 | 0x01 => continue,
            _ => {}
        }
        let len = data
            .get(pos..pos + 2)
            .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
            .ok_or("truncated marker length")?;
        if len < 2 || pos + len > data.len() {
            return Err(format!("bad length for marker FF{m:02X}"));
        }
        let payload = &data[pos + 2..pos + len];
        pos += len;
        match m {
            0xDB => parse_dqt(payload, &mut info.qtables)?,
            0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => {
                if payload.len() < 6 {
                    return Err("short SOF".into());
                }
                info.sof = m;
                info.progressive = matches!(m, 0xC2 | 0xC6 | 0xCA | 0xCE);
                info.precision = payload[0];
                info.height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
                info.width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
                let n = usize::from(payload[5]);
                if payload.len() < 6 + 3 * n || n == 0 {
                    return Err("short SOF component list".into());
                }
                info.components = payload[6..6 + 3 * n]
                    .as_chunks::<3>().0.iter()
                    .map(|c| Component {
                        id: c[0],
                        h: c[1] >> 4,
                        v: c[1] & 0xF,
                        tq: c[2] & 3,
                    })
                    .collect();
            }
            0xE0..=0xEF | 0xFE if !saw_scan => info.segments.push((m, payload.to_vec())),
            0xDA => {
                saw_scan = true;
                if !full {
                    break;
                }
                pos = skip_entropy_data(data, pos);
            }
            _ => {}
        }
    }
    if info.sof == 0 || info.width == 0 || info.height == 0 {
        return Err("no image header (SOF) found".into());
    }
    if full {
        let end = end.ok_or("missing end-of-image marker (truncated file)")?;
        info.trailing_bytes = data[end..].iter().filter(|&&b| b != 0).count();
        if info.has_mpf() && info.trailing_bytes == 0 {
            info.trailing_bytes = 1; // MPF offsets point past EOI; never rewrite such files
        }
    }
    let luma_slot = usize::from(info.components[0].tq);
    info.quality = info.qtables[luma_slot].as_ref().map(estimate_quality);
    Ok(info)
}

fn parse_dqt(mut p: &[u8], tables: &mut [Option<[u16; 64]>; 4]) -> Result<(), String> {
    while !p.is_empty() {
        let pq = p[0] >> 4;
        let tq = usize::from(p[0] & 0xF);
        if tq > 3 {
            return Err("bad DQT table id".into());
        }
        let width = if pq == 0 { 1 } else { 2 };
        let body = p.get(1..1 + 64 * width).ok_or("short DQT")?;
        let mut t = [0u16; 64];
        for (i, v) in t.iter_mut().enumerate() {
            *v = if width == 1 {
                u16::from(body[i])
            } else {
                u16::from_be_bytes([body[2 * i], body[2 * i + 1]])
            };
        }
        tables[tq] = Some(t);
        p = &p[1 + 64 * width..];
    }
    Ok(())
}

/// Returns the position of the next real marker (0xFF followed by a non-zero, non-RST byte).
fn skip_entropy_data(data: &[u8], mut pos: usize) -> usize {
    while pos + 1 < data.len() {
        if data[pos] == 0xFF {
            let next = data[pos + 1];
            if next != 0 && !(0xD0..=0xD7).contains(&next) && next != 0xFF {
                return pos;
            }
        }
        pos += 1;
    }
    data.len()
}

// ---------------------------------------------------------------------------------------------
// libjpeg (mozjpeg) calls. libjpeg reports fatal errors through `error_exit`, which must not
// return; mozjpeg-sys is built with unwinding support, so errors unwind back to `catch_unwind`.
// Warnings (corrupt data, premature end) are made fatal too: a damaged source is never
// re-encoded and a damaged candidate never verifies.
// ---------------------------------------------------------------------------------------------

fn strict_error_mgr() -> ffi::jpeg_error_mgr {
    // SAFETY: jpeg_error_mgr is a plain C struct; jpeg_std_error fills every field.
    unsafe {
        let mut err: ffi::jpeg_error_mgr = std::mem::zeroed();
        ffi::jpeg_std_error(&mut err);
        err.error_exit = Some(unwind_error_exit);
        err.emit_message = Some(unwind_on_warning);
        err.output_message = Some(silent_output);
        err
    }
}

fn libjpeg_message(cinfo: &mut ffi::jpeg_common_struct) -> String {
    // SAFETY: `err` was set by us; format_message writes at most JMSG_LENGTH_MAX (80) bytes.
    unsafe {
        let Some(err) = cinfo.err.as_ref() else {
            return "libjpeg error".into();
        };
        let code = err.msg_code;
        let Some(fmt) = err.format_message else {
            return format!("libjpeg error {code}");
        };
        let mut buf = [0u8; 80];
        // The binding declares the buffer as `&[u8; 80]`, but C writes into it.
        let fmt: unsafe extern "C-unwind" fn(&mut ffi::jpeg_common_struct, &mut [u8; 80]) =
            std::mem::transmute(fmt);
        fmt(cinfo, &mut buf);
        let text = buf.split(|&c| c == 0).next().unwrap_or_default();
        format!("libjpeg: {}", String::from_utf8_lossy(text))
    }
}

extern "C-unwind" fn unwind_error_exit(cinfo: &mut ffi::jpeg_common_struct) {
    let msg = libjpeg_message(cinfo);
    std::panic::resume_unwind(Box::new(msg));
}

extern "C-unwind" fn unwind_on_warning(cinfo: &mut ffi::jpeg_common_struct, level: c_int) {
    if level < 0 {
        let msg = libjpeg_message(cinfo);
        std::panic::resume_unwind(Box::new(msg));
    }
}

extern "C-unwind" fn silent_output(_cinfo: &mut ffi::jpeg_common_struct) {}

/// Runs libjpeg work, turning unwinds from the error handlers into `Err`.
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => Err(payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "libjpeg failed".into())),
    }
}

fn io_err(e: std::io::Error) -> String {
    format!("libjpeg: {e}")
}

/// Cap decoded pixel buffer size to guard against decompression bombs (512 MiB).
const MAX_DECODED_BYTES: usize = 512 << 20;

fn check_decoded_size(w: usize, h: usize, comps: usize) -> Result<usize, String> {
    let bytes = w
        .checked_mul(h)
        .and_then(|p| p.checked_mul(comps))
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    if bytes > MAX_DECODED_BYTES {
        return Err(format!("image too large to decode ({w}x{h})"));
    }
    Ok(bytes)
}

/// Decodes to pixels with the strict error manager. Returns (width, height, components, pixels).
fn decode_pixels(data: &[u8], gray: bool) -> Result<(usize, usize, usize, Vec<u8>), String> {
    guarded(|| {
        let mut d = Decompress::builder()
            .with_err(strict_error_mgr())
            .from_mem(data)
            .map_err(io_err)?;
        d.do_block_smoothing(false);
        let comps = if gray { 1 } else { 3 };
        let expected = check_decoded_size(d.width(), d.height(), comps)?;
        let mut s = if gray { d.grayscale() } else { d.rgb() }.map_err(io_err)?;
        let (w, h) = (s.width(), s.height());
        let pixels: Vec<u8> = s.read_scanlines::<u8>().map_err(io_err)?;
        s.finish().map_err(io_err)?;
        if pixels.len() != expected {
            return Err("image decoded only partially".into());
        }
        Ok((w, h, comps, pixels))
    })
}

/// Lossy path: decode and encode again at `quality` with standard IJG tables.
fn reencode(data: &[u8], info: &JpegInfo, quality: u8) -> Result<Vec<u8>, String> {
    let gray = info.components.len() == 1;
    let (w, h, _, pixels) = decode_pixels(data, gray)?;
    let q = f32::from(quality.clamp(1, 100));
    guarded(|| {
        let mut c = Compress::new(if gray {
            ColorSpace::JCS_GRAYSCALE
        } else {
            ColorSpace::JCS_RGB
        });
        c.set_size(w, h);
        c.set_luma_qtable(&AnnexK_Luma.scaled(q, q));
        if !gray {
            c.set_chroma_qtable(&AnnexK_Chroma.scaled(q, q));
            let (cb, cr) = chroma_pixel_sizes(&info.components);
            c.set_chroma_sampling_pixel_sizes(cb, cr);
        }
        c.set_optimize_coding(true);
        c.set_optimize_scans(true);
        c.set_progressive_mode();
        if let Some(d) = info.jfif_density() {
            c.set_pixel_density(d);
        }
        let mut s = c
            .start_compress(Vec::with_capacity(data.len()))
            .map_err(io_err)?;
        for (m, payload) in info.segments_to_copy() {
            let marker = if *m == 0xFE {
                Marker::COM
            } else {
                Marker::APP(m - 0xE0)
            };
            s.write_marker(marker, payload);
        }
        s.write_scanlines(&pixels).map_err(io_err)?;
        s.finish().map_err(io_err)
    })
}

/// Chroma "pixel sizes" (luma pixels per chroma sample) matching the source's subsampling,
/// so a 4:4:4 source stays 4:4:4. Falls back to 4:2:0 for unusual layouts.
fn chroma_pixel_sizes(comps: &[Component]) -> ((u8, u8), (u8, u8)) {
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1).max(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1).max(1);
    let size = |c: &Component| {
        if c.h == 0 || c.v == 0 || hmax % c.h != 0 || vmax % c.v != 0 {
            return None;
        }
        let s = (hmax / c.h, vmax / c.v);
        (s.0 <= 2 && s.1 <= 2).then_some(s)
    };
    match (
        comps.first().map(|c| (c.h, c.v)),
        comps.get(1).and_then(size),
        comps.get(2).and_then(size),
    ) {
        (Some((lh, lv)), Some(cb), Some(cr)) if lh == hmax && lv == vmax => (cb, cr),
        _ => ((2, 2), (2, 2)),
    }
}

/// RAII owner for the libjpeg structs and the malloc'd output buffer of the lossless path.
/// Boxed so the pointers libjpeg keeps (error manager, output buffer) stay valid.
struct Transcoder {
    src: Box<ffi::jpeg_decompress_struct>,
    dst: Box<ffi::jpeg_compress_struct>,
    _src_err: Box<ffi::jpeg_error_mgr>,
    _dst_err: Box<ffi::jpeg_error_mgr>,
    out_buf: Box<*mut u8>,
    out_len: Box<c_ulong>,
}

impl Transcoder {
    fn new() -> Self {
        // SAFETY: zeroed structs are what jpeg_create_* expects; err pointers are set first.
        unsafe {
            let mut src_err = Box::new(strict_error_mgr());
            let mut dst_err = Box::new(strict_error_mgr());
            let mut src: Box<ffi::jpeg_decompress_struct> = Box::new(std::mem::zeroed());
            let mut dst: Box<ffi::jpeg_compress_struct> = Box::new(std::mem::zeroed());
            src.common.err = &mut *src_err;
            dst.common.err = &mut *dst_err;
            ffi::jpeg_create_decompress(&mut *src);
            ffi::jpeg_create_compress(&mut *dst);
            Self {
                src,
                dst,
                _src_err: src_err,
                _dst_err: dst_err,
                out_buf: Box::new(ptr::null_mut()),
                out_len: Box::new(0),
            }
        }
    }
}

impl Drop for Transcoder {
    fn drop(&mut self) {
        // SAFETY: both structs were created in `new`; destroy is valid in any state.
        // jpeg_mem_dest's buffer is malloc'd outside libjpeg's pools, so it is freed here.
        unsafe {
            ffi::jpeg_destroy_compress(&mut self.dst);
            ffi::jpeg_destroy_decompress(&mut self.src);
            if !self.out_buf.is_null() {
                libc::free(self.out_buf.cast());
            }
        }
    }
}

/// Lossless path: copy DCT coefficients into a progressive, Huffman-optimized file.
fn transcode_lossless(data: &[u8], info: &JpegInfo) -> Result<Vec<u8>, String> {
    guarded(|| {
        let mut t = Transcoder::new();
        // SAFETY: standard jpegtran sequence; `data` outlives `t`; every libjpeg error unwinds
        // to `guarded`, and `t`'s Drop releases everything on both paths.
        unsafe {
            let in_len = c_ulong::try_from(data.len()).map_err(|_| "input too large".to_string())?;
            ffi::jpeg_mem_src(&mut t.src, data.as_ptr(), in_len);
            ffi::jpeg_read_header(&mut t.src, 1);
            check_decoded_size(
                t.src.image_width as usize,
                t.src.image_height as usize,
                t.src.num_components.max(1) as usize,
            )?;
            let coefs = ffi::jpeg_read_coefficients(&mut t.src);
            if coefs.is_null() {
                return Err("libjpeg could not read coefficients".into());
            }
            ffi::jpeg_copy_critical_parameters(&t.src, &mut t.dst);
            t.dst.optimize_coding = 1;
            ffi::jpeg_simple_progression(&mut t.dst);
            ffi::jpeg_mem_dest(&mut t.dst, &mut *t.out_buf, &mut *t.out_len);
            ffi::jpeg_write_coefficients(&mut t.dst, coefs);
            for (m, payload) in info.segments_to_copy() {
                ffi::jpeg_write_marker(
                    &mut t.dst,
                    c_int::from(*m),
                    payload.as_ptr(),
                    payload.len() as c_uint,
                );
            }
            ffi::jpeg_finish_compress(&mut t.dst);
            ffi::jpeg_finish_decompress(&mut t.src);
            if t.out_buf.is_null() {
                return Err("libjpeg produced no output".into());
            }
            let len = usize::try_from(*t.out_len).map_err(|_| "output too large".to_string())?;
            Ok(std::slice::from_raw_parts(*t.out_buf, len).to_vec())
        }
    })
}

/// Checks that `candidate` is a complete JPEG of the same size as `original`. When both use
/// the same quantization tables and sampling (lossless transcode), the pixels must also be
/// bit-identical.
pub fn verify_jpegs(original: &[u8], candidate: &[u8]) -> Result<(), String> {
    let a = parse_jpeg(original).map_err(|e| format!("original: {e}"))?;
    let b = parse_jpeg(candidate).map_err(|e| format!("candidate: {e}"))?;
    if (a.width, a.height) != (b.width, b.height) {
        return Err(format!(
            "size changed: {}x{} -> {}x{}",
            a.width, a.height, b.width, b.height
        ));
    }
    if a.components.len() != b.components.len() {
        return Err("number of color components changed".into());
    }
    let gray = b.components.len() == 1;
    let comps_match = b.components.len() <= 3;
    let (w, h, _, pb) = if comps_match {
        decode_pixels(candidate, gray).map_err(|e| format!("candidate: {e}"))?
    } else {
        // CMYK/YCCK: only the lossless path produces these; a coefficient-level transcode
        // is checked by a full decode to CMYK through the same strict decoder.
        decode_cmyk(candidate).map_err(|e| format!("candidate: {e}"))?
    };
    if (w as u32, h as u32) != (b.width, b.height) {
        return Err("candidate decoded to a different size".into());
    }
    let same_coding = a.qtables == b.qtables
        && a.components
            .iter()
            .zip(&b.components)
            .all(|(x, y)| (x.h, x.v, x.tq) == (y.h, y.v, y.tq));
    if same_coding {
        let (_, _, _, pa) = if comps_match {
            decode_pixels(original, gray).map_err(|e| format!("original: {e}"))?
        } else {
            decode_cmyk(original).map_err(|e| format!("original: {e}"))?
        };
        if pa != pb {
            return Err("lossless transcode changed pixels".into());
        }
    }
    Ok(())
}

fn decode_cmyk(data: &[u8]) -> Result<(usize, usize, usize, Vec<u8>), String> {
    guarded(|| {
        let mut d = Decompress::builder()
            .with_err(strict_error_mgr())
            .from_mem(data)
            .map_err(io_err)?;
        d.do_block_smoothing(false);
        let expected = check_decoded_size(d.width(), d.height(), 4)?;
        let mut s = d.to_colorspace(ColorSpace::JCS_CMYK).map_err(io_err)?;
        let (w, h) = (s.width(), s.height());
        let pixels: Vec<u8> = s.read_scanlines::<u8>().map_err(io_err)?;
        s.finish().map_err(io_err)?;
        if pixels.len() != expected {
            return Err("image decoded only partially".into());
        }
        Ok((w, h, 4, pixels))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ExtendedColorType;
    use image::codecs::jpeg::JpegEncoder;

    /// A photo-like test image: smooth gradients, waves and mild noise.
    fn photo_like(w: u32, h: u32, channels: u32) -> Vec<u8> {
        let mut seed = 0x1234_5678u32;
        let mut px = Vec::with_capacity((w * h * channels) as usize);
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 24) as i32 % 9) - 4;
                let (fx, fy) = (x as f32, y as f32);
                let wave = ((fx / 23.0).sin() * (fy / 31.0).cos() * 40.0) as i32;
                let base = [
                    (x * 200 / w) as i32 + wave,
                    (y * 200 / h) as i32 - wave / 2,
                    ((x + y) * 160 / (w + h)) as i32 + 40,
                ];
                for b in base.iter().take(channels as usize) {
                    px.push((b + noise).clamp(0, 255) as u8);
                }
            }
        }
        px
    }

    fn encode(w: u32, h: u32, quality: u8, gray: bool) -> Vec<u8> {
        let (ch, ty) = if gray {
            (1, ExtendedColorType::L8)
        } else {
            (3, ExtendedColorType::Rgb8)
        };
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(&mut buf, quality)
            .encode(&photo_like(w, h, ch), w, h, ty)
            .unwrap();
        buf
    }

    fn exif_orientation_6() -> Vec<u8> {
        let mut p = b"Exif\0\0II*\0".to_vec();
        p.extend_from_slice(&8u32.to_le_bytes());
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        p.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&[6, 0, 0, 0]); // rotate 90 CW
        p.extend_from_slice(&0u32.to_le_bytes());
        p
    }

    fn xmp() -> Vec<u8> {
        let mut p = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        p.extend_from_slice(b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF/></x:xmpmeta>");
        p
    }

    fn icc() -> Vec<u8> {
        let mut p = b"ICC_PROFILE\0\x01\x01".to_vec();
        p.extend((0..2000u32).map(|i| (i * 7) as u8));
        p
    }

    /// Inserts APPn segments right after SOI and the JFIF APP0, where cameras put them.
    fn with_segments(jpeg: &[u8], segs: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut at = 2;
        if jpeg[2..4] == [0xFF, 0xE0] {
            at = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
        }
        let mut out = jpeg[..at].to_vec();
        for (m, p) in segs {
            out.extend_from_slice(&[0xFF, *m]);
            out.extend_from_slice(&((p.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(p);
        }
        out.extend_from_slice(&jpeg[at..]);
        out
    }

    fn camera_jpeg(dir: &Path, name: &str, quality: u8) -> std::path::PathBuf {
        let data = encode(2000, 1500, quality, false);
        let data = with_segments(
            &data,
            &[(0xE1, exif_orientation_6()), (0xE1, xmp()), (0xE2, icc())],
        );
        let p = dir.join(name);
        fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn quality_estimate_matches_encoder_setting() {
        for q in [30u8, 50, 75, 90, 95] {
            let info = parse_jpeg(&encode(128, 128, q, false)).unwrap();
            let est = info.quality.unwrap();
            assert!(
                (est - f64::from(q)).abs() <= 5.0,
                "q={q} estimated {est:.1}"
            );
        }
    }

    #[test]
    fn reencodes_high_quality_jpeg_and_keeps_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let input = camera_jpeg(dir.path(), "camera.jpg", 95);
        let output = crate::temp_output_for(&input);
        let s = JpegShrinker::default();
        assert!(s.accepts(&input));
        assert_eq!(s.estimate_ratio(&input), 0.7);

        let c = s.shrink(&input, &output).expect("shrink");
        assert!(c.lossy);
        let (before, after) = (
            fs::metadata(&input).unwrap().len(),
            fs::metadata(&output).unwrap().len(),
        );
        eprintln!(
            "jpeg q95 2000x1500 -> q82: {before} -> {after} bytes ({:.1}% saved)",
            100.0 * (1.0 - after as f64 / before as f64)
        );
        assert!(after < before);
        s.verify(&input, &output).expect("verify");

        let out = parse_jpeg(&fs::read(&output).unwrap()).unwrap();
        assert!(out.progressive);
        assert_eq!((out.width, out.height), (2000, 1500));
        for (m, p) in [(0xE1, exif_orientation_6()), (0xE1, xmp()), (0xE2, icc())] {
            assert!(
                out.segments.contains(&(m, p)),
                "marker FF{m:02X} kept byte for byte"
            );
        }
        let jfif = out
            .segments
            .iter()
            .filter(|(m, p)| *m == 0xE0 && p.starts_with(b"JFIF"))
            .count();
        assert_eq!(jfif, 1, "exactly one JFIF header");
        let q = out.quality.unwrap();
        assert!((q - 82.0).abs() <= 2.0, "output estimates at {q:.1}");

        // Running again must not re-encode a second time.
        let again = dir.path().join("again.jpg");
        match s.shrink(&output, &again) {
            Ok(c) => assert!(!c.lossy),
            Err(Skip::NotWorthIt(_)) => {}
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn grayscale_high_quality_reencodes() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("gray.jpg");
        fs::write(&input, encode(800, 600, 95, true)).unwrap();
        let output = crate::temp_output_for(&input);
        let s = JpegShrinker::default();
        assert!(s.shrink(&input, &output).unwrap().lossy);
        s.verify(&input, &output).unwrap();
    }

    #[test]
    fn low_quality_jpeg_is_not_reencoded() {
        let dir = tempfile::tempdir().unwrap();
        let input = camera_jpeg(dir.path(), "low.jpg", 70);
        let output = crate::temp_output_for(&input);
        let lossy_only = JpegShrinker {
            allow_lossless: false,
            ..Default::default()
        };
        assert_eq!(lossy_only.estimate_ratio(&input), 1.0);
        match lossy_only.shrink(&input, &output) {
            Err(Skip::NotWorthIt(why)) => assert!(why.contains("quality"), "{why}"),
            other => panic!("expected skip, got {other:?}"),
        }
        assert!(!output.exists());
    }

    #[test]
    fn lossless_transcode_is_pixel_identical_and_keeps_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let input = camera_jpeg(dir.path(), "low.jpg", 70);
        let output = crate::temp_output_for(&input);
        let s = JpegShrinker::default();
        assert_eq!(s.estimate_ratio(&input), 0.93);
        let c = s.shrink(&input, &output).expect("lossless transcode");
        assert!(!c.lossy);
        let (before, after) = (
            fs::metadata(&input).unwrap().len(),
            fs::metadata(&output).unwrap().len(),
        );
        eprintln!(
            "jpeg q70 2000x1500 lossless progressive: {before} -> {after} bytes ({:.1}% saved)",
            100.0 * (1.0 - after as f64 / before as f64)
        );
        // verify() demands bit-identical pixels when quant tables and sampling are unchanged.
        s.verify(&input, &output).expect("verify");
        let (a, b) = (
            parse_jpeg(&fs::read(&input).unwrap()).unwrap(),
            parse_jpeg(&fs::read(&output).unwrap()).unwrap(),
        );
        assert_eq!(a.qtables, b.qtables);
        assert!(b.progressive);
        assert!(b.segments.contains(&(0xE1, exif_orientation_6())));
        assert!(b.segments.contains(&(0xE2, icc())));
    }

    #[test]
    fn data_after_end_of_image_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = encode(256, 256, 95, false);
        data.extend_from_slice(b"\0\0\0\x18ftypmp42 pretend motion photo video");
        let input = dir.path().join("motion.jpg");
        fs::write(&input, data).unwrap();
        let output = crate::temp_output_for(&input);
        assert!(matches!(
            JpegShrinker::default().shrink(&input, &output),
            Err(Skip::NotWorthIt(_))
        ));
    }

    #[test]
    fn verify_rejects_truncated_or_corrupt_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let input = camera_jpeg(dir.path(), "c.jpg", 95);
        let output = crate::temp_output_for(&input);
        let s = JpegShrinker::default();
        s.shrink(&input, &output).unwrap();
        let good = fs::read(&output).unwrap();

        let truncated = dir.path().join("trunc.jpg");
        fs::write(&truncated, &good[..good.len() * 2 / 3]).unwrap();
        assert!(s.verify(&input, &truncated).is_err());

        let other_size = dir.path().join("small.jpg");
        fs::write(&other_size, encode(640, 480, 82, false)).unwrap();
        assert!(
            s.verify(&input, &other_size)
                .unwrap_err()
                .contains("size changed")
        );
    }

    #[test]
    fn garbage_is_rejected_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("bad.jpg");
        let mut data = encode(256, 256, 95, false);
        let n = data.len();
        data[n / 2..n / 2 + 200].iter_mut().for_each(|b| *b = 0x5A);
        fs::write(&input, &data).unwrap();
        let output = crate::temp_output_for(&input);
        // Corrupt entropy data: libjpeg warns, the strict handler turns that into a failure.
        assert!(JpegShrinker::default().shrink(&input, &output).is_err());
        fs::write(&input, b"not a jpeg").unwrap();
        assert!(JpegShrinker::default().shrink(&input, &output).is_err());
        assert_eq!(JpegShrinker::default().estimate_ratio(&input), 1.0);
    }

    #[test]
    fn check_decoded_size_rejects_bombs_and_overflow() {
        assert!(check_decoded_size(20_000, 20_000, 3).is_err());
        assert!(check_decoded_size(usize::MAX, 2, 3).is_err());
        assert_eq!(check_decoded_size(1920, 1080, 3).unwrap(), 1920 * 1080 * 3);
    }
}
