use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::runtimes::{Probe, what_breaks};
use super::*;
use crate::tree::{NO_PARENT, RawEntry};

/// A tree rooted at `root` (e.g. `C:\`) from `\`-separated paths below it; a trailing `\`
/// makes an empty folder.
fn tree_of(root: &str, files: &[(&str, u64)]) -> Tree {
    let mut entries = vec![RawEntry { name: root.into(), parent: NO_PARENT, size: 0, is_dir: true, hidden: false, modified: 0 }];
    let mut dirs: HashMap<String, u32> = HashMap::new();
    for (path, size) in files {
        let is_dir = path.ends_with('\\');
        let parts: Vec<&str> = path.split('\\').filter(|p| !p.is_empty()).collect();
        let mut parent = 0u32;
        let mut key = String::new();
        for (i, p) in parts.iter().enumerate() {
            key.push('\\');
            key.push_str(p);
            let last = i + 1 == parts.len();
            if last && !is_dir {
                entries.push(RawEntry { name: (*p).into(), parent, size: *size, is_dir: false, hidden: false, modified: 0 });
            } else {
                parent = *dirs.entry(key.clone()).or_insert_with(|| {
                    entries.push(RawEntry { name: (*p).into(), parent, size: 0, is_dir: true, hidden: false, modified: 0 });
                    (entries.len() - 1) as u32
                });
            }
        }
    }
    Tree::build(entries, 0)
}

fn find(tree: &Tree, path: &str) -> NodeId {
    let mut at = tree.root();
    for part in path.split('\\').filter(|p| !p.is_empty()) {
        at = tree
            .children(at)
            .find(|&c| tree.name(c).eq_ignore_ascii_case(part))
            .unwrap_or_else(|| panic!("{part} not in {path}"));
    }
    at
}

fn ctx() -> Context {
    Context { places: Places::standard('C'), installed: Vec::new() }
}

fn label_at(tree: &Tree, labels: &Labels, path: &str) -> Label {
    labels.label(tree, find(tree, path))
}

fn sample() -> Tree {
    tree_of(
        "C:\\",
        &[
            (r"Windows\System32\kernel32.dll", 900),
            (r"Windows\Temp\setup.log", 10),
            (r"Windows\WinSxS\x.dll", 800),
            (r"pagefile.sys", 5000),
            (r"hiberfil.sys", 4000),
            (r"$MFT", 300),
            (r"System Volume Information\a", 1),
            (r"Program Files\Acme\acme.exe", 50),
            (r"Program Files\Python311\python.exe", 10),
            (r"Program Files\Python311\Lib\os.py", 10),
            (r"Program Files\Tool\python\python.exe", 10),
            (r"Program Files\Tool\python\Lib\os.py", 10),
            (r"ProgramData\Microsoft\Windows\x", 5),
            (r"ProgramData\Vendor\data.bin", 5),
            (r"Users\me\Documents\cv.docx", 20),
            (r"Users\me\Videos\trip.mp4", 2000),
            (r"Users\me\AppData\Local\NVIDIA\DXCache\a.bin", 70),
            (r"Users\me\AppData\Local\Temp\t.tmp", 7),
            (r"Users\me\AppData\Roaming\App\cfg.json", 3),
            (r"Users\me\proj\.venv\pyvenv.cfg", 1),
            (r"Users\me\proj\.venv\Scripts\python.exe", 1),
            (r"Users\me\AppData\Roaming\Painter\python\python.exe", 1),
            (r"Users\me\AppData\Roaming\Painter\python\Lib\os.py", 1),
            (r"Users\me\AppData\Local\Programs\Python\Python313\python.exe", 1),
            (r"Users\me\AppData\Local\Programs\Python\Python313\Lib\os.py", 1),
            (r"Games\Odd\shadercache\x.bin", 40),
            (r"Data\notes.txt", 2),
        ],
    )
}

