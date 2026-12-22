//! PDF pages rendered by Windows itself (Windows.Data.Pdf, part of the OS: no extra DLL).
//! Runs on a dedicated MTA worker thread so the open `PdfDocument` stays cached across page
//! turns and WinRT MTA never clashes with STA Shell calls on caller threads.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};

use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::StorageFile;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::HSTRING;

use super::Pixels;

enum Cmd {
    Render {
        path: PathBuf,
        page: u32,
        max: u32,
        reply: mpsc::Sender<Result<(Pixels, u32), String>>,
    },
    Clear,
}

static TX: OnceLock<mpsc::Sender<Cmd>> = OnceLock::new();

fn worker() -> &'static mpsc::Sender<Cmd> {
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let _ = std::thread::Builder::new().name("preview-pdf".into()).spawn(move || {
            // SAFETY: this dedicated worker thread owns its WinRT MTA initialization and uninitializes before exit.
            let inited = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };
            let mut cached: Option<(PathBuf, PdfDocument)> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    Cmd::Render { path, page, max, reply } => {
                        let res = render_cached(&mut cached, &path, page, max)
                            .map_err(|e| e.message().to_string());
                        let _ = reply.send(res);
                    }
                    Cmd::Clear => {
                        cached = None;
                    }
                }
            }
            drop(cached);
            if inited {
                // SAFETY: matches the successful RoInitialize on this thread.
                unsafe { RoUninitialize() };
            }
        });
        tx
    })
}

/// Drops any cached `PdfDocument` so its Windows file handle is released immediately.
pub fn clear() {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Cmd::Clear);
    }
}

/// Page `page` (from 0, clamped to the last) at most `max` pixels on its long side, and the
/// page count.
pub fn render(path: &Path, page: u32, max: u32) -> Result<(Pixels, u32), String> {
    let (reply, rx) = mpsc::channel();
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    worker()
        .send(Cmd::Render { path: abs, page, max, reply })
        .map_err(|_| "PDF renderer is unavailable".to_string())?;
    rx.recv().map_err(|_| "PDF renderer stopped".to_string())?
}

fn render_cached(
    cached: &mut Option<(PathBuf, PdfDocument)>,
    abs: &Path,
    page: u32,
    max: u32,
) -> windows::core::Result<(Pixels, u32)> {
    let doc = match cached {
        Some((p, d)) if p == abs => d,
        slot => {
            let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(abs))?.join()?;
            let d = PdfDocument::LoadFromFileAsync(&file)?.join()?;
            &slot.insert((abs.to_path_buf(), d)).1
        }
    };
    let pages = doc.PageCount()?;
    if pages == 0 {
        return Err(windows::core::Error::new(windows::core::HRESULT(-1), "the PDF has no pages"));
    }
    let p = doc.GetPage(page.min(pages - 1))?;
    let size = p.Size()?;
    let (w, h) = fit(size.Width, size.Height, max);
    let opts = PdfPageRenderOptions::new()?;
    opts.SetDestinationWidth(w)?;
    opts.SetDestinationHeight(h)?;
    let stream = InMemoryRandomAccessStream::new()?;
    p.RenderWithOptionsToStreamAsync(&stream, &opts)?.join()?;
    let n = stream.Size()? as u32;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    reader.LoadAsync(n)?.join()?;
    let mut bytes = vec![0u8; n as usize];
    reader.ReadBytes(&mut bytes)?;
    let px = super::picture::decode(&bytes, max)
        .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e))?;
    Ok((px, pages))
}

/// Page size in points to pixels: the long side `max`, the shape kept.
pub fn fit(w: f32, h: f32, max: u32) -> (u32, u32) {
    let (w, h) = (f64::from(w.max(1.0)), f64::from(h.max(1.0)));
    let s = f64::from(max) / w.max(h);
    ((w * s).round().max(1.0) as u32, (h * s).round().max(1.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_fit_the_box() {
        assert_eq!(fit(612.0, 792.0, 1600), (1236, 1600));
        assert_eq!(fit(842.0, 595.0, 1000), (1000, 707));
        assert_eq!(fit(0.0, 0.0, 10), (10, 10));
    }

    #[test]
    fn renders_a_pdf_page_with_windows() {
        let dir = std::env::temp_dir().join(format!("lostbyte-preview-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("one.pdf");
        std::fs::write(&p, tiny_pdf()).unwrap();
        let (px, pages) = render(&p, 5, 400).unwrap();
        assert_eq!(pages, 1);
        assert_eq!(px.height(), 400);
        assert!(px.as_slice().iter().any(|c| c.r < 100), "the black box is drawn");
        std::fs::write(dir.join("bad.pdf"), b"%PDF-1.4 nope").unwrap();
        assert!(render(&dir.join("bad.pdf"), 0, 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One page with a filled black box.
    fn tiny_pdf() -> Vec<u8> {
        let content = b"0 0 0 rg 50 50 100 100 re f";
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{}\nendstream", content.len(), String::from_utf8_lossy(content)),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).bytes());
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).bytes());
        for o in offsets {
            out.extend(format!("{o:010} 00000 n \n").bytes());
        }
        out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).bytes());
        out
    }
}
