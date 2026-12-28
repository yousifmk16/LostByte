//! Settings page glue: pushes `Settings` into the `Theme` and `Prefs` globals and back.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use super::palette::{self, Rgb};
use super::{Appearance, Density, Font, Mode, Motion, Settings, TreemapColor, TreemapStyle, store, window};
use crate::{AccentInfo, AppWindow, Icons, PaletteInfo, Prefs, Theme, ThemeColors};

pub struct Env {
    pub dir: Option<PathBuf>,
}

type Listener = Box<dyn Fn(&AppWindow, &Settings)>;

pub struct View {
    env: Env,
    save_timer: Timer,
    /// Whether the window is dark now; it can change with Windows.
    dark: Cell<bool>,
    on_change: RefCell<Vec<Listener>>,
}

pub type Shared = Rc<View>;

pub fn connect(ui: &AppWindow, env: Env) -> Shared {
    let s = super::current();
    let view = Rc::new(View {
        env,
        save_timer: Timer::default(),
        dark: Cell::new(s.dark()),
        on_change: RefCell::new(Vec::new()),
    });
    let prefs = ui.global::<Prefs>();
    prefs.set_settings_path(
        view.env
            .dir
            .as_ref()
            .map(|d| d.join(store::FILE_NAME).display().to_string())
            .unwrap_or_else(|| "not available".into())
            .into(),
    );
    ui.global::<Icons>().set_font(icon_font().into());

    write_prefs(ui, &s);
    apply_theme(ui, &s);

    let (w, v) = (ui.as_weak(), view.clone());
    prefs.on_changed(move || {
        let Some(ui) = w.upgrade() else { return };
        let s = read_prefs(&ui, &super::current());
        v.apply(&ui, s);
    });

    let (w, v) = (ui.as_weak(), view.clone());
    prefs.on_reset(move || {
        let Some(ui) = w.upgrade() else { return };
        // The mode stays: without it the window would ask again.
        let s = Settings { mode: super::current().mode, ..Settings::default() };
        write_prefs(&ui, &s);
        v.apply(&ui, s);
    });

    let w = ui.as_weak();
    prefs.on_refresh_memory(move || {
        if let Some(ui) = w.upgrade() {
            ui.global::<Prefs>().set_memory_text(memory_text().into());
        }
    });
    prefs.set_memory_text(memory_text().into());
    view
}

impl View {
    pub fn on_change(&self, f: impl Fn(&AppWindow, &Settings) + 'static) {
        self.on_change.borrow_mut().push(Box::new(f));
    }

    pub fn apply(&self, ui: &AppWindow, s: Settings) {
        let old = super::current();
        if old == s {
            return;
        }
        super::set_current(s.clone());
        self.show(ui, &old, &s);
        self.schedule_save(ui);
    }

    /// Windows switched between light and dark.
    pub fn system_theme_changed(&self, ui: &AppWindow) {
        let s = super::current();
        if s.dark() != self.dark.get() {
            self.show(ui, &s, &s);
        }
    }

    /// Brings the window from `old` to `s`.
    fn show(&self, ui: &AppWindow, old: &Settings, s: &Settings) {
        let dark = s.dark();
        let dark_changed = self.dark.replace(dark) != dark;
        let theme_changed = dark_changed
            || old.palette != s.palette
            || old.accent != s.accent
            || old.motion != s.motion
            || (old.animation_speed - s.animation_speed).abs() > f32::EPSILON
            || old.density != s.density;
        if theme_changed {
            apply_theme(ui, s);
        }
        if dark_changed || old.appearance != s.appearance {
            window::apply_title_theme(ui.window(), title_theme(s));
        }
        if old.palette != s.palette {
            window::apply_window_icon(ui.window(), &s.palette);
        }
        for f in self.on_change.borrow().iter() {
            f(ui, s);
        }
    }

    fn schedule_save(&self, ui: &AppWindow) {
        let Some(dir) = self.env.dir.clone() else {
            return;
        };
        let w = ui.as_weak();
        self.save_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                let note = match store::save(&dir, &super::current()) {
                    Ok(()) => String::new(),
                    Err(e) => format!("Could not save settings: {e}"),
                };
                if let Some(ui) = w.upgrade() {
                    ui.global::<Prefs>().set_save_note(note.into());
                }
            },
        );
    }

    pub fn save_now(&self) {
        if let Some(dir) = &self.env.dir {
            let _ = store::save(dir, &super::current());
        }
    }

    pub fn refresh_icon(&self, ui: &AppWindow) {
        let s = super::current();
        let px = (48.0 * window::effective_scale(ui.window())).round().clamp(44.0, 192.0) as u32;
        let theme = ui.global::<Theme>();
        theme.set_app_icon(super::icon::slint_image(&s.palette, px));
        theme.set_wordmark(super::icon::wordmark_slint_image(theme_colors(&s).dark, wordmark_height_px(ui, &s)));
        window::apply_window_icon(ui.window(), &s.palette);
    }
}

