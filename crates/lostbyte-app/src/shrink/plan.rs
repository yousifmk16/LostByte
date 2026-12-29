//! The shrink plan: which scanned files each group would shrink and how much that should save.
//! Pure logic, no UI. `collect` walks the tree (cheap, UI thread); `estimate` runs the
//! shrinkers' size estimates (file reads and ffprobe, so it runs on a worker thread). Photo
//! estimates go through the engine's `queue::Registry::plan` (in parallel); videos keep their
//! ffprobe result so a preset change can re-estimate without probing again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lostbyte_core::classify::{Label, Labels, OwnerKind};
use lostbyte_core::deleted::is_gone;
use lostbyte_core::tree::{NodeId, Tree};
use lostbyte_shrink::journal::{Entry, SwapState};
use lostbyte_shrink::queue::{Lossy, Registry};
use lostbyte_shrink::video::encode::{detect_hw, list_encoders};
use lostbyte_shrink::video::presets::{SVT_PRESET, analyze_video, estimate_ratio, fallback_ratio};
use lostbyte_shrink::video::probe::check_structural;
use lostbyte_shrink::video::{Preset, ProbeInfo, Quality, Tuning, VideoCodec, VideoKind, VideoShrinker, auto};

use super::modes::kind_of;
use super::options::{Options, VideoSettings};
use crate::analyze_lists::norm_path;

/// The shrink groups, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Jpeg,
    Png,
    Pdf,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Video, Kind::Jpeg, Kind::Png, Kind::Pdf];

    pub fn index(self) -> usize {
        Kind::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }

    /// Smallest file worth queueing.
    fn min_size(self) -> u64 {
        match self {
            Kind::Video => 10 * MB,
            Kind::Jpeg => 100 * KB,
            Kind::Png => 64 * KB,
            Kind::Pdf => 256 * KB,
        }
    }

    /// Rough processing speed in bytes per second, for the time estimate.
    pub fn throughput(self, video_preset: Preset) -> f64 {
        let mb = MB as f64;
        match self {
            Kind::Video if video_preset == Preset::H264Fast => 55.0 * mb,
            Kind::Video if video_preset == Preset::H264Slow => 28.0 * mb,
            Kind::Video if video_preset == Preset::HevcFast => 42.0 * mb,
            Kind::Video if video_preset == Preset::HevcSlow => 20.0 * mb,
            Kind::Video if video_preset == Preset::Av1Fast => 11.0 * mb,
            Kind::Video => 6.0 * mb,
            Kind::Jpeg => 15.0 * mb,
            Kind::Png => 3.0 * mb,
            Kind::Pdf => 20.0 * mb,
        }
    }
}

/// What decides how long a run takes besides the files.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub preset: Preset,
    /// Expert mode's speed preset (1 slowest ..= 10 fastest), when expert mode is on.
    pub expert_speed: Option<u32>,
    pub gpu_av1: bool,
    /// Processors the CPU limit allows, of `cores`.
    pub processors: f64,
    pub cores: usize,
}

impl Pace {
    /// The same PC with a video's own settings.
    pub fn with(self, s: VideoSettings) -> Pace {
        Pace { preset: video_preset(s.mode), expert_speed: s.expert.map(|e| e.speed), ..self }
    }

    /// How much longer SVT-AV1 takes at speed presets 1..=10 than at 6, measured on 1080p.
    const SVT_TIME: [f64; 10] = [11.0, 6.0, 3.3, 1.8, 1.25, 1.0, 0.9, 0.55, 0.45, 0.4];

    /// Rough seconds for `size` bytes of `kind`.
    pub fn seconds(&self, kind: Kind, size: u64) -> f64 {
        let on_cpu = self.preset == Preset::KeepQuality || (self.preset == Preset::Av1Fast && !self.gpu_av1);
        // Processors the work keeps busy without a limit: SVT-AV1 about 12, a GPU encode about
        // 4 (decoding, audio), other files as many as there are.
        let (full, used) = match kind {
            Kind::Video if on_cpu => {
                let default = if self.preset == Preset::Av1Fast { 8 } else { SVT_PRESET };
                let speed = self.expert_speed.unwrap_or(default).clamp(1, 10) as usize;
                (size as f64 / kind.throughput(Preset::KeepQuality) * Self::SVT_TIME[speed - 1], 12)
            }
            Kind::Video => (size as f64 / kind.throughput(self.preset), 4),
            _ => (size as f64 / kind.throughput(self.preset), self.cores),
        };
        full * (used.min(self.cores) as f64 / self.processors.max(0.01)).max(1.0)
    }
}

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;
/// Videos probed with ffprobe for a real estimate (largest first); the rest use the average.
const MAX_VIDEO_PROBES: usize = 1000;
/// Videos looked into to tell screen recordings apart when nothing else tells their kind.
const MAX_SCREEN_LOOKS: usize = 200;
/// JPEG headers read for an estimate (largest first); the rest use the average ratio.
const MAX_JPEG_ESTIMATES: usize = 200;
const MAX_PNG_ESTIMATES: usize = 100;
/// Files estimated per `Registry::plan` call.
const ESTIMATE_CHUNK: usize = 200;
/// PDF savings are only known after a repack, so every PDF is queued and the run skips the ones
/// that would not shrink by the minimum saving.
const PDF_RATIO: f64 = 0.85;

/// Marks a video that lives inside an installed game or program folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceOrigin {
    Game(String),
    App(String),
}

/// A file found in the tree, before estimating.
#[derive(Debug, Clone)]
pub struct Found {
    pub path: PathBuf,
    /// Path below the scanned root, for display.
    pub rel: String,
    pub size: u64,
    /// Game or app origin for videos found inside program/game folders.
    pub origin: Option<SourceOrigin>,
    /// An earlier shrink made it, and it has not changed since.
    pub done: bool,
}

/// Files per group, straight from the tree.
#[derive(Debug, Default, Clone)]
pub struct Collected {
    pub groups: [Vec<Found>; 4],
    /// Files left out per group because an earlier shrink already made them smaller.
    pub already_done: [usize; 4],
}

impl Collected {
    pub fn total_files(&self) -> usize {
        self.groups.iter().map(Vec::len).sum()
    }

    /// Leaves out files the change log says were already shrunk and have not changed since.
    pub fn drop_already_shrunk(&mut self, shrunk: &HashMap<PathBuf, u64>) {
        if shrunk.is_empty() {
            return;
        }
        for (group, done) in self.groups.iter_mut().zip(self.already_done.iter_mut()) {
            let before = group.len();
            group.retain(|f| shrunk.get(&norm_path(&f.path)) != Some(&f.size));
            *done += before - group.len();
        }
    }

    /// The same for dropped files, which all stay on the list: marks them, so they start unticked.
    pub fn mark_already_shrunk(&mut self, shrunk: &HashMap<PathBuf, u64>) {
        for f in self.groups.iter_mut().flatten() {
            f.done = shrunk.get(&norm_path(&f.path)) == Some(&f.size);
        }
    }
}

/// Size each shrunk file was left at by its latest finished shrink, under the name it has now
/// (as [`norm_path`] writes it: Windows does not tell capitals apart).
pub fn shrunk_sizes(entries: &[Entry]) -> HashMap<PathBuf, u64> {
    let mut out = HashMap::new();
    for e in entries {
        let kept = matches!(
            e.state,
            SwapState::Swapped | SwapState::OriginalRecycled | SwapState::OriginalDeleted | SwapState::Confirmed
        );
        if kept {
            out.insert(norm_path(e.dest()), e.size_after);
        } else if e.state == SwapState::Undone {
            out.remove(&norm_path(e.dest()));
        }
    }
    out
}

/// Heavy video-only metadata, boxed so non-video items (`Jpeg`, `Png`, `Pdf`) pay just 8 bytes.
#[derive(Debug, Clone, Default)]
pub struct VideoItemData {
    /// ffprobe result for videos (lets a preset change re-estimate without probing again).
    pub probe: Option<ProbeInfo>,
    /// Game/app origin for videos living inside installed programs or games.
    pub origin: Option<SourceOrigin>,
    /// Plain-English disclosures (what will be lost, container change, game/app, already compact).
    pub warnings: Vec<String>,
    /// The detected kind of video.
    pub kind: VideoKind,
    pub own: OwnSettings,
}

/// What the user picked for one video; the rest follows the detected kind and the page.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OwnSettings {
    pub kind: Option<VideoKind>,
    pub mode: Option<usize>,
    pub quality: Option<Quality>,
    pub lower_fps: Option<bool>,
}

