//! File-type buckets and their colors, shared by the treemap and the file-type panel.
//!
//! Colors are chosen so a real system drive never turns into a wall of grey:
//! many Windows-specific extensions have a real bucket, "Other" files get a muted
//! hue derived from their extension, and closed folders take the color of what
//! fills them (see [`folder_kinds`]).

use std::sync::atomic::{AtomicU8, Ordering};

use lostbyte_core::tree::{NodeId, Tree, extension_of};
use rayon::prelude::*;

/// Broad kind of file, picked from the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Bucket {
    Video,
    Image,
    Audio,
    Archive,
    Document,
    Code,
    Executable,
    Data,
    System,
    Other,
}

/// Number of buckets.
pub const BUCKETS: usize = 10;

impl Bucket {
    pub const ALL: [Bucket; BUCKETS] = [
        Bucket::Video,
        Bucket::Image,
        Bucket::Audio,
        Bucket::Archive,
        Bucket::Document,
        Bucket::Code,
        Bucket::Executable,
        Bucket::Data,
        Bucket::System,
        Bucket::Other,
    ];

    pub fn from_index(i: u8) -> Bucket {
        Bucket::ALL
            .get(i as usize)
            .copied()
            .unwrap_or(Bucket::Other)
    }

    pub fn label(self) -> &'static str {
        match self {
            Bucket::Video => "Video",
            Bucket::Image => "Images",
            Bucket::Audio => "Audio",
            Bucket::Archive => "Archives",
            Bucket::Document => "Documents",
            Bucket::Code => "Code",
            Bucket::Executable => "Programs",
            Bucket::Data => "App data",
            Bucket::System => "System",
            Bucket::Other => "Other",
        }
    }

    /// Base color as RGB.
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Bucket::Video => [235, 87, 87],        // coral red
            Bucket::Image => [46, 189, 133],       // emerald
            Bucket::Audio => [176, 96, 232],       // violet
            Bucket::Archive => [242, 169, 59],     // amber
            Bucket::Document => [77, 144, 254],    // blue
            Bucket::Code => [38, 198, 218],        // cyan
            Bucket::Executable => [255, 120, 72],  // orange
            Bucket::Data => [236, 99, 168],        // pink
            Bucket::System => [156, 204, 101],     // lime
            Bucket::Other => [120, 132, 158],      // slate (no-extension files)
        }
    }
}

/// Color of a folder whose contents could not be classified (empty or unreadable).
pub const FOLDER_RGB: [u8; 3] = [96, 104, 120];

