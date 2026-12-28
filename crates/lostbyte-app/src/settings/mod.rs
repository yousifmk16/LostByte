//! User settings: the `Settings` struct, its JSON file and the shared current copy.

pub mod icon;
pub mod palette;
pub mod store;
pub mod view;
pub mod window;

use std::cell::RefCell;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Motion {
    Full,
    Reduced,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Density {
    Compact,
    Comfortable,
    Spacious,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Font {
    MonaSans,
    Manrope,
    Inter,
    Geist,
    IbmPlexSans,
    Figtree,
    Segoe,
}

impl Font {
    pub const ALL: [Font; 7] = [
        Font::MonaSans,
        Font::Manrope,
        Font::Inter,
        Font::Geist,
        Font::IbmPlexSans,
        Font::Figtree,
        Font::Segoe,
    ];

    pub fn index(self) -> i32 {
        Font::ALL.iter().position(|f| *f == self).unwrap_or(0) as i32
    }

    pub fn from_index(i: i32) -> Font {
        usize::try_from(i)
            .ok()
            .and_then(|i| Font::ALL.get(i).copied())
            .unwrap_or(Font::MonaSans)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreemapStyle {
    Cushion,
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreemapColor {
    Type,
    Age,
}

/// Which of the two main screens opens. `Unset` until the window has asked, which it does once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Unset,
    Map,
    CleanUp,
}

/// Light or dark, whatever the palette. `System` follows the app mode chosen in Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    System,
    Light,
    Dark,
}

/// Older files may still hold `backdrop`, `effect-strength` and `renderer` (the removed glass
/// backdrop, see `docs/glass-backdrop-removed.md`); `from_value` skips them and the next save
/// drops them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Settings {
    pub version: u32,
    pub mode: Mode,
    pub palette: String,
    pub appearance: Appearance,
    pub accent: String,
    pub motion: Motion,
    pub animation_speed: f32,
    pub ui_scale: f32,
    pub density: Density,
    pub font: Font,
    pub default_path: String,
    pub start_with_last_scan: bool,
    pub remember_tab: bool,
    pub last_page: i32,
    pub treemap_style: TreemapStyle,
    pub treemap_color: TreemapColor,
    pub treemap_frames: bool,
    pub confirm_before_delete: bool,
    /// The Analyze tree and treemap show files and folders Windows marks hidden.
    pub show_hidden: bool,
    /// Share of the PC (1..=100 percent) each shrink run starts at;
    /// the Shrink page's slider changes a run's share live (0 there pauses).
    pub cpu_percent: u8,
    /// Shows manual CRF quality, encoding speed preset, and audio bitrate controls on Shrink.
    pub shrink_expert: bool,
    /// Folders picked with Choose a folder… in the Analyze scan picker, newest first.
    pub saved_folders: Vec<String>,
    /// Analyze splits, as shares: tree and side column above the treemap (height), tree
    /// beside the side column (width), By kind above Biggest files (side column height).
    pub split_top: f32,
    pub split_tree: f32,
    pub split_side: f32,
    /// Width of the list beside the map.
    pub split_list: f32,
}

/// Default Analyze splits (see `Settings::split_top` and the two after it).
pub const SPLIT_TOP: f32 = 0.8;
pub const SPLIT_TREE: f32 = 0.66;
pub const SPLIT_SIDE: f32 = 0.5;
pub const SPLIT_LIST: f32 = 0.36;

/// Logical processors of this PC.
pub fn logical_cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            version: VERSION,
            mode: Mode::Unset,
            palette: palette::DEFAULT_PALETTE.into(),
            appearance: Appearance::System,
            accent: palette::PALETTE_ACCENT.into(),
            motion: Motion::Full,
            animation_speed: 1.0,
            ui_scale: 1.0,
            density: Density::Comfortable,
            font: Font::MonaSans,
            default_path: String::new(),
            start_with_last_scan: true,
            remember_tab: false,
            last_page: 0,
            treemap_style: TreemapStyle::Cushion,
            treemap_color: TreemapColor::Type,
            treemap_frames: true,
            confirm_before_delete: true,
            show_hidden: false,
            cpu_percent: 50,
            shrink_expert: false,
            saved_folders: Vec::new(),
            split_top: SPLIT_TOP,
            split_tree: SPLIT_TREE,
            split_side: SPLIT_SIDE,
            split_list: SPLIT_LIST,
        }
    }
}

pub const PAGE_COUNT: i32 = 5;