/// One file in the plan.
#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    pub rel: String,
    pub size: u64,
    /// Estimated size after shrinking.
    pub after: u64,
    pub selected: bool,
    /// Video-only metadata (`None` for Jpeg, Png, Pdf).
    pub video: Option<Box<VideoItemData>>,
    /// `0` = clean, `1` = amber loss/game/app/container warning, `2` = muted compact/low-gain note.
    pub warn_kind: u8,
    /// Tracks manual checkbox toggles so switching presets preserves the user's explicit choice.
    pub user_override: Option<bool>,
    /// See [`Found::done`].
    pub done: bool,
    /// What to say about it when the last run left it as it was.
    pub tried: Option<String>,
    /// A run that is going, was stopped or waits will shrink it: it cannot be asked for again.
    pub queued: bool,
}

impl Item {
    /// `found` with its estimated size, ticked.
    fn new(found: Found, after: u64) -> Item {
        let video = found.origin.map(|o| Box::new(VideoItemData { origin: Some(o), ..Default::default() }));
        Item { path: found.path, rel: found.rel, size: found.size, after, selected: true, video, warn_kind: 0, user_override: None, done: found.done, tried: None, queued: false }
    }

    pub fn saving(&self) -> u64 {
        self.size.saturating_sub(self.after)
    }
    /// The next run takes it.
    pub fn ticked(&self) -> bool {
        self.selected && !self.queued
    }
    /// LostByte ticks it by itself: worth shrinking, nothing is lost, and it belongs to no game or app.
    pub fn suggested(&self) -> bool {
        !self.done && self.tried.is_none() && self.after < self.size && self.origin().is_none() && self.warnings().is_empty()
    }
    pub fn probe(&self) -> Option<&ProbeInfo> {
        self.video.as_ref().and_then(|v| v.probe.as_ref())
    }
    pub fn origin(&self) -> Option<&SourceOrigin> {
        self.video.as_ref().and_then(|v| v.origin.as_ref())
    }
    pub fn warnings(&self) -> &[String] {
        self.video.as_ref().map_or(&[], |v| v.warnings.as_slice())
    }
    pub fn own(&self) -> OwnSettings {
        self.video.as_ref().map(|v| v.own).unwrap_or_default()
    }
    /// The settings this video is encoded with, on a page set to `page`.
    pub fn settings(&self, page: VideoSettings) -> VideoSettings {
        let own = self.own();
        VideoSettings {
            mode: own.mode.unwrap_or(page.mode),
            tuning: Tuning {
                kind: own.kind.or(self.video.as_ref().map(|v| v.kind)).unwrap_or_default(),
                quality: own.quality.unwrap_or(page.tuning.quality),
                lower_fps: own.lower_fps.unwrap_or(page.tuning.lower_fps),
            },
            expert: page.expert,
        }
    }
}

/// One group of the plan.
#[derive(Debug, Clone)]
pub struct Group {
    pub kind: Kind,
    /// Largest saving first.
    pub items: Vec<Item>,
    pub selected: bool,
    /// Why this group cannot run here (no ffmpeg, not Windows...).
    pub unavailable: Option<String>,
    /// Files left out because they would shrink by less than `min_saving`.
    pub already_small: usize,
    pub min_saving: f64,
    /// True when built from explicitly dropped/picked files or folders (keep all files visible).
    pub explicit: bool,
}

impl Group {
    pub fn runnable(&self) -> bool {
        self.selected && self.unavailable.is_none()
    }
    pub fn size(&self) -> u64 {
        self.items.iter().map(|i| i.size).sum()
    }
    pub fn after(&self) -> u64 {
        self.items.iter().map(|i| i.after).sum()
    }
    /// Whether a ticked `item` really goes into the queue.
    pub fn takes(&self, item: &Item) -> bool {
        self.kind == Kind::Video
            || self.explicit
            || matches!(self.kind, Kind::Pdf | Kind::Png)
            || worth_it(item.size, item.after, self.min_saving)
    }
    pub fn selected_items(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| i.ticked())
    }
    fn sort(&mut self) {
        if self.kind == Kind::Video {
            self.items.sort_by_key(|i| (std::cmp::Reverse(i.selected), std::cmp::Reverse(i.saving()), std::cmp::Reverse(i.size)));
        } else {
            self.items.sort_by_key(|i| std::cmp::Reverse(i.saving()));
        }
    }
}

/// Other tools' folders left out of every group. Windows itself is left out by its Deep scan
/// label, and programs, their data and shared tools are left out of the media groups (app
/// assets must stay byte-identical).
const SKIP_DIRS_ANYWHERE: &[&str] = &["node_modules", ".git"];

/// Recording/user folders that should NOT be tagged as game installs even if a game name appears inside.
const USER_VIDEO_DIRS: &[&str] = &[
    "nvidia", "shadowplay", "captures", "clips", "recordings", "videos", "movies", "downloads", "desktop", "onedrive",
];

/// Launcher/game-library folder names whose direct child folder is a game install.
const GAME_LIBRARY_DIRS: &[&str] = &[
    "games", "steamapps", "epic games", "xboxgames", "riot games", "gog games",
    "ubisoft game launcher", "ea games", "origin games", "hydra",
];

fn detect_game_origin_from_path(path: &Path) -> Option<SourceOrigin> {
    let comps: Vec<String> = path
        .parent()?
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps.iter().any(|c| USER_VIDEO_DIRS.iter().any(|u| c.eq_ignore_ascii_case(u))) {
        return None;
    }
    for (idx, c) in comps.iter().enumerate() {
        let lower = c.to_ascii_lowercase();
        if GAME_LIBRARY_DIRS.contains(&lower.as_str()) {
            let game = if lower == "steamapps" {
                comps.get(idx + 2).filter(|s| !s.is_empty()).or_else(|| comps.get(idx + 1))
            } else {
                comps.get(idx + 1)
            };
            let name = game.cloned().unwrap_or_else(|| c.clone());
            return Some(SourceOrigin::Game(name));
        }
    }
    None
}

fn video_origin(tree: &Tree, labels: &Labels, labelled: bool, dir: NodeId, file_path: &Path) -> Option<SourceOrigin> {
    if labelled {
        if let Some((_, owner)) = labels.owner(tree, dir) {
            return match owner.kind {
                OwnerKind::Game => Some(SourceOrigin::Game(owner.name.clone())),
                OwnerKind::Program => Some(SourceOrigin::App(owner.name.clone())),
                OwnerKind::Runtime(_) => None,
            };
        }
        if labels.label(tree, dir) == Label::Program {
            let folder = tree.name(dir);
            return Some(SourceOrigin::App(if folder.is_empty() { "Program".into() } else { folder.as_ref().into() }));
        }
    }
    detect_game_origin_from_path(file_path)
}

/// Walks `tree` and sorts its files into the groups. Cheap: no file is opened.
/// `labels` are the tree's Deep scan labels.
/// Windows and shared runtimes are skipped everywhere; `Label::Program` folders are entered
/// ONLY to surface videos (≥ 10 MB) tagged as Game/App and unchecked by default.
pub fn collect(tree: &Tree, labels: &Labels, opts: &Options) -> Collected {
    let mut out = Collected::default();
    if tree.is_empty() {
        return out;
    }
    let root = tree.root();
    let root_path = PathBuf::from(tree.name(root).as_ref());

    // (node, its path, its path below the root, inside_program)
    let labelled = labels.fits(tree);
    let label = |id: NodeId| if labelled { labels.label(tree, id) } else { Label::Unknown };
    let root_lbl = label(root);
    if matches!(root_lbl, Label::Windows | Label::Runtime) {
        return out;
    }
    const MIN_ANY_SIZE: u64 = 64 * KB;
    let mut stack: Vec<(NodeId, PathBuf, String, bool)> =
        vec![(root, root_path, String::new(), root_lbl == Label::Program)];
    let excluded = opts.exclude_matcher();
    // The scan can be of a folder that is left out, or of one inside it. Over several drives
    // only a name stands there.
    if !tree.virtual_root && excluded.matches(&stack[0].1) {
        return out;
    }
    while let Some((dir, dir_path, dir_rel, in_program)) = stack.pop() {
        for id in tree.children(dir) {
            let node = tree.node(id);
            let name_buf = tree.name(id);
            let name = name_buf.as_ref();
            if node.is_dir {
                let lbl = label(id);
                if matches!(lbl, Label::Windows | Label::Runtime)
                    || skip_dir_anywhere(name)
                {
                    continue;
                }
                let sub_path = dir_path.join(name);
                if !excluded.is_empty() && excluded.matches(&sub_path) {
                    continue;
                }
                stack.push((id, sub_path, join_rel(&dir_rel, name), in_program || lbl == Label::Program));
                continue;
            }
            if node.size < MIN_ANY_SIZE {
                continue;
            }
            let kind = kind_of(Path::new(name)).filter(|&k| (k == Kind::Video || !in_program) && node.size >= k.min_size());
            let Some(kind) = kind else { continue };
            if is_lostbyte_temp_name(name) {
                continue;
            }
            let full_path = dir_path.join(name);
            let origin = if kind == Kind::Video {
                video_origin(tree, labels, labelled, dir, &full_path)
            } else {
                None
            };
            out.groups[kind.index()].push(Found {
                path: full_path,
                rel: join_rel(&dir_rel, name),
                size: node.size,
                origin,
                done: false,
            });
        }
    }
    for g in &mut out.groups {
        g.sort_by_key(|f| std::cmp::Reverse(f.size));
    }
    out
}

