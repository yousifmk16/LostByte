//! Windows' own "Select folder" dialog (IFileOpenDialog with FOS_PICKFOLDERS), run on its own
//! thread so the app keeps painting while it is open.

use std::path::PathBuf;

use slint::ComponentHandle;

use crate::AppWindow;

/// Opens the folder dialog over `ui`, starting in `start` when it is a folder, and calls `done`
/// on the UI thread with the chosen folder (`None` when cancelled).
pub fn pick(ui: &AppWindow, start: &str, done: impl FnOnce(&AppWindow, Option<String>) + Send + 'static) {
    let owner = owner_window(ui);
    let start = start.to_string();
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("folder-picker".into()).spawn(move || {
        let chosen = imp::show_folder(owner, &start);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                done(&ui, chosen);
            }
        });
    });
}

/// Opens the multi-file dialog over `ui` filtered to shrinkable media, and calls `done` on the
/// UI thread with the chosen file paths (empty when cancelled).
pub fn pick_files(ui: &AppWindow, start: &str, done: impl FnOnce(&AppWindow, Vec<PathBuf>) + Send + 'static) {
    let owner = owner_window(ui);
    let start = start.to_string();
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("file-picker".into()).spawn(move || {
        let chosen = imp::show_files(owner, &start);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                done(&ui, chosen);
            }
        });
    });
}

#[cfg(windows)]
pub(crate) fn owner_window(ui: &AppWindow) -> isize {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    ui.window()
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        })
        .unwrap_or(0)
}

#[cfg(not(windows))]
fn owner_window(_: &AppWindow) -> isize {
    0
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
        IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::{HSTRING, PCWSTR};

    pub fn show_folder(owner: isize, start: &str) -> Option<String> {
        // SAFETY: COM is set up and torn down on this thread only; the dialog is released
        // before CoUninitialize, and the returned path buffer is freed with CoTaskMemFree.
        unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_err() {
                return None;
            }
            let chosen = run_folder(owner, start);
            CoUninitialize();
            chosen
        }
    }

    pub fn show_files(owner: isize, start: &str) -> Vec<PathBuf> {
        unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_err() {
                return Vec::new();
            }
            let chosen = run_files(owner, start);
            CoUninitialize();
            chosen
        }
    }

    unsafe fn run_folder(owner: isize, start: &str) -> Option<String> {
        // SAFETY: plain COM calls on interfaces this function owns; see `show_folder`.
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let options = dialog.GetOptions().ok()?;
            dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST).ok()?;
            let _ = dialog.SetTitle(&HSTRING::from("Choose a folder"));
            if !start.is_empty() && std::path::Path::new(start).is_dir() {
                let item: Result<IShellItem, _> = SHCreateItemFromParsingName(&HSTRING::from(start), None);
                if let Ok(item) = item {
                    let _ = dialog.SetFolder(&item);
                }
            }
            let owner = (owner != 0).then_some(HWND(owner as *mut core::ffi::c_void));
            dialog.Show(owner).ok()?;
            let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let text = PCWSTR(name.0).to_string().ok();
            CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
            text
        }
    }

    unsafe fn run_files(owner: isize, start: &str) -> Vec<PathBuf> {
        unsafe {
            let Ok(dialog) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) else {
                return Vec::new();
            };
            let Ok(options) = dialog.GetOptions() else {
                return Vec::new();
            };
            if dialog
                .SetOptions(options | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
                .is_err()
            {
                return Vec::new();
            }
            let _ = dialog.SetTitle(&HSTRING::from("Choose files to shrink"));
            // Keep HSTRING buffers alive across SetFileTypes so PCWSTR pointers stay valid.
            let media_name = HSTRING::from("Shrinkable media");
            let media_spec = HSTRING::from(
                "*.mp4;*.m4v;*.mov;*.mkv;*.webm;*.avi;*.wmv;*.flv;*.mpg;*.mpeg;*.ts;*.m2ts;*.mts;*.3gp;*.jpg;*.jpeg;*.jpe;*.jfif;*.png;*.pdf",
            );
            let all_name = HSTRING::from("All files");
            let all_spec = HSTRING::from("*.*");
            let filters = [
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(media_name.as_ptr()),
                    pszSpec: PCWSTR(media_spec.as_ptr()),
                },
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(all_name.as_ptr()),
                    pszSpec: PCWSTR(all_spec.as_ptr()),
                },
            ];
            let _ = dialog.SetFileTypes(&filters);
            if !start.is_empty() && std::path::Path::new(start).is_dir() {
                let item: Result<IShellItem, _> = SHCreateItemFromParsingName(&HSTRING::from(start), None);
                if let Ok(item) = item {
                    let _ = dialog.SetFolder(&item);
                }
            }
            let owner = (owner != 0).then_some(HWND(owner as *mut core::ffi::c_void));
            if dialog.Show(owner).is_err() {
                return Vec::new();
            }
            let Ok(results) = dialog.GetResults() else {
                return Vec::new();
            };
            let count = results.GetCount().unwrap_or(0);
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(item) = results.GetItemAt(i)
                    && let Ok(name) = item.GetDisplayName(SIGDN_FILESYSPATH)
                {
                    if let Ok(text) = PCWSTR(name.0).to_string() {
                        out.push(PathBuf::from(text));
                    }
                    CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
                }
            }
            out
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    pub fn show_folder(_owner: isize, _start: &str) -> Option<String> {
        None
    }

    pub fn show_files(_owner: isize, _start: &str) -> Vec<PathBuf> {
        Vec::new()
    }
}
