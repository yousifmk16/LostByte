//! Color palettes and accent colors for the `Theme` global.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(v: u32) -> Rgb {
        Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let f = |a: u8, b: u8| {
            (a as f32 + (b as f32 - a as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Rgb(f(self.0, other.0), f(self.1, other.1), f(self.2, other.2))
    }

    pub fn luminance(self) -> f32 {
        let lin = |c: u8| {
            let c = c as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.0) + 0.7152 * lin(self.1) + 0.0722 * lin(self.2)
    }

    pub fn contrast(self, other: Rgb) -> f32 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    pub fn to_slint(self) -> slint::Color {
        slint::Color::from_rgb_u8(self.0, self.1, self.2)
    }
}

const WHITE: Rgb = Rgb(255, 255, 255);
const BLACK: Rgb = Rgb(0, 0, 0);

/// The base colors of a palette in light or in dark; [`tokens`] works out the rest.
#[derive(Debug, Clone, Copy)]
pub struct Shades {
    pub dark: bool,
    pub canvas: Rgb,
    pub chrome: Rgb,
    pub surface: Rgb,
    pub panel: Rgb,
    pub control: Rgb,
    pub line: Rgb,
    pub text: Rgb,
    pub text_muted: Rgb,
    pub accent: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub danger: Rgb,
}

/// A color palette. Light or dark is a setting of its own, so every palette has both.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub id: &'static str,
    pub name: &'static str,
    dark: Shades,
    light: Shades,
}

impl Palette {
    pub fn shades(&self, dark: bool) -> &Shades {
        if dark { &self.dark } else { &self.light }
    }
}

const fn shades(dark: bool, c: [u32; 12]) -> Shades {
    Shades {
        dark,
        canvas: Rgb::hex(c[0]),
        chrome: Rgb::hex(c[1]),
        surface: Rgb::hex(c[2]),
        panel: Rgb::hex(c[3]),
        control: Rgb::hex(c[4]),
        line: Rgb::hex(c[5]),
        text: Rgb::hex(c[6]),
        text_muted: Rgb::hex(c[7]),
        accent: Rgb::hex(c[8]),
        ok: Rgb::hex(c[9]),
        warn: Rgb::hex(c[10]),
        danger: Rgb::hex(c[11]),
    }
}

const fn pal(id: &'static str, name: &'static str, dark: [u32; 12], light: [u32; 12]) -> Palette {
    Palette { id, name, dark: shades(true, dark), light: shades(false, light) }
}

