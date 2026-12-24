//! "Video settings": the card for the videos selected in the opened list. Each setting follows
//! the page (and the kind the detected one) until the user picks another.

use lostbyte_shrink::video::{Quality, VideoKind, auto};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::options::VideoSettings;
use super::plan::{self, Item, Kind, OwnSettings};
use super::{Ctl, format, shown_items, update, video_meta};
use crate::lists::{self, path_key};
use crate::{AppWindow, OwnVideo, ShrinkState};

/// CRF/CQ a switch to "Manual" starts from.
const MANUAL_START: u32 = 30;
const CODECS: [&str; 3] = ["AV1", "H.265", "H.264"];

/// The codecs this PC can encode to, as indices into [`CODECS`].
fn codecs(c: &Ctl) -> Vec<usize> {
    (0..CODECS.len()).filter(|codec| plan::video_mode_available(codec * 2, &c.caps)).collect()
}

fn selected(c: &Ctl) -> Vec<&Item> {
    if c.expanded != Some(Kind::Video.index()) {
        return Vec::new();
    }
    shown_items(c).iter().filter(|i| lists::is_selected(lists::SHRINK, path_key(&i.path))).collect()
}

/// The value all of them share.
fn common<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|v| v == first).then_some(first)
}

fn high_fps(i: &Item) -> bool {
    i.probe().and_then(|p| p.video()).is_some_and(|v| auto::lowered_fps(v.fps).is_some())
}

/// Fills the card from the selected videos; none selected hides it.
pub fn show(ui: &AppWindow, c: &Ctl) {
    let s = ui.global::<ShrinkState>();
    let picked = selected(c);
    let Some(first) = picked.first() else { return s.set_own(OwnVideo::default()) };
    let settings: Vec<VideoSettings> = picked.iter().map(|i| i.settings(c.video())).collect();
    let index = |i: Option<usize>| i.map_or(-1, |i| i as i32);
    let codecs = codecs(c);
    let quality = common(settings.iter().map(|s| s.tuning.quality));
    let (size, after) = picked.iter().fold((0, 0), |(s, a), i| (s + i.size, a + i.after));
    let sizes = format!("{} → about {}", format::bytes(size), format::bytes(after));
    let meta = if picked.len() == 1 { video_meta(first) } else { String::new() };
    s.set_own_codecs(ModelRc::new(VecModel::from(codecs.iter().map(|&i| CODECS[i].into()).collect::<Vec<SharedString>>())));
    s.set_own(OwnVideo {
        title: if picked.len() == 1 { super::split_rel(&first.rel).1.into() } else { format!("{} videos", picked.len()).into() },
        detail: if meta.is_empty() { sizes } else { format!("{meta} · {sizes}") }.into(),
        kind: index(common(settings.iter().map(|s| s.tuning.kind)).and_then(|k| VideoKind::ALL.iter().position(|&a| a == k))),
        kind_detected: picked.iter().all(|i| i.own().kind.is_none()),
        codec: index(common(settings.iter().map(|s| s.mode / 2)).and_then(|k| codecs.iter().position(|&a| a == k))),
        speed: index(common(settings.iter().map(|s| s.mode % 2))),
        quality: match quality {
            None => -1,
            Some(Quality::NearLossless) => 0,
            Some(Quality::Smaller) => 1,
            Some(Quality::Fixed(_)) => 2,
        },
        crf: if let Some(Quality::Fixed(q)) = quality { q as i32 } else { 0 },
        lower_fps: index(common(settings.iter().map(|s| usize::from(s.tuning.lower_fps)))),
        high_fps: picked.iter().any(|i| high_fps(i)),
        custom: picked.iter().any(|i| i.own() != OwnSettings::default()),
    });
}

/// Changes the selected videos' own settings. They keep their places in the list.
fn change(f: impl Fn(&mut OwnSettings, VideoSettings)) {
    update(|c| {
        if c.running() {
            return;
        }
        c.start_error.clear();
        let page = c.video();
        let keys: Vec<u64> = selected(c).iter().map(|i| path_key(&i.path)).collect();
        let g = &mut c.groups[Kind::Video.index()];
        let min_saving = g.min_saving;
        for item in g.items.iter_mut().filter(|i| keys.contains(&path_key(&i.path))) {
            let now = item.settings(page);
            if let Some(v) = item.video.as_mut() {
                f(&mut v.own, now);
            }
            plan::apply_video_tradeoff(item, page, min_saving);
        }
    });
}

pub fn connect(s: &ShrinkState) {
    s.on_own_kind_chosen(|k| {
        let kind = VideoKind::ALL.get(k as usize).copied();
        change(|own, _| own.kind = kind);
    });
    s.on_own_codec_chosen(|i| {
        let codec = super::with_ctl(|c| codecs(c).get(i as usize).copied());
        if let Some(codec) = codec {
            change(|own, now| own.mode = Some(codec * 2 + now.mode % 2));
        }
    });
    s.on_own_speed_chosen(|v| change(|own, now| own.mode = Some(now.mode / 2 * 2 + usize::from(v == 1))));
    s.on_own_quality_chosen(|q| {
        change(|own, now| {
            own.quality = Some(match (q, now.tuning.quality) {
                (0, _) => Quality::NearLossless,
                (1, _) => Quality::Smaller,
                (_, fixed @ Quality::Fixed(_)) => fixed,
                _ => Quality::Fixed(MANUAL_START),
            });
        });
    });
    s.on_own_crf_edited(|q| change(|own, _| own.quality = Some(Quality::Fixed(q.clamp(18, 40) as u32))));
    s.on_own_lower_fps_chosen(|v| change(|own, _| own.lower_fps = Some(v == 1)));
    s.on_own_reset(|| change(|own, _| *own = OwnSettings::default()));
}