/// The title bar's fixed theme; `None` lets it follow Windows, which then also tells LostByte
/// about a change.
pub fn title_theme(s: &Settings) -> Option<bool> {
    (s.appearance != Appearance::System).then(|| s.dark())
}

fn icon_font() -> &'static str {
    #[cfg(windows)]
    if window::windows_build().is_some_and(|b| b >= 22000) {
        return "Segoe Fluent Icons";
    }
    "Segoe MDL2 Assets"
}

fn color(c: Rgb) -> slint::Color {
    c.to_slint()
}

pub fn theme_colors(s: &Settings) -> ThemeColors {
    let t = s.tokens();
    ThemeColors {
        dark: t.dark,
        canvas: color(t.canvas),
        surface: color(t.surface),
        panel: color(t.panel),
        control: color(t.control),
        hover: color(t.hover),
        selected: color(t.selected),
        track: color(t.track),
        line: color(t.line),
        line_strong: color(t.line_strong),
        control_border: color(t.control_border),
        check_border: color(t.check_border),
        text: color(t.text),
        text_soft: color(t.text_soft),
        text_muted: color(t.text_muted),
        text_faint: color(t.text_faint),
        accent: color(t.accent),
        accent_2: color(t.accent_2),
        accent_hover: color(t.accent_hover),
        accent_pressed: color(t.accent_pressed),
        on_accent: color(t.on_accent),
        focus: color(t.focus),
        link: color(t.link),
        link_hover: color(t.link_hover),
        saving: color(t.saving),
        ok: color(t.ok),
        warn: color(t.warn),
        danger: color(t.danger),
        tag_info_bg: color(t.tag_info_bg),
        tag_ok_bg: color(t.tag_ok_bg),
        tag_ok_fg: color(t.tag_ok_fg),
        tag_danger_bg: color(t.tag_danger_bg),
        tag_danger_fg: color(t.tag_danger_fg),
        popover_border: color(t.popover_border),
        free: color(t.free),
        free_dull: color(t.free_dull),
        free_soft: color(t.free_soft),
        on_free: color(t.on_free),
        shell: color(t.shells[0]),
        ink: color(t.ink),
    }
}

fn wordmark_height_px(ui: &AppWindow, s: &Settings) -> u32 {
    (38.0 * window::effective_scale(ui.window()) * s.ui_scale).round().clamp(36.0, 160.0) as u32
}

fn apply_theme(ui: &AppWindow, s: &Settings) {
    let theme = ui.global::<Theme>();
    let colors = theme_colors(s);
    let dark = colors.dark;
    theme.set_c(colors);
    let prefs = ui.global::<Prefs>();
    prefs.set_palettes(ModelRc::new(VecModel::from(palette_infos(dark))));
    prefs.set_accents(ModelRc::new(VecModel::from(accent_infos(dark))));
    let px = (48.0 * window::effective_scale(ui.window())).round().clamp(44.0, 192.0) as u32;
    theme.set_app_icon(super::icon::slint_image(&s.palette, px));
    theme.set_wordmark(super::icon::wordmark_slint_image(dark, wordmark_height_px(ui, s)));
    theme.set_motion(s.motion_factor());
    theme.set_row_height(s.row_height());
}

fn palette_infos(dark: bool) -> Vec<PaletteInfo> {
    palette::PALETTES
        .iter()
        .map(|p| {
            let t = palette::tokens(p.id, palette::PALETTE_ACCENT, dark);
            PaletteInfo {
                id: p.id.into(),
                name: p.name.into(),
                canvas: color(t.canvas),
                surface: color(t.chrome),
                panel: color(t.panel),
                line: color(t.line),
                text: color(t.text),
                muted: color(t.text_muted),
                accent: color(t.accent),
            }
        })
        .collect()
}

fn accent_infos(dark: bool) -> Vec<AccentInfo> {
    std::iter::once(AccentInfo {
        id: palette::PALETTE_ACCENT.into(),
        name: "Palette default".into(),
        color: slint::Color::default(),
    })
    .chain(palette::ACCENTS.iter().map(|a| AccentInfo {
        id: a.id.into(),
        name: a.name.into(),
        color: color(if dark { a.dark } else { a.light }),
    }))
    .collect()
}