fn is_lostbyte_temp_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(".lostbyte-orig-") || lower.ends_with(".lostbyte-tmp")
}

pub(crate) fn skip_dir_anywhere(name: &str) -> bool {
    SKIP_DIRS_ANYWHERE.iter().any(|d| name.eq_ignore_ascii_case(d))
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        // A drive's own name ends with one: "C:\".
        format!("{}\\{name}", parent.trim_end_matches('\\'))
    }
}

/// Shared base directory for a list of dropped files/folders (for clean relative display paths).
pub fn common_base(paths: &[PathBuf]) -> Option<PathBuf> {
    if paths.is_empty() {
        return None;
    }
    if paths.len() == 1 {
        let p = &paths[0];
        return if p.is_dir() {
            Some(p.clone())
        } else {
            p.parent().map(Path::to_path_buf)
        };
    }
    let mut base: Option<Vec<std::path::Component<'_>>> = None;
    for p in paths {
        let dir = if p.is_dir() { p.as_path() } else { p.parent().unwrap_or(p.as_path()) };
        let comps: Vec<_> = dir.components().collect();
        base = match base {
            None => Some(comps),
            Some(cur) => {
                let same = cur.iter().zip(comps.iter()).take_while(|(a, b)| {
                    if cfg!(windows) {
                        a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
                    } else {
                        a == b
                    }
                }).count();
                Some(cur[..same].to_vec())
            }
        };
    }
    let comps = base.filter(|c| !c.is_empty())?;
    let mut out = PathBuf::new();
    for c in comps {
        out.push(c.as_os_str());
    }
    Some(out)
}

fn norm_dedup_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) { s.to_lowercase() } else { s.into_owned() }
}

fn rel_display(path: &Path, base: Option<&Path>) -> String {
    base.and_then(|b| path.strip_prefix(b).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Walks arbitrary dropped/picked files and folders and sorts all shrinkable files into groups.
/// Explicitly dropped files and folders keep every supported file with `size > 0` (no `min_size` cutoff).
pub fn collect_paths(paths: &[PathBuf], opts: &Options) -> Collected {
    let mut out = Collected::default();
    if paths.is_empty() {
        return out;
    }
    let excluded = opts.exclude_matcher();
    let base = common_base(paths);
    let mut seen = std::collections::HashSet::new();

    let mut push_file = |path: PathBuf, size: u64| {
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        if name.is_empty() || is_lostbyte_temp_name(&name) || size == 0 {
            return;
        }
        let Some(kind) = kind_of(&path) else {
            return;
        };
        if lostbyte_shrink::is_protected_path(&path) {
            return;
        }
        if !excluded.is_empty() && excluded.matches(&path) {
            return;
        }
        let key = norm_dedup_key(&path);
        if seen.insert(key) {
            let rel = rel_display(&path, base.as_deref());
            let origin = (kind == Kind::Video).then(|| detect_game_origin_from_path(&path)).flatten();
            out.groups[kind.index()].push(Found { path, rel, size, origin, done: false });
        }
    };

    let mut stack: Vec<PathBuf> = Vec::new();
    for p in paths {
        if lostbyte_shrink::is_protected_path(p) {
            continue;
        }
        // Use `metadata` on top-level dropped paths so dropped folder junctions/symlinks resolve.
        let Ok(meta) = std::fs::metadata(p) else {
            continue;
        };
        if meta.is_dir() {
            if !excluded.is_empty() && excluded.matches(p) {
                continue;
            }
            stack.push(p.clone());
        } else if meta.is_file() {
            if std::fs::symlink_metadata(p).is_ok_and(|sm| lostbyte_shrink::is_unsafe_to_read(&sm)) {
                continue;
            }
            push_file(p.clone(), meta.len());
        }
    }

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if lostbyte_shrink::is_protected_path(&p) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if lostbyte_shrink::is_unsafe_to_read(&meta) {
                continue;
            }
            if meta.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if skip_dir_anywhere(&name) {
                    continue;
                }
                if !excluded.is_empty() && excluded.matches(&p) {
                    continue;
                }
                stack.push(p);
            } else if meta.is_file() {
                push_file(p, meta.len());
            }
        }
    }

    for g in &mut out.groups {
        g.sort_by_key(|f| std::cmp::Reverse(f.size));
    }
    out
}

/// What the machine can run, found once per plan.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    /// `None` when video shrinking works; otherwise the reason it does not.
    pub video_unavailable: Option<String>,
    /// A working hardware H.264 encoder (NVENC / Quick Sync / AMF).
    pub hw_video: bool,
    /// A working hardware H.265 (HEVC) encoder (NVENC / Quick Sync / AMF).
    pub hw_hevc: bool,
    /// A working hardware AV1 encoder (optional — AV1 Fast falls back to SVT-AV1 CPU).
    pub hw_av1: bool,
}

impl Capabilities {
    pub fn detect() -> Capabilities {
        let video = VideoShrinker::default();
        let Some(tools) = video.tools() else {
            return Capabilities {
                video_unavailable: Some("Needs FFmpeg: put ffmpeg.exe and ffprobe.exe next to LostByte".to_string()),
                ..Capabilities::default()
            };
        };

        let key = caps_cache_key(&tools.ffmpeg);
        if let Some(ref k) = key
            && let Some(cached) = load_caps_cache(k)
        {
            return cached;
        }

        let enc = list_encoders(&tools.ffmpeg);
        let missing: Vec<&str> = ["libsvtav1", "libopus"]
            .into_iter()
            .filter(|e| !enc.iter().any(|x| x == e))
            .collect();
        let video_unavailable = (!missing.is_empty())
            .then(|| format!("This FFmpeg build lacks {}", missing.join(" and ")));
        let mut caps = Capabilities { video_unavailable, ..Capabilities::default() };
        if caps.video_unavailable.is_none() {
            let works = |codec| detect_hw(&tools.ffmpeg, &enc, codec).is_some();
            std::thread::scope(|s| {
                let h264 = s.spawn(|| works(VideoCodec::H264));
                let hevc = s.spawn(|| works(VideoCodec::Hevc));
                caps.hw_av1 = works(VideoCodec::Av1);
                caps.hw_video = h264.join().unwrap_or(false);
                caps.hw_hevc = hevc.join().unwrap_or(false);
            });
        }
        if let Some(ref k) = key {
            save_caps_cache(k, &caps);
        }
        caps
    }
}

fn caps_cache_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
    }?;
    Some(base.join("LostByte").join("caps.txt"))
}

fn caps_cache_key(ffmpeg: &Path) -> Option<String> {
    let meta = std::fs::metadata(ffmpeg).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some(format!(
        "{}|{}|{}|{}",
        ffmpeg.display(),
        meta.len(),
        mtime,
        env!("CARGO_PKG_VERSION")
    ))
}

fn encode_caps(key: &str, caps: &Capabilities) -> String {
    let unavail = caps.video_unavailable.as_deref().unwrap_or("");
    format!(
        "v1\nkey={key}\nhw_video={}\nhw_hevc={}\nhw_av1={}\nunavail={unavail}\n",
        u8::from(caps.hw_video),
        u8::from(caps.hw_hevc),
        u8::from(caps.hw_av1)
    )
}

