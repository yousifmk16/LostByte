//! Dropping files from Explorer onto LostByte while it runs as administrator, which every
//! release build does. Windows blocks OLE drag and drop (what winit uses) from a normal
//! program to an elevated one, so the drop never arrives. The older `WM_DROPFILES` message
//! can be let through with a message filter, so an elevated window takes drops that way.
//! The page's "drop here" overlay needs OLE and does not show then; Explorer's own cursor does.

#[cfg(windows)]
pub use imp::install;

#[cfg(not(windows))]
pub fn install(_: &crate::AppWindow) {}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    use slint::ComponentHandle;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Ole::RevokeDragDrop;
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, RemoveWindowSubclass, SetWindowSubclass,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ChangeWindowMessageFilterEx, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES, WM_NCDESTROY,
    };

    use crate::{AppWindow, shrink_view};

    /// Carries the file list between the two programs; undocumented but needed.
    const WM_COPYGLOBALDATA: u32 = 0x0049;
    const SUBCLASS_ID: usize = 0x4C42;
    /// Test hook: take drops this way without being elevated.
    const FORCE_ENV: &str = "LOSTBYTE_DROP_MESSAGES";

    thread_local! {
        static UI: std::cell::RefCell<Option<slint::Weak<AppWindow>>> = const { std::cell::RefCell::new(None) };
    }

    /// Call once the window is shown. Does nothing unless elevated: OLE works then.
    pub fn install(ui: &AppWindow) {
        if !lostbyte_core::elevation::is_elevated() && std::env::var_os(FORCE_ENV).is_none() {
            return;
        }
        UI.with(|u| *u.borrow_mut() = Some(ui.as_weak()));
        hook_when_ready(ui.as_weak(), 50);
    }

    /// The native window exists a moment after the event loop starts.
    fn hook_when_ready(weak: slint::Weak<AppWindow>, tries: u32) {
        slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
            let Some(ui) = weak.upgrade() else { return };
            let hwnd = crate::folder_picker::owner_window(&ui) as HWND;
            if hwnd.is_null() {
                if tries > 0 {
                    hook_when_ready(weak, tries - 1);
                }
                return;
            }
            // SAFETY: `hwnd` is this thread's live window; the subclass is removed with it.
            unsafe {
                RevokeDragDrop(hwnd);
                for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
                    ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, std::ptr::null_mut());
                }
                SetWindowSubclass(hwnd, Some(on_message), SUBCLASS_ID, 0);
                DragAcceptFiles(hwnd, 1);
            }
        });
    }

    unsafe extern "system" fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        match msg {
            WM_DROPFILES => {
                // SAFETY: Windows hands over a drop handle with this message; freed once here.
                let paths = unsafe {
                    let drop = w as HDROP;
                    let paths = dropped(drop);
                    DragFinish(drop);
                    paths
                };
                // Outside the window procedure, where the UI may be redrawn.
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = UI.with(|u| u.borrow().clone()).and_then(|w| w.upgrade()) else { return };
                    if ui.get_page() == 1 {
                        paths.into_iter().for_each(|p| shrink_view::on_file_dropped(&ui, p));
                    }
                });
                0
            }
            _ => {
                if msg == WM_NCDESTROY {
                    // SAFETY: removes our own subclass from the window being destroyed.
                    unsafe { RemoveWindowSubclass(hwnd, Some(on_message), SUBCLASS_ID) };
                }
                // SAFETY: passes the message on unchanged.
                unsafe { DefSubclassProc(hwnd, msg, w, l) }
            }
        }
    }

    /// The paths in a drop handle.
    unsafe fn dropped(drop: HDROP) -> Vec<PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        // SAFETY: `drop` is valid; each buffer is as long as the length asked for first.
        unsafe {
            let n = DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0);
            (0..n)
                .filter_map(|i| {
                    let len = DragQueryFileW(drop, i, std::ptr::null_mut(), 0);
                    let mut buf = vec![0u16; len as usize + 1];
                    let got = DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32) as usize;
                    (got > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..got])))
                })
                .collect()
        }
    }
}