/// Bucket for an extension without the dot, any case.
pub fn bucket_for_ext(ext: &str) -> Bucket {
    // Lower-case into a stack buffer: this runs once per file on drives with millions.
    let mut buf = [0u8; 12];
    if ext.len() > buf.len() || !ext.is_ascii() {
        return Bucket::Other;
    }
    for (d, s) in buf.iter_mut().zip(ext.bytes()) {
        *d = s.to_ascii_lowercase();
    }
    let ext = std::str::from_utf8(&buf[..ext.len()]).unwrap_or("");
    match ext {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "ts"
        | "m2ts" | "mts" | "3gp" | "vob" | "ogv" | "f4v" | "asf" | "rm" | "rmvb" | "divx"
        | "mxf" | "braw" | "r3d" | "insv" | "lrv" | "prproj" | "veg" => Bucket::Video,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif"
        | "avif" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "psd" | "psb" | "svg"
        | "ico" | "jxl" | "orf" | "rw2" | "raf" | "srw" | "xcf" | "kra" | "ai" | "eps"
        | "exr" | "hdr" | "tga" | "dds" | "jfif" | "wdp" | "jxr" | "blend" | "fbx" | "3ds"
        | "max" | "c4d" | "ma" | "mb" | "lrcat" | "lrdata" | "afphoto" | "afdesign" => {
            Bucket::Image
        }
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "aiff" | "aif"
        | "alac" | "mid" | "midi" | "ape" | "wv" | "dsf" | "dff" | "m4b" | "amr" | "caf"
        | "als" | "flp" | "logicx" | "ptx" | "sf2" | "nki" | "ncw" | "rex" | "wem" | "bnk"
        | "fsb" => Bucket::Audio,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "cab" | "iso" | "img"
        | "vhd" | "vhdx" | "vmdk" | "wim" | "esd" | "msi" | "msix" | "appx" | "tgz" | "lz4"
        | "lzma" | "msp" | "msu" | "appxbundle" | "msixbundle" | "nupkg" | "whl" | "apk"
        | "xapk" | "dmg" | "pkg" | "deb" | "rpm" | "qcow2" | "vdi" | "avhdx" | "ova" | "ovf"
        | "vmsn" | "vmem" | "bak" | "tbk" | "vbk" | "gho" | "001" | "z01" | "sit" | "lzh"
        | "arj" | "jar" | "war" | "crx" | "xpi" | "vsix" | "ipsw" => Bucket::Archive,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "xlsm" | "xlsb" | "ppt" | "pptx" | "odt"
        | "ods" | "odp" | "txt" | "rtf" | "md" | "csv" | "tsv" | "epub" | "mobi" | "azw"
        | "azw3" | "djvu" | "xps" | "oxps" | "one" | "onepkg" | "pst" | "ost" | "eml"
        | "msg" | "mbox" | "vsd" | "vsdx" | "pub" | "pages" | "numbers" | "key" | "tex"
        | "ipynb" | "log" | "html" | "htm" | "mht" | "mhtml" | "chm" | "dotx" | "dot" => {
            Bucket::Document
        }
        "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cxx" | "cs" | "java" | "py" | "js" | "mjs"
        | "cjs" | "tsx" | "jsx" | "go" | "rb" | "php" | "swift" | "kt" | "kts"
        | "lua" | "sh" | "ps1" | "psm1" | "psd1" | "bat" | "cmd" | "toml" | "yaml" | "yml"
        | "slint" | "pdb" | "obj" | "o" | "a" | "lib" | "rlib" | "rmeta" | "pyc" | "pyd"
        | "class" | "ilk" | "ipdb" | "iobj" | "idb" | "pch" | "gch" | "tlog" | "d" | "map"
        | "css" | "scss" | "less" | "vue" | "svelte" | "dart" | "scala" | "hs" | "ex"
        | "exs" | "erl" | "clj" | "r" | "jl" | "m" | "mm" | "sln" | "csproj" | "vcxproj"
        | "props" | "targets" | "gradle" | "cmake" | "mk" | "wasm" | "sql" | "proto"
        | "json" | "xml" | "xaml" | "resx" | "ini" | "cfg" | "conf" | "lock" | "node" => {
            Bucket::Code
        }
        "exe" | "dll" | "sys" | "so" | "dylib" | "com" | "scr" | "ocx" | "drv" | "efi"
        | "mui" | "cpl" | "ax" | "tlb" | "winmd" | "appref-ms" | "lnk" | "msc" | "vbs"
        | "jse" | "wsf" | "ahk" => Bucket::Executable,
        "dat" | "db" | "sqlite" | "sqlite3" | "db3" | "mdb" | "accdb" | "ldb" | "edb" | "sdf"
        | "ndf" | "mdf" | "frm" | "ibd" | "myd" | "myi" | "realm" | "leveldb" | "sst"
        | "pak" | "bin" | "big" | "bsa" | "ba2" | "vpk" | "gcf" | "ucas" | "utoc" | "uasset"
        | "umap" | "assets" | "resource" | "ress" | "bundle" | "unity3d" | "forge" | "rpf"
        | "wad" | "pck" | "arc" | "cpk" | "xnb" | "res" | "cache" | "tmp" | "temp" | "blob"
        | "idx" | "pack" | "chunk" | "part" | "crdownload" | "download" | "partial"
        | "sav" | "save" | "dmp" | "mdmp" | "hdmp" | "hprof" | "core" | "swp"
        | "ldf" | "journal" | "wal" | "shm" | "log1" | "log2" | "old" | "jrs"
        | "chk" | "nvram" | "vmss" | "gguf" | "safetensors" | "ckpt" | "pt" | "pth"
        | "onnx" | "h5" | "npy" | "npz" | "parquet" | "feather" | "arrow" | "pkl" | "model"
        | "weights" | "tflite" | "mlmodel" => Bucket::Data,
        "etl" | "evtx" | "evt" | "mum" | "cat" | "manifest" | "inf" | "pnf" | "ttf"
        | "otf" | "ttc" | "fon" | "fnt" | "woff" | "woff2" | "nls" | "regtrans-ms" | "blf"
        | "hve" | "pri" | "msstyles" | "theme" | "cur" | "ani" | "icl" | "pf"
        | "sdb" | "cdxml" | "ps1xml" | "admx" | "adml" | "mof" | "mfl" | "dic" | "lex"
        | "wer" | "diagcab" | "aux"
        | "vxd" | "386" | "tsk" | "job" | "xrm-ms" | "rll" | "mun" | "imd" => {
            Bucket::System
        }
        _ => Bucket::Other,
    }
}