fn decode_caps(text: &str, expected_key: &str) -> Option<Capabilities> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "v1" {
        return None;
    }
    let mut key = None;
    let mut caps = Capabilities::default();
    for line in lines {
        let (k, v) = line.split_once('=')?;
        match k.trim() {
            "key" => key = Some(v),
            "hw_video" => caps.hw_video = v.trim() == "1",
            "hw_hevc" => caps.hw_hevc = v.trim() == "1",
            "hw_av1" => caps.hw_av1 = v.trim() == "1",
            "unavail" => caps.video_unavailable = (!v.is_empty()).then(|| v.to_string()),
            _ => {}
        }
    }
    (key == Some(expected_key)).then_some(caps)
}

fn load_caps_cache(expected_key: &str) -> Option<Capabilities> {
    let path = caps_cache_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    decode_caps(&text, expected_key)
}

fn save_caps_cache(key: &str, caps: &Capabilities) {
    let Some(path) = caps_cache_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("txt.tmp");
    if std::fs::write(&tmp, encode_caps(key, caps)).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Whether video mode index `0..=5` can run on this machine.
pub fn video_mode_available(mode: usize, caps: &Capabilities) -> bool {
    if caps.video_unavailable.is_some() {
        return false;
    }
    match mode {
        0 | 1 => true, // AV1 Fast (GPU or SVT-AV1 CPU fallback) / AV1 Slow (SVT-AV1)
        2 | 3 => caps.hw_hevc,
        4 | 5 => caps.hw_video,
        _ => false,
    }
}

/// The video preset for a 6-mode index:
/// `0` AV1 Fast, `1` AV1 Slow, `2` H.265 Fast, `3` H.265 Slow, `4` H.264 Fast, `5` H.264 Slow.
pub fn video_preset(mode: usize) -> Preset {
    match mode {
        0 => Preset::Av1Fast,
        2 => Preset::HevcFast,
        3 => Preset::HevcSlow,
        4 => Preset::H264Fast,
        5 => Preset::H264Slow,
        _ => Preset::KeepQuality,
    }
}

/// Estimated size of a video after shrinking with `s`.
/// Always reports the real estimated space gain for videos with lossy-feature warnings (HDR,
/// Dolby Vision, incompatible subtitles, legacy containers), clamping to `size` only when
/// already compact/modern or structurally invalid.
pub fn video_after(size: u64, probe: Option<&ProbeInfo>, s: VideoSettings) -> u64 {
    let preset = video_preset(s.mode);
    let ratio = match probe {
        Some(info)
            if check_structural(info).is_err()
                || analyze_video(Path::new("x.mp4"), probe, preset).already_compact =>
        {
            1.0
        }
        Some(info) => estimate_ratio(info, preset, s.expert, s.tuning),
        None => fallback_ratio("", preset, s.tuning.quality),
    };
    scaled(size, ratio)
}

/// Computes `after`, plain-English loss/game/app/container disclosures, `warn_kind`, and default
/// checkbox state (preserving `item.user_override` when set).
pub fn apply_video_tradeoff(item: &mut Item, page: VideoSettings, min_saving: f64) {
    let settings = item.settings(page);
    let mut warnings = Vec::new();
    let mut warn_kind: u8 = 0;
    match item.origin() {
        Some(SourceOrigin::Game(name)) => {
            warnings.push(format!("Game ({name}) — encoding may break cutscenes"));
            warn_kind = 1;
        }
        Some(SourceOrigin::App(name)) => {
            warnings.push(format!("App ({name}) — encoding may break it"));
            warn_kind = 1;
        }
        None => {}
    }
    let tradeoff = analyze_video(&item.path, item.probe(), video_preset(settings.mode));
    item.after = if tradeoff.already_compact { item.size } else { video_after(item.size, item.probe(), settings) };

    for loss in &tradeoff.losses {
        let is_compact_note = loss.starts_with("Already ");
        warn_kind = if is_compact_note && warn_kind == 0 { 2 } else if !is_compact_note { 1 } else { warn_kind };
        warnings.push(loss.clone());
    }
    if !worth_it(item.size, item.after, min_saving) && !tradeoff.already_compact {
        warnings.push("Small gain (under min threshold)".into());
        if warn_kind == 0 {
            warn_kind = 2;
        }
    }
    let has_warnings = !warnings.is_empty();
    let has_origin = item.origin().is_some();
    if item.video.is_some() || has_warnings {
        item.video.get_or_insert_default().warnings = warnings;
    }
    item.warn_kind = warn_kind;
    item.selected = item
        .user_override
        .unwrap_or(!item.done && !has_origin && !has_warnings && worth_it(item.size, item.after, min_saving));
}

/// Instant ratio for JPEG presets (0 Balanced, 1 Gentle, 2 Smaller, 3 Lossless).
pub fn jpeg_preset_ratio(preset: usize) -> f64 {
    match preset {
        1 => 0.85,
        2 => 0.60,
        3 => 0.93,
        _ => 0.72,
    }
}

/// Instant ratio for PNG presets (0 Balanced, 1 Fast, 2 Smallest).
pub fn png_preset_ratio(preset: usize) -> f64 {
    match preset {
        1 => 0.83,
        2 => 0.74,
        _ => 0.78,
    }
}

/// Updates a photo group's estimated sizes in place for a preset's `ratio`, without re-walking
/// the tree or reloading.
pub fn reestimate_photos(group: &mut Group, ratio: f64) {
    for item in &mut group.items {
        item.after = scaled(item.size, ratio);
    }
    group.sort();
}

/// Applies a new minimum-saving threshold in place without working out the plan again.
pub fn reapply_min_saving(
    groups: &mut [Group],
    min_saving: f64,
    video: VideoSettings,
) {
    for g in groups {
        g.min_saving = min_saving;
        if g.kind == Kind::Video {
            for item in &mut g.items {
                apply_video_tradeoff(item, video, min_saving);
            }
            g.sort();
        }
    }
}

fn scaled(size: u64, ratio: f64) -> u64 {
    (size as f64 * ratio.clamp(0.0, 1.0)).round() as u64
}

/// Instant zero-I/O estimate using fallback ratios so the pop-up opens immediately.
/// No `ffprobe` spawns and no image header reads happen here.
pub fn estimate_fast(
    collected: &Collected,
    caps: &Capabilities,
    opts: &Options,
    video: VideoSettings,
    explicit: bool,
) -> Vec<Group> {
    let min = opts.min_saving();
    let done = collected.already_done;
    let finish = |kind, items, unavailable, done| finish_group(kind, items, unavailable, min, done, explicit);

    let video_items = collected.groups[0]
        .iter()
        .map(|f| {
            let mut item = Item::new(f.clone(), f.size);
            item.video.get_or_insert_default().kind = auto::kind_of(&f.path, None);
            apply_video_tradeoff(&mut item, video, min);
            item
        })
        .collect();
    let items = |kind: Kind, ratio: f64| -> Vec<Item> {
        collected.groups[kind.index()].iter().map(|f| Item::new(f.clone(), scaled(f.size, ratio))).collect()
    };

    vec![
        finish(Kind::Video, video_items, caps.video_unavailable.clone(), done[0]),
        finish(Kind::Jpeg, items(Kind::Jpeg, jpeg_preset_ratio(opts.jpeg)), None, done[1]),
        finish(Kind::Png, items(Kind::Png, png_preset_ratio(opts.png)), None, done[2]),
        finish(Kind::Pdf, items(Kind::Pdf, PDF_RATIO), None, done[3]),
    ]
}

/// Runs the size estimates for every collected file; videos are probed in parallel when
/// ffprobe is there. `explicit`: dropped or picked files, which all stay visible in their
/// group (no pruning by `min_saving` or `already_small`).
pub fn estimate(
    collected: Collected,
    caps: &Capabilities,
    opts: &Options,
    video: VideoSettings,
    explicit: bool,
) -> Vec<Group> {
    let run = || estimate_here(collected, caps, opts, video, explicit);
    match estimate_pool() {
        Some(pool) => pool.install(run),
        None => run(),
    }
}

fn estimate_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = (std::thread::available_parallelism().map_or(4, |n| n.get()) / 4).max(2);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("lostbyte-estimate-{i}"))
            .start_handler(|_| background_priority())
            .build()
            .ok()
    })
    .as_ref()
}

fn background_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        // SAFETY: GetCurrentThread returns a pseudo-handle that is always valid for the caller.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }
}