impl Settings {
    pub fn sanitized(mut self) -> Self {
        let d = Settings::default();
        if !palette::is_known_palette(&self.palette) {
            self.palette = d.palette;
        }
        if !palette::is_known_accent(&self.accent) {
            self.accent = d.accent;
        }
        self.animation_speed = finite_clamp(self.animation_speed, 0.25, 3.0, d.animation_speed);
        self.ui_scale = finite_clamp(self.ui_scale, 0.75, 1.75, d.ui_scale);
        self.last_page = self.last_page.clamp(0, PAGE_COUNT - 1);
        self.default_path = self.default_path.trim().to_string();
        // A default of 0 would start every run paused.
        self.cpu_percent = self.cpu_percent.clamp(1, 100);
        self.split_top = finite_clamp(self.split_top, 0.3, 0.92, d.split_top);
        self.split_tree = finite_clamp(self.split_tree, 0.3, 0.85, d.split_tree);
        self.split_side = finite_clamp(self.split_side, 0.15, 0.85, d.split_side);
        self.split_list = finite_clamp(self.split_list, 0.2, 0.6, d.split_list);
        self.saved_folders.retain(|f| !f.trim().is_empty());
        self.saved_folders.truncate(crate::places::MAX_SAVED);
        self.version = VERSION;
        self
    }

    pub fn from_value(value: Value) -> Settings {
        let value = migrate(value);
        let mut s = Settings::default();
        let Some(map) = value.as_object() else {
            return s;
        };
        fn take<T: serde::de::DeserializeOwned>(map: &Map<String, Value>, key: &str, out: &mut T) {
            if let Some(v) = map.get(key)
                && let Ok(parsed) = serde_json::from_value(v.clone())
            {
                *out = parsed;
            }
        }
        take(map, "mode", &mut s.mode);
        take(map, "palette", &mut s.palette);
        take(map, "appearance", &mut s.appearance);
        take(map, "accent", &mut s.accent);
        take(map, "motion", &mut s.motion);
        take(map, "animation-speed", &mut s.animation_speed);
        take(map, "ui-scale", &mut s.ui_scale);
        take(map, "density", &mut s.density);
        take(map, "font", &mut s.font);
        take(map, "default-path", &mut s.default_path);
        take(map, "start-with-last-scan", &mut s.start_with_last_scan);
        take(map, "remember-tab", &mut s.remember_tab);
        take(map, "last-page", &mut s.last_page);
        take(map, "treemap-style", &mut s.treemap_style);
        take(map, "treemap-color", &mut s.treemap_color);
        take(map, "treemap-frames", &mut s.treemap_frames);
        take(map, "confirm-before-delete", &mut s.confirm_before_delete);
        take(map, "show-hidden", &mut s.show_hidden);
        take(map, "cpu-percent", &mut s.cpu_percent);
        take(map, "shrink-expert", &mut s.shrink_expert);
        take(map, "saved-folders", &mut s.saved_folders);
        take(map, "split-top", &mut s.split_top);
        take(map, "split-tree", &mut s.split_tree);
        take(map, "split-side", &mut s.split_side);
        take(map, "split-list", &mut s.split_list);
        s.sanitized()
    }

    /// Whether the window is dark now.
    pub fn dark(&self) -> bool {
        match self.appearance {
            Appearance::System => window::system_dark(),
            Appearance::Light => false,
            Appearance::Dark => true,
        }
    }

    /// The colors in use now.
    pub fn tokens(&self) -> palette::Tokens {
        palette::tokens(&self.palette, &self.accent, self.dark())
    }

    pub fn motion_factor(&self) -> f32 {
        match self.motion {
            Motion::Off => 0.0,
            Motion::Reduced => 0.5 / self.animation_speed,
            Motion::Full => 1.0 / self.animation_speed,
        }
    }

    pub fn row_height(&self) -> f32 {
        match self.density {
            Density::Compact => 26.0,
            Density::Comfortable => 32.0,
            Density::Spacious => 38.0,
        }
    }
}

