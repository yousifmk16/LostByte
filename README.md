# LostByte

Fast Windows disk analyzer, media shrinker, and cleanup utility built with Rust and Slint.

## Features

- **Two pages:** **Free up** lists what you can get back, with ticks and one button. **Explore** shows your drive as named blocks you can walk through. A switch at the top changes between them, and LostByte opens on the one you used last.
- **Fast Disk Analyzer (NTFS MFT + Treemap):** Reads the NTFS Master File Table directly when run as administrator (with automatic folder-walk fallback for standard users), combines multiple drives in one view, and renders an interactive treemap with a compact 20-byte-per-node memory footprint and block-compressed names (~7–10 MB working set).
- **Shrink (Media & PDF Compression):** Compress videos (AV1, H.265, H.264 — Fast & Slow modes, optional Expert Mode with CRF, speed preset, and audio bitrate controls), JPEG/PNG images, and PDFs in place while keeping original names, dates, and metadata. LostByte detects what kind of video each file is (phone, screen, game, film, animation, HDR) and tests short samples to find the smallest version that still looks the same; each video can also have its own settings. Game/app videos start unchecked, and files and nested folders can be dragged in.
- **Live CPU Control:** Auto-detects your PC's logical processor count and lets you cap encoding CPU usage live (1%–100%) using Windows Job Objects.
- **Clean-up & History:** **Free up** also lists temporary files, build folders (Cargo, npm), big old files and the Recycle Bin. **History** shows every change LostByte made to your files, and undoes it as long as the original is still in the Recycle Bin.
- **Themes & Accessibility:** Eight color themes, each light, dark or like Windows, with configurable UI scale, density, and motion preferences.

## Requirements

- **OS:** Windows 10 or Windows 11 (64-bit)
- **Administrator privileges:** LostByte always runs as administrator (Windows will show a UAC prompt on launch) so NTFS MFT scans read volumes directly and system temporary files can be cleaned.
- **Optional sidecars (included in the Portable ZIP):**
  - `ffmpeg.exe` & `ffprobe.exe` (in `ffmpeg\` subfolder or on `PATH`) for video shrinking
  - `qpdf.exe` + DLLs (in `qpdf\` subfolder or on `PATH`) for PDF shrinking

## Quick Start

Choose whichever release asset suits you best:

1. **Portable ZIP (`LostByte.zip`) — Recommended**
   Extract the archive anywhere and run `LostByte\lostbyte.exe`. Includes `ffmpeg`, `ffprobe`, and `qpdf` bundled so every feature (including video and PDF shrinking) works out of the box with zero extra installs.
2. **Standalone EXE (`lostbyte-standalone.exe`)**
   Single lightweight executable (about 28 MB) with zero installation. Disk analysis, temp-file cleanup, and JPEG/PNG shrinking work out of the box; uses `ffmpeg`/`ffprobe`/`qpdf` from `PATH` or adjacent `ffmpeg\` and `qpdf\` subfolders if present.
3. **Slim Bundle (`-Slim` package script flag)**
   Run `scripts\package.ps1 -Zip -Slim` if you want a smaller portable ZIP without FFmpeg bundled.

## Building from Source

Requires Rust (stable MSVC toolchain) and Visual Studio Build Tools on Windows:

```powershell
cargo build --workspace --release
```

To package both the standalone executable and the portable ZIP (requires `ffmpeg`, `ffprobe`, and `qpdf` on `PATH` or passed via `-FfmpegDir` / `-QpdfDir`):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Zip
```

## License

LostByte is free software released under the [GNU General Public License v3.0 or later](LICENSE).
Bundled third-party executables (`ffmpeg`, `qpdf`) are run as separate processes; see `licenses\SOURCES.txt` in the portable release package for their licenses and source links.

LostByte is built with [Slint](https://slint.dev) (used under the GNU GPL v3), [mozjpeg](https://github.com/mozilla/mozjpeg), [oxipng](https://github.com/oxipng/oxipng), [lopdf](https://github.com/J-F-Liu/lopdf) and many other open-source libraries. This software is based in part on the work of the Independent JPEG Group. `THIRD-PARTY-NOTICES.txt`, published with every release and inside the ZIP under `licenses\`, lists them all with their licenses.