/// Each palette's dark colors, then its light ones, in the order of the fields of [`Shades`].
pub const PALETTES: [Palette; 8] = [
    pal(
        "tide",
        "Tide",
        [
            0x0a2530, 0x0e2d3a, 0x123845, 0x163f4d, 0x1b4553, 0x2b5a6a,
            0xe8f2f3, 0xb5ccd3, 0x8ed3e2, 0x7fdba6, 0xffab70, 0xff9d90,
        ],
        [
            0xdce3e9, 0xe6ebf0, 0xeef2f5, 0xffffff, 0xffffff, 0xcfd8df,
            0x16202b, 0x43505d, 0x0f56b3, 0x1a7a45, 0x8f5800, 0xb3261e,
        ],
    ),
    pal(
        "graphite",
        "Graphite",
        [
            0x08090c, 0x0a0b0f, 0x0d0e12, 0x111217, 0x15161c, 0x222329,
            0xeceef2, 0x9aa0ad, 0x7c8cff, 0x6fd6a2, 0xe8ac4a, 0xf08080,
        ],
        [
            0xe9ebef, 0xf3f4f7, 0xf7f8fa, 0xffffff, 0xffffff, 0xdcdfe5,
            0x1b1d22, 0x50555f, 0x2f6fde, 0x1d8a4e, 0xa86400, 0xc4314b,
        ],
    ),
    pal(
        "midnight",
        "Midnight",
        [
            0x070b16, 0x0b1120, 0x0e1526, 0x141c31, 0x18213a, 0x222c47,
            0xe6ecff, 0xaab4d4, 0x7aa2ff, 0x6fd6a8, 0xffab70, 0xff8a9a,
        ],
        [
            0xdfe5f5, 0xe9eefa, 0xf1f4fc, 0xffffff, 0xffffff, 0xcdd6ec,
            0x141c31, 0x445070, 0x2b5bd7, 0x177a4c, 0x935a00, 0xc02c48,
        ],
    ),
    pal(
        "nord",
        "Nord",
        [
            0x242933, 0x2b303b, 0x2e3440, 0x353c4a, 0x3b4252, 0x434c5e,
            0xeceff4, 0xc0c8d6, 0x88c0d0, 0xa3be8c, 0xeaa579, 0xe08f96,
        ],
        [
            0xe5e9f0, 0xeceff4, 0xf2f4f8, 0xffffff, 0xffffff, 0xd0d7e3,
            0x2e3440, 0x4c566a, 0x3f6796, 0x3f7030, 0x8a5a00, 0xb03a46,
        ],
    ),
    pal(
        "ember",
        "Ember",
        [
            0x14100e, 0x1a1512, 0x1e1815, 0x251e1a, 0x2a221d, 0x3a2f28,
            0xf3ebe4, 0xc9b9ab, 0xff9f5a, 0x9fd38a, 0xffb48c, 0xff7a6b,
        ],
        [
            0xf1e6dc, 0xf6eee6, 0xfaf4ee, 0xfffdfa, 0xfffdfa, 0xe2d1c1,
            0x2a1f18, 0x5f4e41, 0xb04a00, 0x3d7430, 0x8c5a00, 0xbf3527,
        ],
    ),
    pal(
        "neon",
        "Neon",
        [
            0x0b0813, 0x110c1d, 0x140f22, 0x1b142d, 0x201835, 0x2e2247,
            0xf1eaff, 0xbfb1dd, 0xc77dff, 0x4ff0b5, 0xffab70, 0xff5c8a,
        ],
        [
            0xebe4f6, 0xf1ecfa, 0xf6f2fc, 0xffffff, 0xffffff, 0xdacdee,
            0x21163a, 0x5b4d7a, 0x8527c9, 0x0b7a55, 0x8a5a00, 0xc4215a,
        ],
    ),
    pal(
        "forest",
        "Forest",
        [
            0x0c120f, 0x101813, 0x131c17, 0x18241d, 0x1c2a22, 0x263a2e,
            0xe7f2ea, 0xaec6b6, 0x6fdc9c, 0x7fd1a0, 0xf0a56a, 0xf08a7a,
        ],
        [
            0xe0ebe3, 0xe9f1eb, 0xf0f6f1, 0xffffff, 0xffffff, 0xc8dacd,
            0x14231a, 0x415949, 0x1a7a45, 0x1a7a45, 0x855c00, 0xb83a2a,
        ],
    ),
    pal(
        "contrast",
        "High contrast",
        [
            0x000000, 0x000000, 0x000000, 0x0a0a0a, 0x111111, 0x9a9a9a,
            0xffffff, 0xf0f0f0, 0x5ce1ff, 0x5dff8f, 0xffa64d, 0xff6b6b,
        ],
        [
            0xffffff, 0xffffff, 0xffffff, 0xffffff, 0xffffff, 0x5a5a5a,
            0x000000, 0x1f1f1f, 0x0033a0, 0x00591f, 0x6b4100, 0xa30000,
        ],
    ),
];

#[derive(Debug, Clone, Copy)]
pub struct Accent {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: Rgb,
    pub light: Rgb,
}

const fn acc(id: &'static str, name: &'static str, dark: u32, light: u32) -> Accent {
    Accent {
        id,
        name,
        dark: Rgb::hex(dark),
        light: Rgb::hex(light),
    }
}

pub const ACCENTS: [Accent; 8] = [
    acc("blue", "Blue", 0x8ab8ff, 0x2f6fde),
    acc("violet", "Violet", 0xb49bff, 0x6b4fd8),
    acc("pink", "Pink", 0xff8fc8, 0xc0307a),
    acc("red", "Red", 0xff8a80, 0xc62f2f),
    acc("orange", "Orange", 0xffae6b, 0xb35400),
    acc("amber", "Bronze", 0xd8a878, 0x8a5a2b),
    acc("green", "Green", 0x7fdc9c, 0x1d7f45),
    acc("teal", "Teal", 0x6fdbe0, 0x0b7c86),
];

pub const DEFAULT_PALETTE: &str = "tide";
pub const PALETTE_ACCENT: &str = "palette";