/// Bucket for a file name.
pub fn bucket_for_name(name: &str) -> Bucket {
    extension_of(name).map_or(Bucket::Other, bucket_for_ext)
}

/// Color of a file: its bucket's color, or for an unknown extension a muted hue derived
/// from the extension, so different unknown kinds still look different.
pub fn file_rgb(name: &str) -> [u8; 3] {
    let Some(ext) = extension_of(name) else {
        return Bucket::Other.rgb();
    };
    match bucket_for_ext(ext) {
        Bucket::Other => ext_rgb(ext),
        b => b.rgb(),
    }
}

/// Muted but clearly coloured hue for an unknown extension (or folder name).
pub fn ext_rgb(key: &str) -> [u8; 3] {
    // FNV-1a over the lower-case bytes, folded to a hue on a golden-angle walk so
    // neighbouring hashes land far apart on the wheel.
    let mut h: u32 = 0x811c_9dc5;
    for b in key.bytes() {
        h ^= b.to_ascii_lowercase() as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let hue = ((h % 360) as f32 * 137.507_77) % 360.0;
    hsl_to_rgb(hue, 0.38, 0.55)
}

/// HSL (hue in degrees, saturation and lightness 0..1) to RGB.
pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    [r, g, b].map(|v| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8)
}

const AGE_STOPS: [(f32, [u8; 3]); 5] = [
    (0.0, [94, 234, 212]),
    (30.0, [96, 165, 250]),
    (365.0, [129, 120, 230]),
    (3.0 * 365.0, [126, 87, 150]),
    (8.0 * 365.0, [78, 68, 92]),
];

pub const UNKNOWN_AGE_RGB: [u8; 3] = [120, 120, 128];

pub fn age_rgb(modified: i64, now: i64) -> [u8; 3] {
    if modified <= 0 || now <= 0 {
        return UNKNOWN_AGE_RGB;
    }
    let days = ((now - modified).max(0) as f32) / 86_400.0;
    let x = (1.0 + days).ln();
    for w in AGE_STOPS.windows(2) {
        let (a, b) = ((1.0 + w[0].0).ln(), (1.0 + w[1].0).ln());
        if x <= b {
            let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
            let (c0, c1) = (w[0].1, w[1].1);
            return std::array::from_fn(|i| {
                (c0[i] as f32 + (c1[i] as f32 - c0[i] as f32) * t).round() as u8
            });
        }
    }
    AGE_STOPS[AGE_STOPS.len() - 1].1
}

/// Multiplies each channel by `f` and clamps.
pub fn shade(rgb: [u8; 3], f: f32) -> [u8; 3] {
    rgb.map(|c| (c as f32 * f).round().clamp(0.0, 255.0) as u8)
}

/// Blends `a` towards `b` by `t` (0 = `a`, 1 = `b`).
pub fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let mut out = [0u8; 3];
    for i in 0..3 {
        out[i] = (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8;
    }
    out
}