fn estimate_here(
    collected: Collected,
    caps: &Capabilities,
    opts: &Options,
    page: VideoSettings,
    explicit: bool,
) -> Vec<Group> {
    let min = opts.min_saving();
    let done = collected.already_done;
    let [videos, jpegs, pngs, pdfs] = collected.groups;

    // Videos: probe the largest in parallel, use the average ratio for the rest.
    let video = VideoShrinker::default();
    let probe_ok = caps.video_unavailable.is_none();
    let probe_count = videos.len().min(MAX_VIDEO_PROBES);
    let probed: Vec<Option<(ProbeInfo, VideoKind)>> = if probe_ok && probe_count > 0 {
        use rayon::prelude::*;
        videos[..probe_count]
            .par_iter()
            .enumerate()
            .map(|(i, f)| {
                let safe = std::fs::symlink_metadata(&f.path)
                    .is_ok_and(|m| m.is_file() && !lostbyte_shrink::is_unsafe_to_read(&m))
                    && !lostbyte_shrink::is_protected_path(&f.path);
                let info = safe.then(|| video.probe(&f.path).ok()).flatten()?;
                let mut kind = auto::kind_of(&f.path, Some(&info));
                if kind == VideoKind::Other && i < MAX_SCREEN_LOOKS && video.tools().is_some_and(|t| auto::looks_like_screen(t, &f.path, &info)) {
                    kind = VideoKind::Screen;
                }
                Some((info, kind))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut items = Vec::with_capacity(videos.len());
    for (i, f) in videos.into_iter().enumerate() {
        let (probe, kind) = match probed.get(i).cloned().flatten() {
            Some((info, kind)) => (Some(info), kind),
            None => (None, auto::kind_of(&f.path, None)),
        };
        let after = f.size;
        let mut item = Item::new(f, after);
        let video = item.video.get_or_insert_default();
        (video.probe, video.kind) = (probe, kind);
        apply_video_tradeoff(&mut item, page, min);
        items.push(item);
    }
    let finish = |kind, items, unavailable, done| finish_group(kind, items, unavailable, min, done, explicit);
    let video_group = finish(Kind::Video, items, caps.video_unavailable.clone(), done[0]);

    // Photos: the engine's registry (PNG and JPEG only, so a file is never sent elsewhere).
    let mut photos = Registry::empty();
    photos.add(Arc::new(opts.png_shrinker()), Lossy::Never);
    photos.add(
        Arc::new(opts.jpeg_shrinker()),
        Lossy::WhenRatioBelow(0.9),
    );
    let registry_ratios = |files: &[Found]| -> Vec<f64> {
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        let planned = photos.plan(&paths);
        let by_path: HashMap<&Path, f64> = planned
            .iter()
            .map(|p| (p.path.as_path(), p.estimated_ratio))
            .collect();
        // A file the registry left out (gone, empty, unreadable) is not worth queueing.
        files
            .iter()
            .map(|f| by_path.get(f.path.as_path()).copied().unwrap_or(1.0))
            .collect()
    };
    let jpeg_items = estimate_sampled(jpegs, MAX_JPEG_ESTIMATES, &registry_ratios);
    let png_items = estimate_sampled(pngs, MAX_PNG_ESTIMATES, &registry_ratios);
    let pdf_items = estimate_sampled(pdfs, usize::MAX, &|files: &[Found]| vec![PDF_RATIO; files.len()]);
    vec![
        video_group,
        finish(Kind::Jpeg, jpeg_items, None, done[1]),
        finish(Kind::Png, png_items, None, done[2]),
        finish(Kind::Pdf, pdf_items, None, done[3]),
    ]
}

/// Estimates the first `max` files exactly (`ratios` gets them in chunks and returns one ratio
/// per file) and the rest with their size-weighted average ratio.
fn estimate_sampled(
    files: Vec<Found>,
    max: usize,
    ratios: &dyn Fn(&[Found]) -> Vec<f64>,
) -> Vec<Item> {
    let exact = files.len().min(max);
    let mut found: Vec<f64> = Vec::with_capacity(exact);
    for chunk in files[..exact].chunks(ESTIMATE_CHUNK) {
        while lostbyte_core::scan::is_running() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut r = ratios(chunk);
        r.resize(chunk.len(), 1.0);
        found.extend(r);
    }
    let (mut sum_size, mut sum_after) = (0u64, 0u64);
    let mut items = Vec::with_capacity(files.len());
    for (i, f) in files.into_iter().enumerate() {
        let after = if let Some(&r) = found.get(i) {
            let a = scaled(f.size, r);
            sum_size += f.size;
            sum_after += a;
            a
        } else {
            let avg = if sum_size > 0 {
                sum_after as f64 / sum_size as f64
            } else {
                1.0
            };
            scaled(f.size, avg)
        };
        items.push(Item::new(f, after));
    }
    items
}

/// Turns estimated items into a group, sorted. From a scan, photos that would save under
/// `min_saving` are dropped; every video stays visible so the user sees its warnings and
/// chooses. `explicit` (dropped or picked) items all stay: warned, game and compact ones
/// start unticked.
fn finish_group(kind: Kind, mut items: Vec<Item>, unavailable: Option<String>, min_saving: f64, done: usize, explicit: bool) -> Group {
    let before = items.len();
    if explicit {
        for item in &mut items {
            item.selected = !item.done && match kind {
                Kind::Video => item.origin().is_none() && item.warnings().is_empty() && item.after < item.size,
                Kind::Pdf => true,
                Kind::Jpeg | Kind::Png => item.after < item.size,
            };
        }
    } else {
        items.retain(|i| match kind {
            Kind::Video | Kind::Pdf => true,
            Kind::Png => i.after < i.size,
            Kind::Jpeg => worth_it(i.size, i.after, min_saving),
        });
    }
    items.shrink_to_fit();
    let mut g = Group {
        kind,
        already_small: if explicit { 0 } else { before - items.len() + done },
        items,
        selected: true,
        unavailable,
        min_saving,
        explicit,
    };
    g.sort();
    g
}

fn worth_it(size: u64, after: u64, min_saving: f64) -> bool {
    size > 0 && after < size && (min_saving <= 0.0 || ((size - after) as f64) >= size as f64 * min_saving)
}

/// Re-estimates the video group for other page settings (no ffprobe: uses stored probes).
pub fn reestimate_videos(group: &mut Group, page: VideoSettings) {
    let min_saving = group.min_saving;
    for item in &mut group.items {
        apply_video_tradeoff(item, page, min_saving);
    }
    group.sort();
}

/// One file to process, in queue order.
#[derive(Debug, Clone)]
pub struct Job {
    pub kind: Kind,
    pub path: PathBuf,
    pub rel: String,
    pub size: u64,
    pub after: u64,
    /// Encode, Compress or both, picked in a right-click menu; `None`: the page's options.
    pub mode: Option<super::modes::Mode>,
    /// How a video is encoded.
    pub video: Option<VideoSettings>,
}

impl Job {
    pub fn preset(&self) -> Preset {
        self.video.map_or(Preset::KeepQuality, |v| video_preset(v.mode))
    }
}

/// The selected files of all runnable groups, biggest saving first.
pub fn queue(groups: &[Group], page: VideoSettings) -> Vec<Job> {
    let mut jobs: Vec<Job> = groups
        .iter()
        .filter(|g| g.runnable())
        .flat_map(|g| {
            g.selected_items()
                .filter(|i| g.takes(i))
                .map(move |i| Job {
                    kind: g.kind,
                    path: i.path.clone(),
                    rel: i.rel.clone(),
                    size: i.size,
                    after: i.after,
                    mode: None,
                    video: (g.kind == Kind::Video).then(|| i.settings(page)),
                })
        })
        .collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.size.saturating_sub(j.after)));
    jobs
}

/// Removes a finished file from the plan.
pub fn remove_path(groups: &mut [Group], path: &Path) {
    for g in groups {
        g.items.retain(|i| i.path != path);
    }
}

/// A run left `path` as it was: it is no longer ticked or suggested, but can be ticked again.
pub fn mark_tried(groups: &mut [Group], path: &Path, note: String) {
    for i in groups.iter_mut().flat_map(|g| &mut g.items).filter(|i| i.path == path) {
        i.selected = false;
        i.user_override = Some(false);
        i.tried = Some(note.clone());
    }
}

/// Marks the files of `queued` (paths as [`norm_path`] writes them), and only those. Their ticks
/// stay as they are, for when a file leaves the queue without being shrunk.
pub fn mark_queued(groups: &mut [Group], queued: &std::collections::HashSet<PathBuf>) {
    for i in groups.iter_mut().flat_map(|g| &mut g.items) {
        i.queued = !queued.is_empty() && queued.contains(&norm_path(&i.path));
    }
}

/// The file at `path` no longer waits.
pub fn release(groups: &mut [Group], path: &Path) {
    groups.iter_mut().flat_map(|g| &mut g.items).filter(|i| i.path == path).for_each(|i| i.queued = false);
}

/// Removes what is no longer on disk at `deleted` or inside those folders.
pub fn remove_deleted(groups: &mut [Group], deleted: &[PathBuf]) {
    let deleted: HashSet<&Path> = deleted.iter().map(PathBuf::as_path).collect();
    for g in groups {
        g.items.retain(|i| !(i.path.ancestors().any(|p| deleted.contains(p)) && is_gone(&i.path)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::classify;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};

    #[test]
    fn many_deletes_leave_a_very_long_list_quickly() {
        let there = tempfile::tempdir().unwrap();
        std::fs::write(there.path().join("kept.avi"), b"x").unwrap();
        let path = |i: usize| there.path().join(format!("d{}", i / 100)).join(format!("f{i}.avi"));
        let item = |path: PathBuf| Item::new(Found { path, rel: String::new(), size: 1, origin: None, done: false }, 0);
        let items = (0..100_000).map(|i| item(path(i))).chain([item(there.path().join("kept.avi"))]).collect();
        let mut groups = [Group { kind: Kind::Video, items, selected: true, unavailable: None, already_small: 0, min_saving: 0.0, explicit: false }];
        let mut deleted: Vec<PathBuf> = (0..2000).map(path).collect();
        deleted.push(there.path().join("kept.avi"));
        let t = std::time::Instant::now();
        remove_deleted(&mut groups, &deleted);
        assert_eq!(groups[0].items.len(), 98_001);
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
    }

    fn entry(name: &str, parent: NodeId, size: u64, is_dir: bool, modified: i64) -> RawEntry {
        RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden: false,
            modified,
        }
    }

    const NOW: i64 = 1_800_000_000;
    const OLD: i64 = NOW - 365 * 24 * 3600;

    fn page() -> VideoSettings {
        Options::default().video(false)
    }

    fn sample_labels() -> Labels {
        let ctx = classify::Context {
            places: classify::Places::default(),
            installed: vec![classify::Installed {
                name: "App data".into(),
                publisher: String::new(),
                location: PathBuf::from("/data/AppData"),
                uninstall: None,
                game: false,
                source: "test",
            }],
        };
        classify::label_tree(&sample_tree(), &ctx)
    }

    fn sample_tree() -> Tree {
        let e = vec![
            entry("/data", NO_PARENT, 0, true, 0),                  // 0
            entry("Videos", 0, 0, true, 0),                         // 1
            entry("big.mp4", 1, 500 * MB, false, OLD),              // 2
            entry("tiny.mp4", 1, MB, false, OLD),                   // 3
            entry("Photos", 0, 0, true, 0),                         // 4
            entry("a.JPG", 4, 4 * MB, false, OLD),                  // 5
            entry("b.png", 4, 2 * MB, false, OLD),                  // 6
            entry("Docs", 0, 0, true, 0),                           // 7
            entry("old.log", 7, MB, false, OLD),                    // 8
            entry("new.log", 7, MB, false, NOW - 3600),             // 9
            entry("old.zip", 7, 9 * MB, false, OLD),                // 10
            entry("AppData", 0, 0, true, 0),                        // 11
            entry("asset.png", 11, 3 * MB, false, OLD),             // 12
            entry("cache.log", 11, 3 * MB, false, OLD),             // 13
            entry("$Recycle.Bin", 0, 0, true, 0),                   // 14
            entry("gone.mp4", 14, 900 * MB, false, OLD),            // 15
            entry(".a.JPG.lostbyte-orig-7", 4, 5 * MB, false, OLD), // 16
            entry("report.pdf", 7, 2 * MB, false, NOW - 3600),       // 17
            entry("small.pdf", 7, 10 * KB, false, OLD),            // 18
        ];
        Tree::build(e, 0)
    }

    #[test]
    fn time_estimates_follow_the_cpu_limit_and_expert_speed() {
        let pace = Pace { preset: Preset::KeepQuality, expert_speed: None, gpu_av1: true, processors: 24.0, cores: 24 };
        let size = 45 * MB;
        let secs = |p: Pace| p.seconds(Kind::Video, size);
        let full = secs(pace);
        assert!((full - 13.5).abs() < 1e-9, "{full}");
        assert_eq!(secs(Pace { processors: 12.0, ..pace }), full, "half of 24 is all SVT-AV1 uses");
        // 5% and preset 1: "under a minute" was shown for what takes the best part of an hour.
        let slow = secs(Pace { processors: 1.2, expert_speed: Some(1), ..pace });
        assert!(slow > 600.0, "{slow}");
        // AV1 Fast without a GPU encoder runs on the processor.
        let fast = Pace { preset: Preset::Av1Fast, ..pace };
        assert!(secs(Pace { gpu_av1: false, processors: 1.2, ..fast }) > 2.0 * secs(Pace { processors: 1.2, ..fast }));
        // A PC with few processors is not slowed down by a limit it does not have.
        assert_eq!(secs(Pace { processors: 4.0, cores: 4, ..pace }), full);
    }

    #[test]
    fn pdfs_are_queued_whatever_the_estimate() {
        let mut c = Collected::default();
        c.groups[Kind::Pdf.index()].push(Found { path: "/d/a.pdf".into(), rel: "a.pdf".into(), size: MB, origin: None, done: false });
        let o = Options { min_saving: 3, ..Options::default() };
        let groups = estimate(c, &Capabilities::default(), &o, page(), false);
        assert_eq!(groups[Kind::Pdf.index()].items.len(), 1);
        assert_eq!(queue(&groups, page()).len(), 1, "the run decides with the real size");
    }

    #[test]
    fn collect_sorts_files_into_groups() {
        let c = collect(&sample_tree(), &sample_labels(), &Options::default());
        let names = |k: Kind| {
            c.groups[k.index()]
                .iter()
                .map(|f| f.rel.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(Kind::Video), ["Videos\\big.mp4"]);
        assert_eq!(names(Kind::Jpeg), ["Photos\\a.JPG"]);
        assert_eq!(names(Kind::Png), ["Photos\\b.png"]);
        assert_eq!(names(Kind::Pdf), ["Docs\\report.pdf"], "any age, not tiny ones");
        assert_eq!(c.total_files(), 4, "logs and archives are left alone");
        let big = &c.groups[Kind::Video.index()][0];
        assert_eq!(big.path, Path::new("/data").join("Videos").join("big.mp4"));
    }

    #[test]
    fn queue_orders_by_saving_and_respects_selection() {
        let item = |name: &str, size: u64, after: u64| Item {
            path: PathBuf::from(name),
            rel: name.into(),
            size,
            after,
            selected: true,
            video: None,
            warn_kind: 0,
            user_override: None,
            done: false,
            tried: None,
            queued: false,
        };
        let mut groups = vec![
            finish_group(
                Kind::Jpeg,
                vec![item("p1", 100, 80), item("p2", 1000, 990)],
                None,
                0.10,
                0,
                false,
            ),
            finish_group(
                Kind::Video,
                vec![item("v1", 1000, 400), item("v2", 300, 100)],
                None,
                0.10,
                0,
                false,
            ),
            finish_group(
                Kind::Pdf,
                vec![item("d1", 5000, 1000)],
                Some("not here".into()),
                0.10,
                0,
                false,
            ),
        ];
        assert_eq!(groups[0].already_small, 1, "p2 saves 1%");
        let order: Vec<_> = queue(&groups, page()).into_iter().map(|j| j.rel).collect();
        assert_eq!(order, ["v1", "v2", "p1"]);
        groups[1].items[0].selected = false;
        groups[0].selected = false;
        let order: Vec<_> = queue(&groups, page()).into_iter().map(|j| j.rel).collect();
        assert_eq!(order, ["v2"]);
        remove_path(&mut groups, Path::new("v2"));
        assert!(queue(&groups, page()).is_empty());
    }

    #[test]
    fn estimate_without_tools_uses_fallbacks() {
        let dir = std::env::temp_dir().join(format!("lostbyte-plan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, vec![0u8; 100 * KB as usize]).unwrap();
        let mut c = Collected::default();
        c.groups[Kind::Png.index()].push(Found {
            path: png,
            rel: "x.png".into(),
            size: 100 * KB,
            origin: None,
            done: false,
        });
        c.groups[Kind::Video.index()].push(Found {
            path: dir.join("v.mp4"),
            rel: "v.mp4".into(),
            size: 100 * MB,
            origin: None,
            done: false,
        });
        let caps = Capabilities {
            video_unavailable: Some("no ffmpeg".into()),
            ..Default::default()
        };
        let groups = estimate(c, &caps, &Options::default(), page(), false);
        assert_eq!(groups.len(), Kind::ALL.len());
        assert_eq!(groups[0].items.len(), 1);
        assert!(groups[0].items[0].after < 100 * MB);
        assert!(!groups[0].runnable());
        assert_eq!(groups[2].items[0].after, 80 * KB);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_change_what_is_collected() {
        let o = Options { exclude: vec![PathBuf::from("/data").join("Photos")], ..Options::default() };
        let c = collect(&sample_tree(), &sample_labels(), &o);
        assert!(c.groups[Kind::Jpeg.index()].is_empty() && c.groups[Kind::Png.index()].is_empty());
        assert_eq!(c.groups[Kind::Video.index()].len(), 1);
    }

    /// The files right in the folder that was scanned count too, not only those in its folders.
    #[test]
    fn a_scan_of_a_folder_that_is_left_out_offers_nothing() {
        let tree = Tree::build(vec![entry("/data/Photos", NO_PARENT, 0, true, 0), entry("a.jpg", 0, 4 * MB, false, OLD)], 0);
        let offered = |left_out: &[&str]| {
            let exclude = left_out.iter().map(PathBuf::from).collect();
            collect(&tree, &Labels::default(), &Options { exclude, ..Options::default() }).total_files()
        };
        assert_eq!(offered(&[]), 1);
        assert_eq!(offered(&["/data/Photos"]), 0);
        assert_eq!(offered(&["/data"]), 0);
        assert_eq!(offered(&["/data/Photos/Old", "/data/Photo"]), 1);
    }

    #[test]
    fn min_saving_option_filters_the_plan() {
        let item = |name: &str, size: u64, after: u64| Item {
            path: PathBuf::from(name),
            rel: name.into(),
            size,
            after,
            selected: true,
            video: None,
            warn_kind: 0,
            user_override: None,
            done: false,
            tried: None,
            queued: false,
        };
        let g = finish_group(Kind::Jpeg, vec![item("a", 100, 92), item("b", 100, 70)], None, 0.05, 0, false);
        assert_eq!((g.items.len(), g.already_small), (2, 0));
        let g = finish_group(Kind::Jpeg, vec![item("a", 100, 92), item("b", 100, 70)], None, 0.30, 0, false);
        assert_eq!((g.items.len(), g.already_small), (1, 1));
        assert_eq!(queue(&[g], page()).len(), 1);
        // Lossless PNG keeps any strictly smaller saving even below min_saving.
        let png = finish_group(Kind::Png, vec![item("a", 100, 98), item("b", 100, 100)], None, 0.30, 0, false);
        assert_eq!((png.items.len(), png.already_small), (1, 1));
        assert_eq!(queue(&[png], page()).len(), 1);
        // `Any` (0.0) keeps any strictly smaller lossy saving.
        let any = finish_group(Kind::Jpeg, vec![item("a", 100, 98), item("b", 100, 100)], None, 0.0, 0, false);
        assert_eq!((any.items.len(), any.already_small), (1, 1));
        assert_eq!(queue(&[any], page()).len(), 1);
    }

    fn logged(id: u64, path: &str, after: u64, state: SwapState) -> Entry {
        let original = PathBuf::from(path);
        Entry {
            id,
            time: 0,
            shrinker: "png".into(),
            candidate: original.with_extension("tmp"),
            backup: original.with_extension("bak"),
            target: None,
            original,
            size_before: after * 3,
            size_after: after,
            lossy: false,
            state,
        }
    }

    #[test]
    fn shrunk_files_are_not_planned_again() {
        let b = Path::new("/data").join("Photos").join("b.png");
        let a = Path::new("/data").join("Photos").join("a.JPG");
        let b_size = 2 * MB;
        let shrunk = shrunk_sizes(&[
            logged(1, b.to_str().unwrap(), b_size, SwapState::OriginalRecycled),
            logged(2, a.to_str().unwrap(), 4 * MB, SwapState::Confirmed),
            logged(3, a.to_str().unwrap(), 4 * MB, SwapState::Undone),
        ]);
        assert_eq!(shrunk.len(), 1, "an undone change is planned again");
        let mut c = collect(&sample_tree(), &sample_labels(), &Options::default());
        c.drop_already_shrunk(&shrunk);
        assert!(c.groups[Kind::Png.index()].is_empty());
        assert_eq!(c.already_done[Kind::Png.index()], 1);
        assert_eq!(c.groups[Kind::Jpeg.index()].len(), 1);

        // One that changed its extension is known by its new name.
        let mut converted = logged(1, "/data/film.avi", 7, SwapState::Swapped);
        converted.target = Some("/data/film.mp4".into());
        assert_eq!(shrunk_sizes(&[converted.clone()]).into_iter().collect::<Vec<_>>(), [(PathBuf::from("/data/film.mp4"), 7)]);
        converted.state = SwapState::Undone;
        assert!(shrunk_sizes(&[converted]).is_empty());

        #[cfg(windows)]
        {
            let capitals = shrunk_sizes(&[logged(1, &b.to_str().unwrap().to_uppercase(), b_size, SwapState::Swapped)]);
            let mut c = collect(&sample_tree(), &sample_labels(), &Options::default());
            c.mark_already_shrunk(&capitals);
            assert!(c.groups[Kind::Png.index()][0].done, "the same file in capitals");
        }

        let changed = shrunk_sizes(&[logged(1, b.to_str().unwrap(), b_size - 1, SwapState::Swapped)]);
        let mut c = collect(&sample_tree(), &sample_labels(), &Options::default());
        c.drop_already_shrunk(&changed);
        assert_eq!(c.groups[Kind::Png.index()].len(), 1, "edited since: planned again");
    }

    #[test]
    fn collect_paths_handles_mixed_dedups_and_excludes() {
        let dir = std::env::temp_dir().join(format!("lostbyte-drop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("nested");
        let skip = dir.join("skip_me");
        let git = dir.join(".git");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&skip).unwrap();
        std::fs::create_dir_all(&git).unwrap();

        let small_png = dir.join("tiny.png");
        let nested_jpg = sub.join("big.jpg");
        let small_mp4 = dir.join("clip1.mp4");
        let nested_mp4 = sub.join("clip2.mp4");
        let txt = dir.join("notes.txt");
        let excluded_png = skip.join("secret.png");
        let git_png = git.join("internal.png");
        std::fs::write(&small_png, vec![0u8; 2048]).unwrap();
        std::fs::write(&nested_jpg, vec![0u8; 150 * KB as usize]).unwrap();
        std::fs::write(&small_mp4, vec![0u8; 4096]).unwrap(); // < 10 MB still collected on folder drop
        std::fs::write(&nested_mp4, vec![0u8; 8192]).unwrap();
        std::fs::write(&txt, b"hello").unwrap();
        std::fs::write(&excluded_png, vec![0u8; 100 * KB as usize]).unwrap();
        std::fs::write(&git_png, vec![0u8; 100 * KB as usize]).unwrap();

        let opts = Options { exclude: vec![skip.clone()], ..Options::default() };
        // Drop folder AND a file inside it: deduplicated, small videos & PNGs included, .git/excluded/txt skipped.
        let c = collect_paths(&[dir.clone(), small_png.clone(), nested_jpg.clone(), txt], &opts);
        assert_eq!(c.groups[Kind::Png.index()].len(), 1, "only direct tiny.png");
        assert_eq!(c.groups[Kind::Jpeg.index()].len(), 1, "nested big.jpg deduplicated");
        assert_eq!(c.groups[Kind::Video.index()].len(), 2, "both small videos inside dropped folder");
        assert_eq!(c.total_files(), 4);
        assert_eq!(common_base(std::slice::from_ref(&dir)), Some(dir.clone()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_folders_keep_all_videos_in_folder() {
        let mut c = Collected::default();
        for name in ["a.mp4", "b.mp4", "c.mkv"] {
            c.groups[Kind::Video.index()].push(Found {
                path: PathBuf::from(name),
                rel: name.into(),
                size: 500 * KB,
                origin: None,
                done: false,
            });
        }
        let caps = Capabilities {
            video_unavailable: Some("no ffmpeg".into()),
            ..Default::default()
        };
        let opts = Options { min_saving: 3, ..Options::default() };
        let groups = estimate(c, &caps, &opts, page(), true);
        assert_eq!(groups[Kind::Video.index()].items.len(), 3);
        assert!(groups[Kind::Video.index()].explicit);
        assert_eq!(groups[Kind::Video.index()].already_small, 0);
    }

    #[test]
    fn caps_cache_roundtrip_and_key_mismatch() {
        let caps = Capabilities {
            video_unavailable: None,
            hw_video: true,
            hw_hevc: true,
            hw_av1: false,
        };
        let encoded = encode_caps("C:\\ffmpeg.exe|1234|99|0.1.0", &caps);
        let decoded = decode_caps(&encoded, "C:\\ffmpeg.exe|1234|99|0.1.0").expect("should decode");
        assert!(decoded.video_unavailable.is_none());
        assert!(decoded.hw_video && decoded.hw_hevc && !decoded.hw_av1);
        assert!(decode_caps(&encoded, "C:\\ffmpeg.exe|9999|99|0.1.0").is_none());
    }

    #[test]
    fn estimate_fast_produces_groups_without_io() {
        let mut c = Collected::default();
        c.groups[Kind::Video.index()].push(Found {
            path: PathBuf::from("nonexistent_video.mp4"),
            rel: "nonexistent_video.mp4".into(),
            size: 100 * MB,
            origin: None,
            done: false,
        });
        c.groups[Kind::Jpeg.index()].push(Found {
            path: PathBuf::from("nonexistent_photo.jpg"),
            rel: "nonexistent_photo.jpg".into(),
            size: 2 * MB,
            origin: None,
            done: false,
        });
        let groups = estimate_fast(&c, &Capabilities::default(), &Options::default(), page(), false);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[Kind::Video.index()].items.len(), 1);
        assert!(groups[Kind::Video.index()].items[0].after < 100 * MB);
        assert_eq!(groups[Kind::Jpeg.index()].items.len(), 1);
        assert!(groups[Kind::Jpeg.index()].items[0].after < 2 * MB);
    }

    #[test]
    fn game_origin_detection_avoids_recording_false_positives() {
        assert_eq!(
            detect_game_origin_from_path(Path::new(r"D:\Games\God of War\data\intro.mp4")),
            Some(SourceOrigin::Game("God of War".into()))
        );
        assert_eq!(
            detect_game_origin_from_path(Path::new(r"D:\SteamLibrary\steamapps\common\Elden Ring\movie.mp4")),
            Some(SourceOrigin::Game("Elden Ring".into()))
        );
        assert_eq!(
            detect_game_origin_from_path(Path::new(r"D:\NVIDIA\League of Legends\clip.mp4")),
            None
        );
        assert_eq!(
            detect_game_origin_from_path(Path::new(r"C:\Users\Me\Videos\Games\clip.mp4")),
            None
        );
    }

    #[test]
    fn video_tradeoffs_warn_uncheck_and_preserve_manual_override() {
        use lostbyte_shrink::video::{StreamInfo, StreamKind};
        let hdr_probe = ProbeInfo {
            duration: 60.0,
            size: 500 * MB,
            bit_rate: 66_000_000,
            streams: vec![StreamInfo {
                index: 0,
                kind: StreamKind::Video,
                codec: "h264".into(),
                bit_rate: 65_000_000,
                width: 3840,
                height: 2160,
                pix_fmt: "yuv420p10le".into(),
                fps: 30.0,
                bit_depth: 10,
                channels: 0,
                rotation: 0,
                color_transfer: "smpte2084".into(),
                color_primaries: "bt2020".into(),
                color_space: "bt2020nc".into(),
                attached_pic: false,
                mastering_display: None,
                content_light: None,
                dolby_vision: true,
                tags: Default::default(),
            }],
            ..Default::default()
        };
        let mut item = Item {
            path: PathBuf::from(r"D:\Movies\film.avi"),
            rel: r"Movies\film.avi".into(),
            size: 500 * MB,
            after: 500 * MB,
            selected: true,
            video: Some(Box::new(VideoItemData {
                probe: Some(hdr_probe),
                ..VideoItemData::default()
            })),
            warn_kind: 0,
            user_override: None,
            done: false,
            tried: None,
            queued: false,
        };
        apply_video_tradeoff(&mut item, VideoSettings { mode: 4, ..page() }, 0.10);
        assert!(!item.selected, "warned video starts unchecked");
        assert_eq!(item.warn_kind, 1);
        assert!(item.warnings().iter().any(|w| w.contains(".avi → .mp4")), "{:?}", item.warnings());
        assert!(item.warnings().iter().any(|w| w.contains("Dolby Vision")), "{:?}", item.warnings());
        assert!(item.warnings().iter().any(|w| w.contains("HDR")), "{:?}", item.warnings());
        assert!(item.after < item.size, "shows real space gain despite loss warnings");

        // User opts in manually -> preserved across preset switch.
        item.selected = true;
        item.user_override = Some(true);
        apply_video_tradeoff(&mut item, page(), 0.10);
        assert!(item.selected, "manual opt-in survives preset switch");
    }

    #[test]
    fn a_videos_own_settings_win_and_the_rest_follows_the_page() {
        let mut item = Item {
            path: "a.mp4".into(),
            rel: "a.mp4".into(),
            size: 100 * MB,
            after: 0,
            selected: true,
            video: Some(Box::new(VideoItemData { kind: VideoKind::Game, ..VideoItemData::default() })),
            warn_kind: 0,
            user_override: None,
            done: false,
            tried: None,
            queued: false,
        };
        assert_eq!(item.settings(page()).tuning, Tuning { kind: VideoKind::Game, ..Tuning::default() });
        item.video.as_mut().unwrap().own = OwnSettings { mode: Some(0), lower_fps: Some(true), ..OwnSettings::default() };
        let s = item.settings(VideoSettings { mode: 3, tuning: Tuning { quality: Quality::Smaller, ..Tuning::default() }, expert: None });
        assert_eq!((s.mode, s.tuning), (0, Tuning { kind: VideoKind::Game, quality: Quality::Smaller, lower_fps: true }));
        let g = finish_group(Kind::Video, vec![item], None, 0.1, 0, true);
        assert_eq!(queue(&[g], page())[0].video.map(|v| v.mode), Some(0), "the job carries them");
    }

    #[test]
    fn media_preset_and_min_saving_update_in_place() {
        let mk = |name: &str, size: u64, selected: bool, ov: Option<bool>| Item {
            path: PathBuf::from(name),
            rel: name.into(),
            size,
            after: size,
            selected,
            video: None,
            warn_kind: 0,
            user_override: ov,
            done: false,
            tried: None,
            queued: false,
        };
        let mut jpeg_g = Group {
            kind: Kind::Jpeg,
            items: vec![mk("a.jpg", 1000, false, Some(false))],
            selected: true,
            unavailable: None,
            already_small: 0,
            min_saving: 0.10,
            explicit: false,
        };
        reestimate_photos(&mut jpeg_g, jpeg_preset_ratio(2));
        assert_eq!(jpeg_g.items[0].after, 600);
        assert!(!jpeg_g.items[0].selected, "preserves selection");
        assert_eq!(jpeg_g.items[0].user_override, Some(false));

        let mut png_g = Group {
            kind: Kind::Png,
            items: vec![mk("b.png", 1000, true, Some(true))],
            selected: true,
            unavailable: None,
            already_small: 0,
            min_saving: 0.10,
            explicit: false,
        };
        reestimate_photos(&mut png_g, png_preset_ratio(2));
        assert_eq!(png_g.items[0].after, 740);
        assert!(png_g.items[0].selected);

        let mut groups = vec![jpeg_g, png_g];
        reapply_min_saving(&mut groups, 0.20, page());
        assert_eq!(groups[0].min_saving, 0.20);
        assert_eq!(groups[1].min_saving, 0.20);
    }
}

#[cfg(test)]
mod pool_tests {
    #[test]
    fn estimates_use_a_small_pool_of_their_own() {
        let pool = super::estimate_pool().expect("estimate pool");
        let all = std::thread::available_parallelism().map_or(4, |n| n.get());
        assert!(pool.current_num_threads() >= 2);
        assert!(pool.current_num_threads() <= all.max(2));
    }
}
