//! Fits names into the map's blocks: the bigger a block is, the bigger its name, and the shape
//! of the block decides how wide the letters are.

include!(concat!(env!("OUT_DIR"), "/letters.rs"));

/// Font families by index, as `Face` in `ui/map.slint`: the five widths, widest first, then the
/// app's text font.
pub const WIDTHS: usize = 5;
pub const TEXT: usize = 5;

pub const MIN_SIZE: f32 = 12.0;
const MAX_SIZE: f32 = 68.0;
/// From one line of a name to the next, and the size's line, in font sizes.
pub const LINE: f32 = 1.04;
const SIZE_LINE: f32 = 1.12;
/// What drawing may add by rounding each letter to a pixel.
const SPARE: f32 = 1.02;
/// A name goes on in a new line at its extension only when it would shrink to this otherwise.
const SPLIT_EXTENSION: f32 = 0.6;

#[derive(Debug, Clone, PartialEq)]
pub struct Fit {
    pub lines: Vec<String>,
    /// Font size of the name, and which of the fonts.
    pub size: f32,
    pub face: usize,
    /// Font size of the line with the item's size, if there is room for it.
    pub sub: Option<f32>,
    pub pad: f32,
    /// One line that may have to be cut with "…".
    pub cut: bool,
}

/// Width of `c` at font size 1. A letter the fonts do not have comes from a Windows font.
fn letter(c: char, face: usize) -> f32 {
    let known = match c {
        ' '..='\u{24f}' => LETTERS.get(c as usize - 0x20),
        _ => LETTERS.binary_search_by_key(&c, |l| l.0).ok().map(|i| &LETTERS[i]),
    };
    match known.map(|l| l.1[face]) {
        Some(w) if w > 0 => f32::from(w) / 1000.0,
        _ if is_wide(c) => 1.05,
        // Marks drawn on the letter before them.
        _ if matches!(c, '\u{300}'..='\u{36f}' | '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}' | '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}') => 0.0,
        _ => 0.75,
    }
}

/// Chinese, Japanese, Korean and emoji: as wide as they are high.
fn is_wide(c: char) -> bool {
    matches!(c, '\u{1100}'..='\u{11ff}' | '\u{2e80}'..='\u{a4cf}' | '\u{ac00}'..='\u{d7ff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}' | '\u{1f000}'..)
}

/// Korean has spaces between words.
fn is_korean(c: char) -> bool {
    matches!(c, '\u{1100}'..='\u{11ff}' | '\u{ac00}'..='\u{d7ff}')
}

fn in_font(name: &str) -> bool {
    name.chars().all(|c| c < '\u{250}' || LETTERS.binary_search_by_key(&c, |l| l.0).is_ok_and(|i| LETTERS[i].1[0] > 0))
}

pub fn width(text: &str, face: usize) -> f32 {
    text.chars().map(|c| letter(c, face)).sum::<f32>() * SPARE
}

/// Where a name may go on in the next line: after a space, `-` or `_`, before a `.` (with
/// `at_dots`), and between Chinese and Japanese letters.
fn parts(name: &str, at_dots: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev: Option<char> = None;
    for (i, c) in name.char_indices() {
        let splits = match prev {
            None => false,
            Some(p) => {
                // ".mp4" stays whole and goes to the next line with its dot.
                (at_dots && c == '.' && !matches!(p, '.' | ' '))
                    // "Hades II" / "› Content"
                    || (matches!(p, ' ' | '-' | '_') && !matches!(c, ' ' | '-' | '_') && !name[..i].ends_with("› "))
                    || (is_wide(p) && is_wide(c) && !is_korean(p))
            }
        };
        if splits {
            out.push(&name[start..i]);
            start = i;
        }
        prev = Some(c);
    }
    out.push(&name[start..]);
    out
}

/// Fills lines of at most `max` (in font sizes); `None` when a part alone is wider.
fn wrap(parts: &[(&str, f32, f32)], max: f32) -> Option<Vec<String>> {
    let mut lines = vec![String::new()];
    let mut used = 0.0;
    for &(text, full, trimmed) in parts {
        if trimmed > max {
            return None;
        }
        if used > 0.0 && used + trimmed > max {
            lines.push(String::new());
            used = 0.0;
        }
        lines.last_mut()?.push_str(text);
        used += full;
    }
    for l in &mut lines {
        l.truncate(l.trim_end().len());
    }
    Some(lines)
}

/// [`wrap`] with lines of about the same length: "Baldurs / Gate 3", not "Baldurs Gate / 3".
fn wrap_even(parts: &[(&str, f32, f32)], max: f32) -> Option<Vec<String>> {
    let mut best = wrap(parts, max)?;
    if best.len() > 1 {
        let mut w = max * 0.94;
        while w > max * 0.45 {
            match wrap(parts, w) {
                Some(l) if l.len() <= best.len() => best = l,
                _ => break,
            }
            w *= 0.94;
        }
    }
    Some(best)
}