/// The dominant kind that fills each folder, indexed by `tree.dir_index(id)`.
///
/// A folder takes its largest known kind when that kind is at least a quarter of its
/// bytes; otherwise it stays [`Bucket::Other`]. One pass over the tree, no recursion.
pub fn folder_kinds(tree: &Tree) -> Vec<u8> {
    if tree.is_empty() {
        return Vec::new();
    }
    if tree.len() < 16_384 {
        return folder_kinds_seq(tree);
    }
    let out: Vec<AtomicU8> = (0..tree.dir_count())
        .map(|_| AtomicU8::new(Bucket::Other as u8))
        .collect();
    let root = tree.root();
    let top = tree.children(root);
    let mut root_acc = [0u64; BUCKETS];
    if top.len() < 8 {
        for c in top {
            let n = tree.node(c);
            if !n.is_dir {
                let b = tree.with_name(c, bucket_for_name);
                root_acc[b as usize] += n.size;
                continue;
            }
            let kids = tree.children(c);
            let sub_accs: Vec<[u64; BUCKETS]> = kids
                .into_par_iter()
                .map(|gc| fill_subtree_atomic(tree, gc, &out))
                .collect();
            let mut acc = [0u64; BUCKETS];
            for sa in sub_accs {
                for (a, b) in acc.iter_mut().zip(sa) {
                    *a += b;
                }
            }
            if let Some(di) = tree.dir_index(c) {
                out[di].store(dominant(&acc) as u8, Ordering::Relaxed);
            }
            for (r, a) in root_acc.iter_mut().zip(acc) {
                *r += a;
            }
        }
    } else {
        let sub_accs: Vec<[u64; BUCKETS]> = top
            .into_par_iter()
            .map(|c| fill_subtree_atomic(tree, c, &out))
            .collect();
        for sa in sub_accs {
            for (r, a) in root_acc.iter_mut().zip(sa) {
                *r += a;
            }
        }
    }
    if let Some(di) = tree.dir_index(root) {
        out[di].store(dominant(&root_acc) as u8, Ordering::Relaxed);
    }
    out.into_par_iter().map(AtomicU8::into_inner).collect()
}

fn fill_subtree_atomic(tree: &Tree, start: NodeId, out: &[AtomicU8]) -> [u64; BUCKETS] {
    let n = tree.node(start);
    if !n.is_dir {
        let b = tree.with_name(start, bucket_for_name);
        let mut acc = [0u64; BUCKETS];
        acc[b as usize] = n.size;
        return acc;
    }
    let mut stack: Vec<(NodeId, NodeId, [u64; BUCKETS])> = {
        let ch = tree.children(start);
        vec![(start, ch.start, [0; BUCKETS])]
    };
    while let Some(top) = stack.last_mut() {
        let children = tree.children(top.0);
        if top.1 < children.end {
            let c = top.1;
            top.1 += 1;
            let cn = tree.node(c);
            if cn.is_dir {
                let ch = tree.children(c);
                stack.push((c, ch.start, [0; BUCKETS]));
            } else {
                let b = tree.with_name(c, bucket_for_name);
                top.2[b as usize] += cn.size;
            }
        } else {
            let Some((id, _, acc)) = stack.pop() else { break };
            if let Some(di) = tree.dir_index(id) {
                out[di].store(dominant(&acc) as u8, Ordering::Relaxed);
            }
            if let Some(parent) = stack.last_mut() {
                for (p, a) in parent.2.iter_mut().zip(acc) {
                    *p += a;
                }
            } else {
                return acc;
            }
        }
    }
    [0; BUCKETS]
}

fn folder_kinds_seq(tree: &Tree) -> Vec<u8> {
    let mut out = vec![Bucket::Other as u8; tree.dir_count()];
    if tree.is_empty() {
        return out;
    }
    let root_ch = tree.children(tree.root());
    let mut stack: Vec<(NodeId, NodeId, [u64; BUCKETS])> = vec![(tree.root(), root_ch.start, [0; BUCKETS])];
    while let Some(top) = stack.last_mut() {
        let children = tree.children(top.0);
        if top.1 < children.end {
            let c = top.1;
            top.1 += 1;
            let n = tree.node(c);
            if n.is_dir {
                let ch = tree.children(c);
                stack.push((c, ch.start, [0; BUCKETS]));
            } else {
                let b = tree.with_name(c, bucket_for_name);
                top.2[b as usize] += n.size;
            }
        } else {
            let Some((id, _, acc)) = stack.pop() else { break };
            if let Some(di) = tree.dir_index(id) {
                out[di] = dominant(&acc) as u8;
            }
            if let Some(parent) = stack.last_mut() {
                for (p, a) in parent.2.iter_mut().zip(acc) {
                    *p += a;
                }
            }
        }
    }
    out
}