#[test]
fn windows_places_are_windows() {
    let t = sample();
    let l = label_tree(&t, &ctx());
    for p in [r"Windows", r"Windows\System32\kernel32.dll", r"Windows\WinSxS", "pagefile.sys", "hiberfil.sys", "$MFT", "System Volume Information", r"ProgramData\Microsoft\Windows\x"] {
        assert_eq!(label_at(&t, &l, p), Label::Windows, "{p}");
    }
    assert_eq!(label_at(&t, &l, r"Windows\Temp"), Label::Cache);
    assert_eq!(label_at(&t, &l, r"Windows\Temp\setup.log"), Label::Cache);
}

#[test]
fn users_caches_programs_and_unknowns() {
    let t = sample();
    let l = label_tree(&t, &ctx());
    assert_eq!(label_at(&t, &l, r"Users\me\Documents\cv.docx"), Label::Personal);
    assert_eq!(label_at(&t, &l, r"Users\me\proj"), Label::Personal);
    assert_eq!(label_at(&t, &l, r"Users\me\AppData\Roaming\App\cfg.json"), Label::Program);
    assert_eq!(label_at(&t, &l, r"Users\me\AppData\Local\NVIDIA\DXCache\a.bin"), Label::Cache);
    assert_eq!(label_at(&t, &l, r"Users\me\AppData\Local\Temp"), Label::Cache);
    assert_eq!(label_at(&t, &l, r"Program Files\Acme\acme.exe"), Label::Program);
    assert_eq!(label_at(&t, &l, r"ProgramData\Vendor"), Label::Program);
    assert_eq!(label_at(&t, &l, r"Games\Odd\shadercache\x.bin"), Label::Cache, "found by name anywhere");
    assert_eq!(label_at(&t, &l, r"Games\Odd"), Label::Unknown);
    assert_eq!(label_at(&t, &l, r"Data\notes.txt"), Label::Unknown);
    assert_eq!(l.label(&t, t.root()), Label::Unknown);
}

