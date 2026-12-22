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

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub id: &'static str,
    pub name: &'static str,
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

const fn pal(id: &'static str, name: &'static str, dark: bool, c: [u32; 12]) -> Palette {
    Palette {
        id,
        name,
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

pub const PALETTES: [Palette; 8] = [
    pal(
        "graphite",
        "Graphite",
        true,
        [
            0x08090c, 0x0a0b0f, 0x0d0e12, 0x111217, 0x15161c, 0x222329, 0xeceef2, 0x9aa0ad,
            0x7c8cff, 0x6fd6a2, 0xe8ac4a, 0xf08080,
        ],
    ),
    pal(
        "midnight",
        "Midnight",
        true,
        [
            0x070b16, 0x0b1120, 0x0e1526, 0x141c31, 0x18213a, 0x222c47, 0xe6ecff, 0xaab4d4,
            0x7aa2ff, 0x6fd6a8, 0xf2b45a, 0xff8a9a,
        ],
    ),
    pal(
        "nord",
        "Nord",
        true,
        [
            0x242933, 0x2b303b, 0x2e3440, 0x353c4a, 0x3b4252, 0x434c5e, 0xeceff4, 0xc0c8d6,
            0x88c0d0, 0xa3be8c, 0xebcb8b, 0xbf616a,
        ],
    ),
    pal(
        "ember",
        "Ember",
        true,
        [
            0x14100e, 0x1a1512, 0x1e1815, 0x251e1a, 0x2a221d, 0x3a2f28, 0xf3ebe4, 0xc9b9ab,
            0xff9f5a, 0x9fd38a, 0xf5c451, 0xff7a6b,
        ],
    ),
    pal(
        "neon",
        "Neon",
        true,
        [
            0x0b0813, 0x110c1d, 0x140f22, 0x1b142d, 0x201835, 0x2e2247, 0xf1eaff, 0xbfb1dd,
            0xc77dff, 0x4ff0b5, 0xffd166, 0xff5c8a,
        ],
    ),
    pal(
        "forest",
        "Forest",
        true,
        [
            0x0c120f, 0x101813, 0x131c17, 0x18241d, 0x1c2a22, 0x263a2e, 0xe7f2ea, 0xaec6b6,
            0x6fdc9c, 0x7fd1a0, 0xe6c35c, 0xf08a7a,
        ],
    ),
    pal(
        "daylight",
        "Daylight",
        false,
        [
            0xe9ebef, 0xf3f4f7, 0xf7f8fa, 0xffffff, 0xffffff, 0xdcdfe5, 0x1b1d22, 0x50555f,
            0x2f6fde, 0x1d8a4e, 0xa86400, 0xc4314b,
        ],
    ),
    pal(
        "contrast",
        "High contrast",
        true,
        [
            0x000000, 0x000000, 0x000000, 0x0a0a0a, 0x111111, 0x9a9a9a, 0xffffff, 0xf0f0f0,
            0xffe94a, 0x5dff8f, 0xffb84d, 0xff6b6b,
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
    acc("amber", "Amber", 0xf5c451, 0x8f6400),
    acc("green", "Green", 0x7fdc9c, 0x1d7f45),
    acc("teal", "Teal", 0x6fdbe0, 0x0b7c86),
];

pub const DEFAULT_PALETTE: &str = "graphite";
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

pub fn accent_color(p: &Palette, accent_id: &str) -> Rgb {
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
}

pub fn tokens(palette_id: &str, accent_id: &str) -> Tokens {
    let p = palette(palette_id);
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
        accent_2: accent_2(p, accent_id, a),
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
    }
}

/// The gradient partner of accent `a`: violet next to the default blue on Graphite, else a
/// lighter (dark palettes) or deeper (light palettes) shift of the accent toward violet.
fn accent_2(p: &Palette, accent_id: &str, a: Rgb) -> Rgb {
    if p.id == DEFAULT_PALETTE && accent(accent_id).is_none() {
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
        assert!(PALETTES.iter().any(|p| !p.dark));
        let mut a: Vec<_> = ACCENTS.iter().map(|a| a.id).collect();
        a.dedup();
        assert_eq!(a.len(), ACCENTS.len());
    }

    #[test]
    fn text_is_readable_on_every_palette() {
        for p in &PALETTES {
            for accent in std::iter::once(PALETTE_ACCENT).chain(ACCENTS.iter().map(|a| a.id)) {
                let t = tokens(p.id, accent);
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
        for p in &PALETTES {
            for accent in std::iter::once(PALETTE_ACCENT).chain(ACCENTS.iter().map(|a| a.id)) {
                let t = tokens(p.id, accent);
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
        let dark = tokens("graphite", "teal");
        assert_eq!(dark.accent, accent("teal").unwrap().dark);
        let light = tokens("daylight", "teal");
        assert_eq!(light.accent, accent("teal").unwrap().light);
        assert_eq!(
            tokens("nord", PALETTE_ACCENT).accent,
            palette("nord").accent
        );
    }

    #[test]
    fn graphite_matches_the_redesign() {
        let t = tokens("graphite", PALETTE_ACCENT);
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
}