pub fn palette(id: &str) -> &'static Palette {
    PALETTES.iter().find(|p| p.id == id).unwrap_or(&PALETTES[0])
}

pub fn accent(id: &str) -> Option<&'static Accent> {
    ACCENTS.iter().find(|a| a.id == id)
}

pub fn is_known_palette(id: &str) -> bool {
    PALETTES.iter().any(|p| p.id == id)
}

pub fn is_known_accent(id: &str) -> bool {
    id == PALETTE_ACCENT || accent(id).is_some()
}

pub fn accent_color(p: &Shades, accent_id: &str) -> Rgb {
    match accent(accent_id) {
        Some(a) if p.dark => a.dark,
        Some(a) => a.light,
        None => p.accent,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tokens {
    pub dark: bool,
    pub canvas: Rgb,
    pub chrome: Rgb,
    pub surface: Rgb,
    pub panel: Rgb,
    pub control: Rgb,
    pub hover: Rgb,
    pub selected: Rgb,
    pub track: Rgb,
    pub line: Rgb,
    pub line_strong: Rgb,
    pub control_border: Rgb,
    pub check_border: Rgb,
    pub text: Rgb,
    pub text_soft: Rgb,
    pub text_muted: Rgb,
    pub text_faint: Rgb,
    pub accent: Rgb,
    /// Second stop of accent gradients (logo, primary buttons, progress bars).
    pub accent_2: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub on_accent: Rgb,
    pub focus: Rgb,
    pub link: Rgb,
    pub link_hover: Rgb,
    pub saving: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub danger: Rgb,
    pub tag_info_bg: Rgb,
    pub tag_ok_bg: Rgb,
    pub tag_ok_fg: Rgb,
    pub tag_danger_bg: Rgb,
    pub tag_danger_fg: Rgb,
    pub popover_border: Rgb,
    /// Space that can be freed, and nothing else, in every palette. Other colors keep a
    /// distance from it (see the tests).
    pub free: Rgb,
    /// The part of an item that stays when the rest is freed, and a soft fill.
    pub free_dull: Rgb,
    pub free_soft: Rgb,
    pub on_free: Rgb,
    /// The map: frames by depth, and the text on colored blocks.
    pub shells: [Rgb; 4],
    pub ink: Rgb,
}

pub fn tokens(palette_id: &str, accent_id: &str, dark: bool) -> Tokens {
    let family = palette(palette_id);
    let p = family.shades(dark);
    let a = accent_color(p, accent_id);
    let (toward, away) = if p.dark {
        (WHITE, BLACK)
    } else {
        (BLACK, WHITE)
    };
    let on_accent = if a.contrast(BLACK) >= a.contrast(WHITE) {
        Rgb::hex(0x0b1220)
    } else {
        WHITE
    };
    let free = Rgb::hex(if p.dark { 0xffd645 } else { 0xffc933 });
    let ink = if p.dark { p.canvas } else { p.text };
    // High contrast has very strong lines; frames stay calm there.
    let depth = if family.id == "contrast" { 0.3 } else { 1.0 };
    let shells = [0.0, 0.4, 0.7, 0.95].map(|t| p.surface.mix(p.line, t * depth));
    Tokens {
        dark: p.dark,
        canvas: p.canvas,
        chrome: p.chrome,
        surface: p.surface,
        panel: p.panel,
        control: p.control,
        hover: p.panel.mix(p.text, 0.06),
        selected: p.surface.mix(a, if p.dark { 0.24 } else { 0.18 }),
        track: p.line.mix(p.surface, 0.15).mix(toward, 0.03),
        line: p.line,
        line_strong: p.line.mix(p.text, 0.06),
        control_border: p.line.mix(p.text, 0.14),
        check_border: p.line.mix(p.text, 0.5),
        text: p.text,
        text_soft: p.text.mix(p.text_muted, 0.5),
        text_muted: p.text_muted,
        text_faint: p.text_muted.mix(p.surface, 0.12),
        accent: a,
        accent_2: accent_2(family, p, accent_id, a),
        accent_hover: a.mix(toward, 0.16),
        accent_pressed: a.mix(away, 0.14),
        on_accent,
        focus: p.text,
        link: a.mix(toward, 0.2),
        link_hover: a.mix(toward, 0.5),
        saving: a.mix(p.text, 0.55),
        ok: p.ok,
        warn: p.warn,
        danger: p.danger,
        tag_info_bg: p.panel.mix(a, 0.22),
        tag_ok_bg: p.panel.mix(p.ok, 0.2),
        tag_ok_fg: p.ok.mix(p.text, 0.45),
        tag_danger_bg: p.panel.mix(p.danger, 0.16),
        tag_danger_fg: p.danger.mix(p.text, 0.55),
        popover_border: p.line.mix(p.text, 0.12),
        free,
        free_dull: free.mix(p.canvas, 0.3),
        free_soft: p.panel.mix(free, if p.dark { 0.22 } else { 0.45 }),
        on_free: ink,
        shells,
        ink,
    }
}

/// The gradient partner of accent `a`: violet next to the default blue on dark Graphite, else a
/// lighter (dark palettes) or deeper (light palettes) shift of the accent toward violet.
fn accent_2(family: &Palette, p: &Shades, accent_id: &str, a: Rgb) -> Rgb {
    if family.id == "graphite" && p.dark && accent(accent_id).is_none() {
        return Rgb::hex(0xa78bfa);
    }
    if p.dark {
        a.mix(Rgb::hex(0xa78bfa), 0.45)
    } else {
        a.mix(Rgb::hex(0x6b4fd8), 0.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filetype::Bucket;

    /// Every palette in dark and in light.
    fn both() -> impl Iterator<Item = (&'static Palette, bool)> {
        PALETTES.iter().flat_map(|p| [(p, true), (p, false)])
    }

    #[test]
    fn lookup_falls_back_to_default() {
        assert_eq!(palette("nord").id, "nord");
        assert_eq!(palette("no-such").id, DEFAULT_PALETTE);
        assert!(accent("teal").is_some());
        assert!(accent("palette").is_none());
        assert!(is_known_accent(PALETTE_ACCENT));
        assert!(!is_known_palette("x"));
    }

    #[test]
    fn ids_are_unique_and_enough_choices() {
        let mut ids: Vec<_> = PALETTES.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), PALETTES.len());
        assert!(PALETTES.len() >= 6);
        for p in &PALETTES {
            assert!(p.shades(true).dark && !p.shades(false).dark, "{}", p.id);
            let (d, l) = (p.shades(true), p.shades(false));
            assert!(d.canvas.luminance() < d.text.luminance(), "{} dark", p.id);
            assert!(l.canvas.luminance() > l.text.luminance(), "{} light", p.id);
        }
        let mut a: Vec<_> = ACCENTS.iter().map(|a| a.id).collect();
        a.dedup();
        assert_eq!(a.len(), ACCENTS.len());
    }

    #[test]
    fn text_is_readable_on_every_palette() {
        for (p, dark) in both() {
            for accent in std::iter::once(PALETTE_ACCENT).chain(ACCENTS.iter().map(|a| a.id)) {
                let t = tokens(p.id, accent, dark);
                assert!(t.text.contrast(t.panel) >= 7.0, "{} text", p.id);
                assert!(t.text_muted.contrast(t.panel) >= 4.5, "{} muted", p.id);
                assert!(
                    t.on_accent.contrast(t.accent) >= 4.5,
                    "{} on {accent}",
                    p.id
                );
                assert!(
                    t.accent.contrast(t.surface) >= 3.0,
                    "{} accent {accent}",
                    p.id
                );
            }
        }
    }

    #[test]
    fn small_text_and_control_edges_meet_wcag_aa() {
        for (p, dark) in both() {
            for accent in std::iter::once(PALETTE_ACCENT).chain(ACCENTS.iter().map(|a| a.id)) {
                let t = tokens(p.id, accent, dark);
                for bg in [t.canvas, t.chrome, t.surface, t.panel] {
                    assert!(t.text_faint.contrast(bg) >= 4.5, "{} faint", p.id);
                }
                for bg in [t.canvas, t.surface, t.panel, t.control] {
                    assert!(t.check_border.contrast(bg) >= 3.0, "{} check edge", p.id);
                }
                assert!(t.link.contrast(t.panel) >= 4.5, "{} link {accent}", p.id);
                assert!(t.warn.contrast(t.panel) >= 4.5, "{} warn", p.id);
                assert!(
                    t.saving.contrast(t.tag_info_bg) >= 4.5,
                    "{} info tag {accent}",
                    p.id
                );
                assert!(t.tag_ok_fg.contrast(t.tag_ok_bg) >= 4.5, "{} ok tag", p.id);
                assert!(
                    t.tag_danger_fg.contrast(t.tag_danger_bg) >= 4.5,
                    "{} danger tag",
                    p.id
                );
            }
        }
    }

    #[test]
    fn accent_follows_choice_and_mode() {
        let dark = tokens("graphite", "teal", true);
        assert_eq!(dark.accent, accent("teal").unwrap().dark);
        let light = tokens("graphite", "teal", false);
        assert_eq!(light.accent, accent("teal").unwrap().light);
        assert_eq!(
            tokens("nord", PALETTE_ACCENT, true).accent,
            palette("nord").shades(true).accent
        );
    }

    #[test]
    fn graphite_matches_the_redesign() {
        let t = tokens("graphite", PALETTE_ACCENT, true);
        assert_eq!(t.canvas, Rgb::hex(0x08090c));
        assert_eq!(t.panel, Rgb::hex(0x111217));
        assert_eq!(t.accent, Rgb::hex(0x7c8cff));
        assert_eq!(t.accent_2, Rgb::hex(0xa78bfa));
    }

    #[test]
    fn color_math() {
        assert_eq!(
            Rgb(0, 0, 0).mix(Rgb(255, 255, 255), 0.5),
            Rgb(128, 128, 128)
        );
        assert!((WHITE.contrast(BLACK) - 21.0).abs() < 0.01);
        assert_eq!(Rgb::hex(0x123456), Rgb(0x12, 0x34, 0x56));
    }

    /// Difference between two colors as people see it (OKLab).
    fn distance(a: Rgb, b: Rgb) -> f32 {
        let lab = |c: Rgb| {
            let lin = |c: u8| {
                let c = f32::from(c) / 255.0;
                if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            let (r, g, b) = (lin(c.0), lin(c.1), lin(c.2));
            let l = (0.412_221_5 * r + 0.536_332_5 * g + 0.051_445_9 * b).cbrt();
            let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_397 * b).cbrt();
            let s = (0.088_302_5 * r + 0.281_718_8 * g + 0.629_978_7 * b).cbrt();
            [
                0.210_454_3 * l + 0.793_617_8 * m - 0.004_072 * s,
                1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
                0.025_904 * l + 0.782_771_8 * m - 0.808_675_8 * s,
            ]
        };
        lab(a).iter().zip(lab(b)).map(|(a, b)| (a - b).powi(2)).sum::<f32>().sqrt()
    }

    #[test]
    fn only_space_that_can_be_freed_is_yellow() {
        for (p, dark) in both() {
            for accent in std::iter::once(PALETTE_ACCENT).chain(ACCENTS.iter().map(|a| a.id)) {
                let t = tokens(p.id, accent, dark);
                for (what, c) in [("accent", t.accent), ("warning", t.warn), ("danger", t.danger), ("ok", t.ok)] {
                    assert!(distance(t.free, c) >= 0.11, "{} {accent} {dark}: {what} {}", p.id, distance(t.free, c));
                }
            }
            let t = tokens(p.id, PALETTE_ACCENT, dark);
            for b in Bucket::ALL {
                let [r, g, bl] = b.rgb_in(dark);
                assert!(distance(t.free, Rgb(r, g, bl)) >= 0.11, "{} {dark}: {}", p.id, b.label());
            }
        }
    }

    #[test]
    fn the_map_is_readable_in_every_palette() {
        for (p, dark) in both() {
            let t = tokens(p.id, PALETTE_ACCENT, dark);
            assert!(t.on_free.contrast(t.free) >= 7.0, "{} {dark} on yellow", p.id);
            assert!(t.ink.contrast(t.free_dull) >= 4.5, "{} {dark} on dull yellow", p.id);
            assert!(t.text.contrast(t.free_soft) >= 4.5, "{} {dark} on soft yellow", p.id);
            for b in Bucket::ALL {
                let [r, g, bl] = b.rgb_in(dark);
                assert!(t.ink.contrast(Rgb(r, g, bl)) >= 4.5, "{} {dark} on {}", p.id, b.label());
            }
            for s in t.shells {
                assert!(t.text.contrast(s) >= 4.5 && t.text_soft.contrast(s) >= 4.5, "{} {dark} frame {s:?}", p.id);
            }
        }
    }
}