fn finite_clamp(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

pub fn migrate(value: Value) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    let version = map.get("version").and_then(Value::as_u64).unwrap_or(1);
    if version < 2 {
        for (old, new) in [
            ("theme", "palette"),
            ("scale", "ui-scale"),
            ("confirm-delete", "confirm-before-delete"),
        ] {
            if let Some(v) = map.remove(old) {
                map.entry(new).or_insert(v);
            }
        }
        if let Some(Value::Bool(true)) = map.remove("reduce-motion") {
            map.entry("motion")
                .or_insert(Value::String("reduced".into()));
        }
    }
    if version < 3 {
        // Light or dark came with the palette: Daylight was the light one. Without a palette
        // the file meant Graphite, the default then.
        let was = map.get("palette").and_then(Value::as_str).unwrap_or("graphite").to_string();
        let light = was == "daylight";
        if light || !map.contains_key("palette") {
            map.insert("palette".into(), Value::from("graphite"));
        }
        // So was the font.
        map.entry("font").or_insert_with(|| Value::from("inter"));
        map.entry("appearance").or_insert_with(|| Value::from(if light { "light" } else { "dark" }));
    }
    map.insert("version".into(), Value::from(VERSION));
    Value::Object(map)
}

thread_local! {
    static CURRENT: RefCell<Settings> = RefCell::new(Settings::default());
}

pub fn current() -> Settings {
    CURRENT.with(|c| c.borrow().clone())
}