#[test]
fn shared_tools_are_found_but_private_copies_are_not() {
    let t = sample();
    let mut c = ctx();
    c.installed.push(Installed {
        name: "Tool Pro".into(),
        publisher: "T".into(),
        location: PathBuf::from(r"C:\Program Files\Tool"),
        uninstall: Some(r#""C:\Program Files\Tool\uninst.exe""#.into()),
        game: false,
        source: "Windows",
    });
    let l = label_tree(&t, &c);
    assert_eq!(label_at(&t, &l, r"Program Files\Python311"), Label::Runtime);
    assert_eq!(label_at(&t, &l, r"Program Files\Python311\Lib\os.py"), Label::Runtime);
    assert_eq!(label_at(&t, &l, r"Program Files\Tool\python"), Label::Program, "a program's own Python is its own");
    let (_, o) = l.owner(&t, find(&t, r"Program Files\Tool\python\Lib")).unwrap();
    assert_eq!(o.name, "Tool Pro");
    assert_eq!(label_at(&t, &l, r"Users\me\proj\.venv"), Label::Personal, "a virtual environment is not a tool");
    assert_eq!(label_at(&t, &l, r"Users\me\AppData\Roaming\Painter\python"), Label::Program, "an app's own copy in its data");
    assert_eq!(label_at(&t, &l, r"Users\me\AppData\Local\Programs\Python\Python313"), Label::Runtime);
    let info = l.describe(&t, find(&t, r"Program Files\Tool"));
    assert!(info.detail.contains("Uninstall"), "{}", info.detail);
    assert_eq!(info.owner.unwrap().name, "Tool Pro");
}

#[test]
fn installed_folders_get_their_names_and_games_their_kind() {
    let t = tree_of("D:\\", &[(r"SteamLibrary\steamapps\common\Space Game\game.exe", 900), (r"SteamLibrary\steamapps\shadercache\1\a", 9)]);
    let mut c = ctx();
    c.installed.push(Installed {
        name: "Space Game".into(),
        publisher: String::new(),
        location: PathBuf::from(r"D:\SteamLibrary\steamapps\common\Space Game"),
        uninstall: Some("steam://uninstall/42".into()),
        game: true,
        source: "Steam",
    });
    let l = label_tree(&t, &c);
    let id = find(&t, r"SteamLibrary\steamapps\common\Space Game\game.exe");
    assert_eq!(l.label(&t, id), Label::Program);
    let info = l.describe(&t, id);
    assert_eq!(info.title, "Part of Space Game");
    assert!(info.detail.contains("game"));
    assert_eq!(label_at(&t, &l, r"SteamLibrary\steamapps\shadercache"), Label::Cache);
    assert!(l.describe(&t, find(&t, r"SteamLibrary\steamapps\shadercache\1")).detail.contains("stutter"));
}

#[test]
fn a_scan_of_a_subfolder_still_knows_where_it_is() {
    let t = tree_of(r"C:\Windows\WinSxS", &[("a.dll", 1)]);
    let l = label_tree(&t, &ctx());
    assert_eq!(l.label(&t, t.root()), Label::Windows);
    assert_eq!(label_at(&t, &l, "a.dll"), Label::Windows);
    let t = tree_of(r"C:\Users\me\AppData\Local\NVIDIA", &[(r"DXCache\x", 1)]);
    let l = label_tree(&t, &ctx());
    assert_eq!(label_at(&t, &l, "DXCache"), Label::Cache);
}

#[test]
fn several_drives_in_one_view() {
    let a = tree_of("C:\\", &[(r"Windows\x", 1)]);
    let b = tree_of("D:\\", &[(r"Windows\x", 1), ("pagefile.sys", 1)]);
    let t = Tree::combine("All drives", vec![a, b]);
    let l = label_tree(&t, &ctx());
    let c = t.children(t.root()).find(|&c| t.name(c) == "C:\\").unwrap();
    let d = t.children(t.root()).find(|&c| t.name(c) == "D:\\").unwrap();
    let child = |p, n: &str| t.children(p).find(|&c| t.name(c) == n).unwrap();
    assert_eq!(l.label(&t, child(c, "Windows")), Label::Windows);
    assert_eq!(l.label(&t, child(d, "Windows")), Label::Windows, "another Windows install");
    assert_eq!(l.label(&t, child(d, "pagefile.sys")), Label::Windows);
}

#[test]
fn descriptions_name_the_way_to_free_space() {
    let t = sample();
    let l = label_tree(&t, &ctx());
    let pf = l.describe(&t, find(&t, "pagefile.sys"));
    assert_eq!(pf.settings, Some(Fix::PageFile));
    assert!(l.describe(&t, find(&t, "hiberfil.sys")).detail.contains("powercfg"));
    assert_eq!(l.describe(&t, find(&t, r"Data\notes.txt")).label, Label::Unknown);
    assert!(l.describe(&t, find(&t, r"Users\me\Videos")).detail.contains("Your own files"));
    let rt = l.describe(&t, find(&t, r"Program Files\Python311\Lib"));
    assert_eq!(rt.owner.unwrap().name, "Python (Python311)");
}

#[test]
fn totals_add_up_by_label() {
    let t = sample();
    let l = label_tree(&t, &ctx());
    let tot = l.totals(&t);
    assert_eq!(tot.iter().sum::<u64>(), t.node(t.root()).size);
    assert_eq!(tot[Label::Personal as usize], 20 + 2000 + 1 + 1);
    assert_eq!(tot[Label::Runtime as usize], 20 + 20 + 2, "Python311, Tool\\python (no program listed here) and Python313");
}

#[test]
fn path_labels_without_a_scan() {
    let p = Places::standard('C');
    assert_eq!(path_label(Path::new(r"C:\Windows\System32\x.dll"), &p), Label::Windows);
    assert_eq!(path_label(Path::new(r"C:\Windows\Temp\x.log"), &p), Label::Cache);
    assert_eq!(path_label(Path::new(r"D:\$Recycle.Bin\S-1\x"), &p), Label::Windows);
    assert_eq!(path_label(Path::new(r"C:\$MFT"), &p), Label::Windows);
    assert_eq!(path_label(Path::new(r"C:\Users\me\AppData\Local\x"), &p), Label::Program);
    assert_eq!(path_label(Path::new(r"D:\Backups\2019"), &p), Label::Unknown);
    assert_eq!(path_label(Path::new(r"D:\Windows\x"), &p), Label::Windows);
    assert_eq!(path_label(Path::new(r"D:\Data\Windows\x"), &p), Label::Unknown);
    assert_eq!(path_label(Path::new(r"E:\SteamLibrary\steamapps\common\G"), &p), Label::Program);
    assert_eq!(path_label(Path::new(r"E:\SteamLibrary\steamapps\shadercache\1"), &p), Label::Cache);
}

#[test]
fn what_breaks_lists_environments_tools_and_path() {
    let t = tree_of(
        "C:\\",
        &[
            (r"Program Files\Python311\python.exe", 10),
            (r"Program Files\Python311\Lib\os.py", 10),
            (r"Program Files\Python311\Scripts\black.exe", 10),
            (r"Users\me\a\.venv\pyvenv.cfg", 1),
            (r"Users\me\b\.venv\pyvenv.cfg", 1),
            (r"Program Files\Other\python.exe", 1),
        ],
    );
    let l = label_tree(&t, &ctx());
    let read = |p: &Path| {
        let p = p.to_string_lossy().replace('/', "\\");
        if p.ends_with(r"me\a\.venv\pyvenv.cfg") {
            Some("home = C:\\Program Files\\Python311\n".to_string())
        } else if p.ends_with(r"me\b\.venv\pyvenv.cfg") {
            Some("home = C:\\Python39\n".to_string())
        } else {
            None
        }
    };
    let list = |p: &Path| {
        if p.to_string_lossy().replace('/', "\\").ends_with(r"Python311\Scripts") { vec!["black.exe".to_string(), "pip.exe".to_string()] } else { Vec::new() }
    };
    let probe = Probe {
        path_var: r"C:\Windows;C:\Program Files\Python311\Scripts".into(),
        java_home: None,
        registered_python: vec![PathBuf::from(r"C:\Program Files\Python311")],
        npm_global: None,
        read: &read,
        list: &list,
    };
    let b = what_breaks(&t, &l, find(&t, r"Program Files\Python311\Lib"), &probe).unwrap();
    let all = b.items.join("\n");
    assert!(all.contains(r"a"), "{all}");
    assert!(all.contains("Project environments"), "{all}");
    assert!(!all.contains(r"me\b") && !all.contains("me/b"), "{all}");
    assert!(all.contains("py launcher"), "{all}");
    assert!(all.contains("black") && !all.contains("pip"), "{all}");
    assert!(all.contains("PATH"), "{all}");
    assert!(what_breaks(&t, &l, find(&t, r"Users\me"), &probe).is_none());
}

#[test]
fn what_breaks_for_node_counts_projects() {
    let t = tree_of(
        "C:\\",
        &[
            (r"Program Files\nodejs\node.exe", 10),
            (r"Program Files\nodejs\node_modules\npm\package.json", 1),
            (r"Users\me\web\package.json", 1),
            (r"Users\me\web\node_modules\left-pad\package.json", 1),
            (r"Users\me\plain\package.json", 1),
        ],
    );
    let l = label_tree(&t, &ctx());
    let read = |_: &Path| None;
    let list = |_: &Path| Vec::new();
    let probe = Probe { path_var: String::new(), java_home: None, registered_python: vec![], npm_global: None, read: &read, list: &list };
    let b = what_breaks(&t, &l, find(&t, r"Program Files\nodejs"), &probe).unwrap();
    assert_eq!(b.tool, "Node.js");
    assert_eq!(b.items.len(), 1, "{:?}", b.items);
    assert!(b.items[0].contains("web") && !b.items[0].contains("plain"));
}

#[test]
fn labels_round_trip_through_the_store_and_refuse_other_trees() {
    let t = sample();
    let mut c = ctx();
    c.installed.push(Installed { name: "Acme".into(), publisher: "A".into(), location: PathBuf::from(r"C:\Program Files\Acme"), uninstall: Some("x".into()), game: false, source: "Windows" });
    let l = label_tree(&t, &c);
    let fp = store::fingerprint(&t);
    let bytes = store::encode(&l, fp, 7);
    let (back, fp2, stamp) = store::decode(&bytes).unwrap();
    assert_eq!((back.clone(), fp2, stamp), (l.clone(), fp, 7));
    assert!(store::decode(&bytes[..bytes.len() - 1]).is_none());
    let mut garbled = bytes.clone();
    garbled[30] = 9;
    assert!(store::decode(&garbled).is_none());

    let dir = std::env::temp_dir().join(format!("lostbyte-labels-{}", std::process::id()));
    let scanned = Path::new("C:\\");
    store::save(&dir, scanned, &l, &t, 7).unwrap();
    assert_eq!(store::load(&dir, scanned, &t, 7), Some(l));
    assert_eq!(store::load(&dir, scanned, &t, 8), None, "program list changed");
    let other = tree_of("C:\\", &[(r"Windows\x", 1)]);
    assert_eq!(store::load(&dir, scanned, &other, 7), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fingerprint_sees_a_rename() {
    let a = tree_of("C:\\", &[(r"x\a.txt", 1), (r"y\b.txt", 2)]);
    let b = tree_of("C:\\", &[(r"x\a.txt", 1), (r"y\c.txt", 2)]);
    assert_ne!(store::fingerprint(&a), store::fingerprint(&b));
    assert_eq!(store::fingerprint(&a), store::fingerprint(&a.clone()));
}

#[test]
fn installed_parsers() {
    use installed::*;
    let e = UninstallEntry {
        display_name: "Acme".into(),
        install_location: r"C:\Program Files\Acme\".into(),
        uninstall_string: "MsiExec.exe /X{1}".into(),
        ..Default::default()
    };
    let i = from_uninstall(&e).unwrap();
    assert_eq!(i.location, PathBuf::from(r"C:\Program Files\Acme"));
    let icon = UninstallEntry { display_name: "B".into(), display_icon: r#""C:\Apps\B\b.exe",0"#.into(), ..Default::default() };
    assert_eq!(from_uninstall(&icon).unwrap().location, PathBuf::from(r"C:\Apps\B"));
    let general = UninstallEntry { display_name: "C".into(), install_location: r"C:\Program Files".into(), ..Default::default() };
    assert!(from_uninstall(&general).is_none());
    let win = UninstallEntry { display_name: "D".into(), install_location: r"C:\Windows\System32\DriverStore\X".into(), ..Default::default() };
    assert!(from_uninstall(&win).is_none());
    assert!(from_uninstall(&UninstallEntry { system_component: true, ..e.clone() }).is_none());

    let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"\n\t\t\"apps\" { \"10\" \"123\" }\n\t}\n}";
    assert_eq!(steam_libraries(vdf), [PathBuf::from(r"C:\Program Files (x86)\Steam"), PathBuf::from(r"D:\SteamLibrary")]);
    let acf = "\"AppState\"\n{\n\"appid\" \"42\"\n\"name\" \"Space Game\"\n\"installdir\" \"Space Game\"\n}";
    assert_eq!(steam_manifest(acf), Some(("42".into(), "Space Game".into(), "Space Game".into())));
    assert_eq!(steam_manifest("\"appid\" \"1\" \"name\" \"x\" \"installdir\" \"..\\\\..\""), None);
    assert_eq!(steam_manifest("\"appid\" \"1\" \"name\" \"x\" \"installdir\" \"..\""), None);
    assert_eq!(steam_manifest("\"appid\" \"1\" \"name\" \"x\" \"installdir\" \".\""), None);

    let item = r#"{ "Note": "\"DisplayName\": \"fake\"", "DisplayName": "Fort \uD83D\uDE00 \"Night\"", "InstallLocation": "C:\\Program Files\\Epic Games\\Fort", "AppName": "f" }"#;
    let g = epic_manifest(item).unwrap();
    assert_eq!(g.name, "Fort 😀 \"Night\"");
    assert_eq!(g.location, PathBuf::from(r"C:\Program Files\Epic Games\Fort"));
    assert!(g.game);
}

#[test]
fn steam_games_from_library_files() {
    let files: HashMap<String, String> = HashMap::from([
        (r"S\steamapps\libraryfolders.vdf".into(), "\"path\" \"L\"".into()),
        (r"L\steamapps\appmanifest_7.acf".into(), "\"appid\" \"7\" \"name\" \"Seven\" \"installdir\" \"seven\"".into()),
    ]);
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\");
    let read = |p: &Path| files.get(&norm(p)).cloned();
    let list = |p: &Path| if norm(p) == r"L\steamapps" { vec!["appmanifest_7.acf".into(), "x.txt".into()] } else { Vec::new() };
    let g = installed::steam_games(Path::new("S"), &read, &list);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].name, "Seven");
    assert_eq!(g[0].uninstall.as_deref(), Some("steam://uninstall/7"));
    assert!(norm(&g[0].location).ends_with(r"steamapps\common\seven"));
}

#[test]
fn labels_store_rejects_tampered_checksum_and_truncated_pairs() {
    let t = tree_of("C:\\", &[(r"Windows\a.dll", 100)]);
    let labels = label_tree(&t, &ctx());
    let mut bytes = store::encode(&labels, store::fingerprint(&t), 99);
    assert!(store::decode(&bytes).is_some());
    // Flip a byte in the payload: checksum catches it.
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x55;
    assert!(store::decode(&bytes).is_none());
    // Truncated stream is rejected before allocation.
    let mut bad = store::encode(&labels, store::fingerprint(&t), 99);
    bad.truncate(32);
    assert!(store::decode(&bad).is_none());

    let fnv = |data: &[u8]| -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in data {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    };
    let sign = |mut body: Vec<u8>| -> Vec<u8> {
        let sum = fnv(&body);
        body.extend_from_slice(&sum.to_le_bytes());
        body
    };
    // Valid checksum with inflated anchor count (na) is rejected before allocating.
    let mut bad_na = Vec::new();
    bad_na.extend_from_slice(b"LSTBLABL");
    bad_na.extend_from_slice(&3u32.to_le_bytes());
    bad_na.extend_from_slice(&1u64.to_le_bytes());
    bad_na.extend_from_slice(&1u64.to_le_bytes());
    bad_na.extend_from_slice(&2u64.to_le_bytes());
    bad_na.extend_from_slice(&[0u8, 0u8]);
    bad_na.extend_from_slice(&0u32.to_le_bytes());
    bad_na.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    assert!(store::decode(&sign(bad_na)).is_none());

    // Valid checksum with inflated owner count (no) is rejected before allocating.
    let mut bad_no = Vec::new();
    bad_no.extend_from_slice(b"LSTBLABL");
    bad_no.extend_from_slice(&3u32.to_le_bytes());
    bad_no.extend_from_slice(&1u64.to_le_bytes());
    bad_no.extend_from_slice(&1u64.to_le_bytes());
    bad_no.extend_from_slice(&2u64.to_le_bytes());
    bad_no.extend_from_slice(&[0u8, 0u8]);
    bad_no.extend_from_slice(&0u32.to_le_bytes());
    bad_no.extend_from_slice(&0u32.to_le_bytes());
    bad_no.extend_from_slice(&((1u32 << 20) + 1).to_le_bytes());
    assert!(store::decode(&sign(bad_no)).is_none());
}

#[cfg(windows)]
#[test]
#[ignore = "reads this PC's registry; run by hand"]
fn reads_this_pc() {
    let apps = installed::read_installed();
    eprintln!("{} installed", apps.len());
    for a in apps.iter().take(20) {
        eprintln!("{} | {} | {:?}", a.name, a.location.display(), a.uninstall);
    }
    eprintln!("stamp {}", installed::installed_stamp());
}