/// The label for a block of `w` by `h`, or `None` when nothing readable fits.
pub fn fit(name: &str, size: &str, w: f32, h: f32) -> Option<Fit> {
    if w < 44.0 || h < 16.0 || name.is_empty() {
        return None;
    }
    let side = (w * h).sqrt();
    let pad = (side * 0.045).clamp(5.0, 14.0);
    let (iw, ih) = (w - 2.0 * pad, h - 2.0 * pad);
    // Fonts from Windows for other alphabets have one width.
    let all = in_font(name);
    let [whole, split] = [false, true].map(|at_dots| {
        let pieces = parts(name, at_dots);
        (0..=TEXT)
            .map(|f| pieces.iter().map(|p| (*p, width(p, f), width(p.trim_end(), f))).collect())
            .collect::<Vec<Vec<(&str, f32, f32)>>>()
    });
    let size_w = width(size, TEXT);
    let start = (side * 0.15).clamp(MIN_SIZE, MAX_SIZE);
    let mut f = start;
    loop {
        let measured = if f > start * SPLIT_EXTENSION { &whole } else { &split };
        let faces = if !all || f < 15.0 { TEXT..TEXT + 1 } else { 0..WIDTHS };
        for face in faces {
            let Some(lines) = wrap_even(&measured[face], iw / f) else { continue };
            if lines.len() > 3 {
                continue;
            }
            let sub = f.min(iw / size_w);
            let sub = (sub >= MIN_SIZE).then_some(sub);
            let need = lines.len() as f32 * f * LINE + sub.map_or(0.0, |s| s * SIZE_LINE);
            if need <= ih && (sub.is_some() || f < 15.0) {
                return Some(Fit { lines, size: f, face, sub, pad, cut: false });
            }
        }
        if f <= MIN_SIZE {
            break;
        }
        f = if f * 0.92 < MIN_SIZE { MIN_SIZE } else { f * 0.92 };
    }
    let two = ih >= MIN_SIZE * (LINE + SIZE_LINE) && size_w * MIN_SIZE <= iw;
    let pad = pad.min((h - MIN_SIZE * LINE) / 2.0).max(1.0);
    Some(Fit { lines: vec![name.to_string()], size: MIN_SIZE, face: TEXT, sub: two.then_some(MIN_SIZE), pad, cut: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 12] = [
        "a", "Videos", "Baldurs Gate 3", "steamapps", "hiberfil.sys", "node_modules", "IMG_2024-08-14_18-22-07.mp4",
        "صور العائلة", "写真とビデオ", "Документы 2024", "this name has a great many words in it and goes on for ever.tar.gz",
        "ThisNameHasNoPlaceToBreakAndIsFarTooLongForASmallBlock",
    ];

    #[test]
    fn letters_are_in_order_and_get_narrower() {
        assert!(LETTERS.windows(2).all(|w| w[0].0 < w[1].0));
        for c in ['a', 'M', '3', 'é', '…'] {
            assert!((1..WIDTHS).all(|f| letter(c, f) <= letter(c, f - 1)), "{c}");
        }
    }

    #[test]
    fn every_label_stays_in_its_block() {
        for name in NAMES {
            for w in (4..90).map(|i| (i * i) as f32 / 5.0) {
                for h in (4..70).map(|i| (i * i) as f32 / 5.0) {
                    let Some(f) = fit(name, "888.8 GB", w, h) else { continue };
                    assert!((MIN_SIZE..=MAX_SIZE).contains(&f.size));
                    let high = 2.0 * f.pad + f.lines.len() as f32 * f.size * LINE + f.sub.map_or(0.0, |s| s * SIZE_LINE);
                    assert!(high <= h + 0.1 || (f.cut && f.sub.is_none() && high <= h + 2.0), "{name} {w}x{h}: {f:?}");
                    if !f.cut {
                        for l in &f.lines {
                            assert!(width(l, f.face) * f.size + 2.0 * f.pad <= w + 0.1, "{name} {w}x{h}: {f:?}");
                        }
                        assert_eq!(f.lines.concat().replace(' ', ""), name.replace(' ', ""));
                    }
                }
            }
        }
    }

    #[test]
    fn bigger_blocks_have_bigger_names() {
        let size = |w, h| fit("Videos", "12.4 GB", w, h).map_or(0.0, |f| f.size);
        assert!(size(900.0, 600.0) > size(300.0, 200.0) && size(300.0, 200.0) > size(80.0, 50.0));
        assert_eq!(size(30.0, 200.0), 0.0);
    }

    #[test]
    fn the_shape_picks_the_letter_width() {
        assert_eq!(fit("Videos", "12.4 GB", 700.0, 300.0).unwrap().face, 0);
        assert!(fit("steamapps", "12.4 GB", 170.0, 700.0).unwrap().face > 0);
        assert_eq!(fit("صور", "12.4 GB", 700.0, 300.0).unwrap().face, TEXT);
    }

    #[test]
    fn lines_are_even() {
        assert_eq!(fit("Baldurs Gate 3", "120 GB", 260.0, 420.0).unwrap().lines, ["Baldurs", "Gate 3"]);
        assert_eq!(parts("IMG_01-a b.tar.gz", true), ["IMG_", "01-", "a ", "b", ".tar", ".gz"]);
        assert_eq!(parts("Hades II › Content.x", false), ["Hades ", "II ", "› Content.x"]);
        assert_eq!(parts("여행 사진", true), ["여행 ", "사진"]);
        assert_eq!(parts("旅行", true), ["旅", "行"]);
    }

    #[test]
    fn an_extension_gets_its_own_line_only_to_keep_the_name_big() {
        assert_eq!(fit("Textures.pak", "700 MB", 440.0, 370.0).unwrap().lines, ["Textures.pak"]);
        assert_eq!(fit("liblostbyte.rlib", "210 MB", 90.0, 400.0).unwrap().lines, ["liblostbyte", ".rlib"]);
    }
}
