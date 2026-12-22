//! Window setup: the backend (always the software renderer), the title-bar theme and the
//! interface-size override.
//!
//! The Windows 11 glass backdrop (Mica / Acrylic) and the OpenGL renderer it needed were
//! removed on purpose; see `docs/glass-backdrop-removed.md` before bringing them back.

/// Picks winit with the software renderer (about 36 MB of RAM). `SLINT_BACKEND` still
/// overrides it for debugging. Returns the renderer name in use.
pub fn select_backend(palette: &str, dark: bool) -> String {
    let env = std::env::var("SLINT_BACKEND").unwrap_or_default();
    let selector = slint::BackendSelector::new();
    let selector = if env.is_empty() {
        selector
            .backend_name("winit".into())
            .renderer_name("software".into())
    } else {
        selector
    };
    #[cfg(windows)]
    let palette_owned = palette.to_string();
    #[cfg(windows)]
    let selector = selector.with_winit_window_attributes_hook(move |attrs| {
        use slint::winit_030::winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
        use slint::winit_030::winit::window::{Icon, Theme};
        let attrs = attrs
            .with_theme(Some(if dark { Theme::Dark } else { Theme::Light }))
            .with_drag_and_drop(true);
        let scale = std::env::var("SLINT_SCALE_FACTOR")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&s| s > 0.0)
            .unwrap_or_else(system_scale);
        if let Some((small, big)) = super::icon::winit_icons(&palette_owned, scale) {
            attrs.with_window_icon(Some(small)).with_taskbar_icon(Some(big))
        } else if let Ok(icon) = Icon::from_resource(1, None) {
            attrs.with_window_icon(Some(icon.clone())).with_taskbar_icon(Some(icon))
        } else {
            attrs
        }
    });
    #[cfg(not(windows))]
    let _ = (palette, dark);
    if selector.select().is_err() {
        let _ = slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select();
        return "software".into();
    }
    if env.is_empty() { "software".into() } else { env }
}

/// Switches the title bar between dark and light to match the palette.
#[cfg(windows)]
pub fn apply_title_theme(window: &slint::Window, dark: bool) {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::window::Theme;
    window.with_winit_window(|w| {
        w.set_theme(Some(if dark { Theme::Dark } else { Theme::Light }));
    });
}

#[cfg(not(windows))]
pub fn apply_title_theme(_window: &slint::Window, _dark: bool) {}

pub fn effective_scale(window: &slint::Window) -> f32 {
    let wf = window.scale_factor();
    let s = if wf > 0.0 && (wf - 1.0).abs() > 0.01 {
        wf
    } else if let Some(env_s) = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&s| s > 0.0)
    {
        env_s
    } else {
        system_scale()
    };
    s.clamp(0.5, 4.0)
}

/// Updates the window and taskbar icons to match the active palette.
#[cfg(windows)]
pub fn apply_window_icon(window: &slint::Window, palette: &str) {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::platform::windows::WindowExtWindows;
    let scale = effective_scale(window);
    let Some((small, big)) = super::icon::winit_icons(palette, scale) else {
        return;
    };
    window.with_winit_window(|w| {
        w.set_window_icon(Some(small));
        w.set_taskbar_icon(Some(big));
    });
}

#[cfg(not(windows))]
pub fn apply_window_icon(_window: &slint::Window, _palette: &str) {}

pub fn scale_override(ui_scale: f32) -> Option<f32> {
    if (ui_scale - 1.0).abs() < 0.01 || std::env::var_os("SLINT_SCALE_FACTOR").is_some() {
        return None;
    }
    Some((system_scale() * ui_scale * 100.0).round() / 100.0)
}

#[cfg(windows)]
pub fn system_scale() -> f32 {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetProcessDpiAwarenessContext,
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dpi = GetDpiForSystem();
        if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
    }
}

#[cfg(not(windows))]
pub fn system_scale() -> f32 {
    1.0
}

/// The Windows build number, from the registry.
#[cfg(windows)]
pub fn windows_build() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let key = wide("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let name = wide("CurrentBuildNumber");
    let mut buf = [0u16; 32];
    let mut len = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let chars = (len as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..chars])
        .trim_end_matches('\0')
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_override_only_when_zoomed() {
        assert_eq!(scale_override(1.0), None);
        if std::env::var_os("SLINT_SCALE_FACTOR").is_none() {
            let f = scale_override(1.5).unwrap();
            assert!((f - system_scale() * 1.5).abs() < 0.01);
        }
    }

    #[cfg(windows)]
    #[test]
    fn reads_windows_build() {
        let b = windows_build().expect("build number");
        assert!(b >= 10240, "{b}");
    }
}