fn dominant(acc: &[u64; BUCKETS]) -> Bucket {
    let total: u64 = acc.iter().sum();
    let known = acc[..BUCKETS - 1]
        .iter()
        .enumerate()
        .max_by_key(|&(_, &v)| v)
        .map(|(i, &v)| (i, v));
    match known {
        Some((i, v)) if v > 0 && v * 4 >= total => Bucket::from_index(i as u8),
        _ => Bucket::Other,
    }
}

/// Color of a folder drawn as one block: the color of what fills it, softened a little
/// towards slate so it reads as "mostly this" rather than one file. Folders of unknown
/// content get a muted hue from their name instead of plain grey.
/// Bucket of any node (folders look up `kinds[dir_index]`; files compute from extension in O(1)).
#[allow(dead_code)]
pub fn node_kind(tree: &Tree, kinds: &[u8], id: NodeId) -> Bucket {
    if let Some(di) = tree.dir_index(id) {
        kinds.get(di).map_or(Bucket::Other, |&k| Bucket::from_index(k))
    } else {
        tree.with_name(id, bucket_for_name)
    }
}

pub fn folder_rgb(tree: &Tree, kinds: &[u8], id: NodeId) -> [u8; 3] {
    let bucket = tree.dir_index(id).and_then(|di| kinds.get(di)).map(|&k| Bucket::from_index(k));
    match bucket {
        Some(Bucket::Other) | None => {
            if tree.node(id).size == 0 {
                FOLDER_RGB
            } else {
                ext_rgb(&tree.name(id))
            }
        }
        Some(b) => mix(b.rgb(), FOLDER_RGB, 0.22),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lostbyte_core::tree::{NO_PARENT, RawEntry};

    #[test]
    fn buckets_by_extension() {
        assert_eq!(bucket_for_name("holiday.MP4"), Bucket::Video);
        assert_eq!(bucket_for_name("photo.jpeg"), Bucket::Image);
        assert_eq!(bucket_for_name("song.flac"), Bucket::Audio);
        assert_eq!(bucket_for_name("backup.tar.gz"), Bucket::Archive);
        assert_eq!(bucket_for_name("report.PDF"), Bucket::Document);
        assert_eq!(bucket_for_name("main.rs"), Bucket::Code);
        assert_eq!(bucket_for_name("setup.exe"), Bucket::Executable);
        assert_eq!(bucket_for_name("pagefile.sys"), Bucket::Executable);
        assert_eq!(bucket_for_name("hiberfil.DAT"), Bucket::Data);
        assert_eq!(bucket_for_name("pakchunk0-Windows.pak"), Bucket::Data);
        assert_eq!(bucket_for_name("Microsoft-Windows.mum"), Bucket::System);
        assert_eq!(bucket_for_name("segoeui.ttf"), Bucket::System);
        assert_eq!(bucket_for_name("README"), Bucket::Other);
        assert_eq!(bucket_for_name(".gitignore"), Bucket::Other);
        assert_eq!(bucket_for_name("weird.xyz"), Bucket::Other);
        assert_eq!(bucket_for_name("name.averyveryverylongextension"), Bucket::Other);
        assert_eq!(bucket_for_name("café.ñ"), Bucket::Other);
    }

    #[test]
    fn colors_are_distinct() {
        let colors: std::collections::HashSet<_> = Bucket::ALL.iter().map(|b| b.rgb()).collect();
        assert_eq!(colors.len(), Bucket::ALL.len());
        assert!(!colors.contains(&FOLDER_RGB));
    }

    #[test]
    fn unknown_extensions_are_coloured_not_grey() {
        let a = file_rgb("x.xyz");
        let b = file_rgb("x.qqq");
        assert_ne!(a, b);
        for c in [a, b] {
            let spread = c.iter().max().unwrap() - c.iter().min().unwrap();
            assert!(spread > 40, "{c:?} is too grey");
        }
        assert_eq!(file_rgb("x.XYZ"), a);
    }

    #[test]
    fn shading_clamps() {
        assert_eq!(shade([200, 100, 0], 1.5), [255, 150, 0]);
        assert_eq!(shade([200, 100, 10], 0.5), [100, 50, 5]);
    }

    #[test]
    fn folders_take_their_main_kind() {
        let e = |name: &str, parent: NodeId, size: u64, is_dir: bool| RawEntry {
            name: name.into(),
            parent,
            size,
            is_dir,
            hidden: false,
            modified: 0,
        };
        let tree = Tree::build(
            vec![
                e("C:\\", NO_PARENT, 0, true),     // 0
                e("Movies", 0, 0, true),           // 1
                e("a.mp4", 1, 900, false),         // 2
                e("b.txt", 1, 100, false),         // 3
                e("Deep", 1, 0, true),             // 4
                e("c.mkv", 4, 500, false),         // 5
                e("Junk", 0, 0, true),             // 6
                e("x.zzz", 6, 1000, false),        // 7
                e("y.yyy", 6, 1000, false),        // 8
            ],
            0,
        );
        let kinds = folder_kinds(&tree);
        let id = |name: &str| {
            (0..tree.len() as NodeId)
                .find(|&i| tree.name(i) == name)
                .unwrap()
        };
        assert_eq!(node_kind(&tree, &kinds, id("Movies")), Bucket::Video);
        assert_eq!(node_kind(&tree, &kinds, id("Deep")), Bucket::Video);
        assert_eq!(node_kind(&tree, &kinds, id("Junk")), Bucket::Other);
        assert_eq!(node_kind(&tree, &kinds, id("C:\\")), Bucket::Video);
        // An unknown-content folder still gets a real hue.
        let junk = folder_rgb(&tree, &kinds, id("Junk"));
        assert_ne!(junk, FOLDER_RGB);
    }

    #[test]
    fn age_colors_run_from_fresh_to_old() {
        let now = 2_000_000_000;
        let day = 86_400;
        assert_eq!(age_rgb(now, now), AGE_STOPS[0].1);
        assert_eq!(age_rgb(now - 20 * 365 * day, now), AGE_STOPS[4].1);
        assert_eq!(age_rgb(0, now), UNKNOWN_AGE_RGB);
        assert_eq!(age_rgb(now + day, now), AGE_STOPS[0].1);
        let lum = |c: [u8; 3]| c.iter().map(|&v| v as u32).sum::<u32>();
        let mut last = u32::MAX;
        for d in [0, 10, 100, 1000, 3000] {
            let l = lum(age_rgb(now - d * day, now));
            assert!(l <= last, "{d} days");
            last = l;
        }
    }

    #[test]
    fn parallel_folder_kinds_matches_sequential_on_large_virtual_tree() {
        let make_drive = |root_name: &str, ext: &str| {
            let mut entries = vec![RawEntry {
                name: root_name.into(),
                parent: NO_PARENT,
                size: 0,
                is_dir: true,
                hidden: false,
                modified: 0,
            }];
            for d in 0..10u32 {
                let did = entries.len() as NodeId;
                entries.push(RawEntry {
                    name: format!("dir{d}").into(),
                    parent: 0,
                    size: 0,
                    is_dir: true,
                    hidden: false,
                    modified: 0,
                });
                for f in 0..1_000u32 {
                    entries.push(RawEntry {
                        name: format!("f{f}.{ext}").into(),
                        parent: did,
                        size: u64::from(f + 1),
                        is_dir: false,
                        hidden: false,
                        modified: 0,
                    });
                }
            }
            Tree::build(entries, 0)
        };
        let tree = Tree::combine("C:\\; D:\\", vec![make_drive("C:\\", "mp4"), make_drive("D:\\", "jpg")]);
        assert!(tree.len() >= 20_000);
        assert_eq!(folder_kinds(&tree), folder_kinds_seq(&tree));
    }
}
