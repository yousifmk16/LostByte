# LostByte

See what fills your drives, and get the space back. LostByte is a free disk analyzer, media shrinker and clean-up app for Windows, built with Rust and Slint.

![The Explore page shows a drive as named blocks, sized by how much space they take](https://raw.githubusercontent.com/yousifmk16/LostByte/main/docs/images/explore.png)

*All pictures here show made-up files.*

## What it does

### Free up: what you can get back

![The Free up page lists what can be freed, with ticks and one button](https://raw.githubusercontent.com/yousifmk16/LostByte/main/docs/images/free-up.png)

- One total for media to shrink, build folders (Cargo, npm), temporary files and the Recycle Bin.
- Tick what you want and press one button. LostByte says what happens before you do.
- Big files you haven't changed for a year are listed too, but only you can decide about those.

### Explore: where the space goes

- Your drive as blocks with names and sizes. Click your way in and out, or search and type commands with Ctrl+K.
- One drive, one folder or several drives in one view.
- As administrator, LostByte reads the drive's NTFS file table directly. Otherwise, and for single folders, it goes through them folder by folder.
- The files Windows needs are hidden together with hidden files, until you choose to show them.

### Shrink videos, photos and PDFs

![The Shrink pop-up with the video formats and what each one saves](https://raw.githubusercontent.com/yousifmk16/LostByte/main/docs/images/shrink.png)

- Videos become AV1, H.265 or H.264, and JPEG, PNG and PDF files get smaller. Name, folder and dates stay the same. Only the ending of some old video types changes, such as `.avi` to `.mp4`.
- LostByte recognizes what kind of video it is, such as phone, screen, game or film, and tests short samples to find a small version that still looks the same.
- The running shrink shows in a box at the bottom, with Pause and a limit for how much of the processor it may use.
- On the **Schedule** page you line up more shrinks, stop a run and keep the rest for later, or let it start at a set time while LostByte is open.
- The originals go to the Recycle Bin. **History** shows every change, and undoes it as long as the original is still there. Only **Tight-disk mode**, which is off at first, deletes originals of files that lose no quality.

### Make it yours

![Settings with eight color themes, each light and dark](https://raw.githubusercontent.com/yousifmk16/LostByte/main/docs/images/settings.png)

Eight color themes, each light, dark or like Windows, with settings for size, density, font and animations. The app icon at the top left is the menu, with History, Settings, hidden files and CSV export.

## Requirements

- **Windows 10 or 11, 64-bit.**
- **Administrator rights.** Windows asks when LostByte starts. They are needed to read a drive's file table and to clean the temporary files of Windows.

## Download

Get it from the [latest release](https://github.com/yousifmk16/LostByte/releases/latest):

1. **`LostByte.zip`, recommended.** Extract it anywhere and run `LostByte\lostbyte.exe`. FFmpeg and qpdf are included, so everything works right away.
2. **`lostbyte-standalone.exe`.** A single file of about 28 MB. Shrinking videos and PDFs, and parts of the preview, need `ffmpeg.exe`, `ffprobe.exe` and `qpdf.exe` on `PATH`, or in folders called `ffmpeg` and `qpdf` beside it.

LostByte tells you when there is a new version, checks the download against its SHA-256 checksum, and installs it when you press **Restart to install**. You can also look for one in Settings under **Updates**.

## Building from Source

Requires Rust (stable MSVC toolchain) and Visual Studio Build Tools on Windows:

```powershell
cargo build --workspace --release
```

To package both the standalone executable and the portable ZIP (requires `ffmpeg`, `ffprobe`, and `qpdf` on `PATH` or passed via `-FfmpegDir` / `-QpdfDir`):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Zip
```

Add `-Slim` for a smaller ZIP without FFmpeg.

## License

LostByte is free software released under the [GNU General Public License v3.0 or later](LICENSE).
Bundled third-party executables (`ffmpeg`, `qpdf`) are run as separate processes; see `licenses\SOURCES.txt` in the portable release package for their licenses and source links.

LostByte is built with [Slint](https://slint.dev) (used under the GNU GPL v3), [mozjpeg](https://github.com/mozilla/mozjpeg), [oxipng](https://github.com/oxipng/oxipng), [lopdf](https://github.com/J-F-Liu/lopdf) and many other open-source libraries. This software is based in part on the work of the Independent JPEG Group. `THIRD-PARTY-NOTICES.txt`, published with every release and inside the ZIP under `licenses\`, lists them all with their licenses.
