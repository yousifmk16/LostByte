//! The thumbnail (or big icon) Explorer shows for any file, through IShellItemImageFactory.

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDIBits, GetObjectW, HGDIOBJ,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT};
use windows::core::HSTRING;

use super::Pixels;

struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the matching CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Explorer's picture of `path`, at most `size` pixels on a side.
pub fn thumbnail(path: &Path, size: i32) -> Result<Pixels, String> {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // SAFETY: COM is joined on this worker thread before any shell call and uninitialized on drop;
    // every handle made here is released before returning, and the pixel buffer is sized for the bitmap.
    unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(abs.as_path()), None).map_err(|e| e.message().to_string())?;
        let bmp = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_RESIZETOFIT).map_err(|e| e.message().to_string())?;
        drop(factory);
        let obj = HGDIOBJ(bmp.0);
        let mut bm = BITMAP::default();
        let got = GetObjectW(obj, std::mem::size_of::<BITMAP>() as i32, Some((&raw mut bm).cast::<c_void>()));
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        if got == 0 || w <= 0 || h <= 0 {
            let _ = DeleteObject(obj);
            return Err("no thumbnail".into());
        }
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(dc, bmp, 0, h as u32, Some(buf.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(obj);
        if lines == 0 {
            return Err("could not read the thumbnail".into());
        }
        bgra_to_rgba(&mut buf);
        Ok(Pixels::clone_from_slice(&buf, w as u32, h as u32))
    }
}

/// Shell bitmaps are premultiplied BGRA, or BGR with alpha 0 for photos.
pub fn bgra_to_rgba(buf: &mut [u8]) {
    let opaque = buf.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
    for p in buf.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        if opaque {
            p[3] = 255;
        } else if p[3] > 0 && p[3] < 255 {
            let a = u16::from(p[3]);
            for c in &mut p[..3] {
                *c = ((u16::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_swapped_and_alpha_undone() {
        let mut photo = vec![1, 2, 3, 0, 4, 5, 6, 0];
        bgra_to_rgba(&mut photo);
        assert_eq!(photo, vec![3, 2, 1, 255, 6, 5, 4, 255]);
        let mut icon = vec![0, 0, 0, 0, 64, 32, 16, 128, 9, 9, 9, 255];
        bgra_to_rgba(&mut icon);
        assert_eq!(&icon[4..8], &[32, 64, 128, 128]);
        assert_eq!(&icon[8..], &[9, 9, 9, 255]);
    }

    #[test]
    fn explorer_has_a_picture_for_a_text_file() {
        let p = std::env::temp_dir().join(format!("lostbyte-preview-shell-{}.txt", std::process::id()));
        std::fs::write(&p, b"hello").unwrap();
        let px = thumbnail(&p, 96).unwrap();
        assert!(px.width() > 0 && px.width() <= 96);
        let _ = std::fs::remove_file(&p);
    }
}