pub fn write_prefs(ui: &AppWindow, s: &Settings) {
    let p = ui.global::<Prefs>();
    p.set_palette(s.palette.clone().into());
    p.set_mode(match s.mode {
        Mode::Unset => 0,
        Mode::Map => 1,
        Mode::CleanUp => 2,
    });
    p.set_appearance(match s.appearance {
        Appearance::System => 0,
        Appearance::Light => 1,
        Appearance::Dark => 2,
    });
    p.set_accent(s.accent.clone().into());
    p.set_motion(match s.motion {
        Motion::Full => 0,
        Motion::Reduced => 1,
        Motion::Off => 2,
    });
    p.set_animation_speed(s.animation_speed);
    p.set_ui_scale(s.ui_scale);
    p.set_density(match s.density {
        Density::Compact => 0,
        Density::Comfortable => 1,
        Density::Spacious => 2,
    });
    p.set_font(s.font.index());
    p.set_default_path(s.default_path.clone().into());
    p.set_start_with_last_scan(s.start_with_last_scan);
    p.set_remember_tab(s.remember_tab);
    p.set_treemap_style(match s.treemap_style {
        TreemapStyle::Cushion => 0,
        TreemapStyle::Flat => 1,
    });
    p.set_treemap_color(match s.treemap_color {
        TreemapColor::Type => 0,
        TreemapColor::Age => 1,
    });
    p.set_treemap_frames(s.treemap_frames);
    p.set_confirm_before_delete(s.confirm_before_delete);
    p.set_show_hidden(s.show_hidden);
    p.set_cpu_percent(i32::from(s.cpu_percent));
    p.set_cpu_cores(super::logical_cores() as i32);
    p.set_shrink_expert(s.shrink_expert);
    p.set_split_top(s.split_top);
    p.set_split_tree(s.split_tree);
    p.set_split_side(s.split_side);
    p.set_split_list(s.split_list);
}

pub fn read_prefs(ui: &AppWindow, base: &Settings) -> Settings {
    let p = ui.global::<Prefs>();
    Settings {
        palette: p.get_palette().to_string(),
        mode: match p.get_mode() {
            1 => Mode::Map,
            2 => Mode::CleanUp,
            _ => Mode::Unset,
        },
        appearance: match p.get_appearance() {
            1 => Appearance::Light,
            2 => Appearance::Dark,
            _ => Appearance::System,
        },
        accent: p.get_accent().to_string(),
        motion: match p.get_motion() {
            1 => Motion::Reduced,
            2 => Motion::Off,
            _ => Motion::Full,
        },
        animation_speed: p.get_animation_speed(),
        ui_scale: p.get_ui_scale(),
        density: match p.get_density() {
            0 => Density::Compact,
            2 => Density::Spacious,
            _ => Density::Comfortable,
        },
        font: Font::from_index(p.get_font()),
        default_path: p.get_default_path().to_string(),
        start_with_last_scan: p.get_start_with_last_scan(),
        remember_tab: p.get_remember_tab(),
        treemap_style: if p.get_treemap_style() == 1 {
            TreemapStyle::Flat
        } else {
            TreemapStyle::Cushion
        },
        treemap_color: if p.get_treemap_color() == 1 {
            TreemapColor::Age
        } else {
            TreemapColor::Type
        },
        treemap_frames: p.get_treemap_frames(),
        confirm_before_delete: p.get_confirm_before_delete(),
        show_hidden: p.get_show_hidden(),
        cpu_percent: u8::try_from(p.get_cpu_percent().clamp(1, 100)).unwrap_or(base.cpu_percent),
        shrink_expert: p.get_shrink_expert(),
        split_top: p.get_split_top(),
        split_tree: p.get_split_tree(),
        split_side: p.get_split_side(),
        split_list: p.get_split_list(),

        ..base.clone()
    }
    .sanitized()
}

#[cfg(windows)]
pub fn working_set_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (ok != 0).then_some(c.WorkingSetSize as u64)
}

#[cfg(not(windows))]
pub fn working_set_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = text.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

fn memory_text() -> String {
    match working_set_bytes() {
        Some(b) => format!("{} working set", lostbyte_core::format::bytes(b)),
        None => "Not available".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_and_accent_lists() {
        assert_eq!(palette_infos(true).len(), palette::PALETTES.len());
        let a = accent_infos(true);
        assert_eq!(a.len(), palette::ACCENTS.len() + 1);
        assert_eq!(a[0].id.as_str(), palette::PALETTE_ACCENT);
    }

    #[test]
    fn theme_colors_follow_light_and_dark() {
        let s = Settings {
            palette: "graphite".into(),
            appearance: Appearance::Light,
            ..Settings::default()
        };
        let c = theme_colors(&s);
        assert!(!c.dark);
        assert_eq!(c.panel, slint::Color::from_rgb_u8(255, 255, 255));
    }

    #[test]
    fn memory_is_measured() {
        assert!(working_set_bytes().is_some_and(|b| b > 0));
    }
}