pub fn set_current(s: Settings) {
    CURRENT.with(|c| *c.borrow_mut() = s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_mode_is_unset_until_chosen_and_survives_a_bad_value() {
        let mode = |v| Settings::from_value(v).mode;
        assert_eq!(mode(json!({"version": 3, "palette": "nord"})), Mode::Unset, "an update asks once");
        assert_eq!(mode(json!({"version": 3, "mode": "clean-up"})), Mode::CleanUp);
        assert_eq!(mode(json!({"version": 3, "mode": "map"})), Mode::Map);
        assert_eq!(mode(json!({"version": 3, "mode": "other"})), Mode::Unset);
    }

    #[test]
    fn defaults_round_trip() {
        let s = Settings::default();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["palette"], "tide");
        assert_eq!(v["appearance"], "system");
        assert!(v.get("backdrop").is_none());
        assert_eq!(v["treemap-style"], "cushion");
        assert_eq!(Settings::from_value(v), s);
    }

    #[test]
    fn every_field_round_trips() {
        let s = Settings {
            palette: "nord".into(),
            appearance: Appearance::Light,
            accent: "teal".into(),
            motion: Motion::Reduced,
            animation_speed: 1.5,
            ui_scale: 1.25,
            density: Density::Compact,
            font: Font::IbmPlexSans,
            default_path: "D:\\".into(),
            start_with_last_scan: false,
            remember_tab: true,
            last_page: 3,
            treemap_style: TreemapStyle::Flat,
            treemap_color: TreemapColor::Age,
            treemap_frames: false,
            confirm_before_delete: false,
            show_hidden: true,
            cpu_percent: 25,
            shrink_expert: true,
            split_top: 0.7,
            split_tree: 0.5,
            split_side: 0.4,
            ..Settings::default()
        };
        let text = serde_json::to_string(&s).unwrap();
        let back = Settings::from_value(serde_json::from_str(&text).unwrap());
        assert_eq!(back, s);
    }

    #[test]
    fn bad_values_fall_back_per_field() {
        let s = Settings::from_value(json!({
            "version": 3,
            "appearance": "dusk",
            "palette": "nope",
            "accent": 7,
            "animation-speed": -1,
            "ui-scale": 0.1,
            "last-page": 99,
            "density": "compact",
            "font": "comic-sans",
            "default-path": "  E:\\Media  ",
            "unknown-key": true
        }));
        let d = Settings::default();
        assert_eq!(s.palette, d.palette);
        assert_eq!(s.appearance, d.appearance);
        assert_eq!(s.accent, d.accent);
        assert_eq!(s.animation_speed, 0.25);
        assert_eq!(s.ui_scale, 0.75);
        assert_eq!(s.last_page, PAGE_COUNT - 1);
        assert_eq!(s.density, Density::Compact);
        assert_eq!(s.font, d.font);
        assert_eq!(s.default_path, "E:\\Media");
    }

    #[test]
    fn font_indexes_match_the_settings_buttons() {
        for (i, f) in Font::ALL.iter().enumerate() {
            assert_eq!(f.index(), i as i32);
            assert_eq!(Font::from_index(i as i32), *f);
        }
        assert_eq!(Font::from_index(-1), Font::MonaSans);
        assert_eq!(Font::from_index(99), Font::MonaSans);
        assert_eq!(
            serde_json::to_value(Font::IbmPlexSans).unwrap(),
            "ibm-plex-sans"
        );
    }

    #[test]
    fn cpu_percent_defaults_to_half() {
        assert_eq!(Settings::default().cpu_percent, 50);
    }

    #[test]
    fn cpu_percent_is_any_value_from_1_to_100() {
        let s = Settings::from_value(json!({"version": 2, "cpu-percent": 37}));
        assert_eq!(s.cpu_percent, 37);
        let s = Settings::from_value(json!({"version": 2, "cpu-percent": 0}));
        assert_eq!(s.cpu_percent, 1);
        let s = Settings::from_value(json!({"version": 2, "cpu-percent": 200}));
        assert_eq!(s.cpu_percent, 100);
        let s = Settings::from_value(json!({"version": 2, "cpu-percent": 300}));
        assert_eq!(s.cpu_percent, 50, "not a u8: the default");
        let s
 = Settings::from_value(json!({"version": 2, "cpu-percent": "lots"}));
        assert_eq!(s.cpu_percent, 50);
    }

    #[test]
    fn non_object_gives_defaults() {
        assert_eq!(Settings::from_value(json!([1, 2])), Settings::default());
        assert_eq!(Settings::from_value(Value::Null), Settings::default());
    }

    #[test]
    fn nan_is_replaced() {
        let s = Settings {
            ui_scale: f32::NAN,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(s.ui_scale, Settings::default().ui_scale);
    }

    #[test]
    fn old_glass_keys_are_ignored() {
        let s = Settings::from_value(json!({
            "version": 2,
            "palette": "nord",
            "backdrop": "acrylic",
            "effect-strength": 0.9,
            "renderer": "gpu"
        }));
        assert_eq!(
            s,
            Settings {
                palette: "nord".into(),
                appearance: Appearance::Dark,
                font: Font::Inter,
                ..Settings::default()
            }
        );
        let v = serde_json::to_value(&s).unwrap();
        for key in ["backdrop", "effect-strength", "renderer"] {
            assert!(v.get(key).is_none(), "{key}");
        }
        let v1 = Settings::from_value(json!({"theme": "ember", "glass": 40}));
        assert_eq!(v1.palette, "ember");
    }

    #[test]
    fn migrates_version_one_keys() {
        let s = Settings::from_value(json!({
            "theme": "ember",
            "scale": 1.5,
            "reduce-motion": true,
            "confirm-delete": false
        }));
        assert_eq!(s.palette, "ember");
        assert_eq!(s.ui_scale, 1.5);
        assert_eq!(s.motion, Motion::Reduced);
        assert!(!s.confirm_before_delete);
        assert_eq!(s.version, VERSION);
    }

    #[test]
    fn light_or_dark_moves_out_of_the_palette() {
        let from = |v: Value| {
            let s = Settings::from_value(v);
            (s.palette.clone(), s.appearance)
        };
        assert_eq!(from(json!({"version": 2, "palette": "daylight"})), ("graphite".into(), Appearance::Light));
        assert_eq!(from(json!({"version": 2, "palette": "nord"})), ("nord".into(), Appearance::Dark));
        assert_eq!(from(json!({"version": 2})), ("graphite".into(), Appearance::Dark), "the old default stays");
        assert_eq!(from(json!({"theme": "daylight"})), ("graphite".into(), Appearance::Light), "version 1");
        assert_eq!(from(json!({"version": 3, "palette": "nord", "appearance": "light"})), ("nord".into(), Appearance::Light));
    }

    #[test]
    fn every_palette_opens_light_and_dark() {
        for p in &palette::PALETTES {
            for (appearance, dark) in [(Appearance::Light, false), (Appearance::Dark, true)] {
                let s = Settings { palette: p.id.into(), appearance, ..Settings::default() };
                assert_eq!((s.dark(), s.tokens().dark), (dark, dark), "{}", p.id);
            }
        }
    }

    #[test]
    fn migration_keeps_new_keys_and_current_versions() {
        let v = migrate(json!({"version": 1, "theme": "ember", "palette": "nord"}));
        assert_eq!(v["palette"], "nord");
        assert!(v.get("theme").is_none());
        let v = migrate(json!({"version": 2, "theme": "ember"}));
        assert_eq!(v["theme"], "ember");
    }

    #[test]
    fn motion_factor_and_rows() {
        let mut s = Settings::default();
        assert_eq!(s.motion_factor(), 1.0);
        s.animation_speed = 2.0;
        assert_eq!(s.motion_factor(), 0.5);
        s.motion = Motion::Off;
        assert_eq!(s.motion_factor(), 0.0);
        s.density = Density::Compact;
        assert!(s.row_height() < Settings::default().row_height());
    }

    #[test]
    fn current_is_shared() {
        let s = Settings {
            palette: "neon".into(),
            ..Settings::default()
        };
        set_current(s.clone());
        assert_eq!(current(), s);
    }
}
