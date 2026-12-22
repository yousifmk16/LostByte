//! Installed programs and games: the Windows Uninstall list (machine and user) and the Steam
//! and Epic Games libraries. The parsers work everywhere; reading them is Windows only.

use std::path::{Path, PathBuf};

/// One installed program or game with its own folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub name: String,
    pub publisher: String,
    pub location: PathBuf,
    /// The uninstall command line, or a `steam://uninstall/<id>` link.
    pub uninstall: Option<String>,
    pub game: bool,
    pub source: &'static str,
}

/// Values of one Uninstall registry entry.
#[derive(Debug, Clone, Default)]
pub struct UninstallEntry {
    pub display_name: String,
    pub publisher: String,
    pub install_location: String,
    pub display_icon: String,
    pub uninstall_string: String,
    pub system_component: bool,
    pub has_parent: bool,
}

/// Folders too general to belong to one program (a program that names one of these as its
/// home is ignored, or it would claim everything inside).
fn too_general(path: &Path) -> bool {
    let comps = super::rules::components(&path.to_string_lossy());
    if comps.len() < 2 {
        return true;
    }
    let last = comps.last().map(String::as_str).unwrap_or("");
    const GENERAL: &[&str] = &[
        "program files", "program files (x86)", "programdata", "windows", "system32", "syswow64", "appdata", "local",
        "roaming", "programs", "users", "common files", "installer", "package cache", "temp", "steamapps", "common",
        "microsoft", "windowsapps",
    ];
    GENERAL.contains(&last) || comps[1] == "windows"
}

/// Turns one Uninstall entry into an [`Installed`], or `None` when it is hidden, an update, or
/// has no folder of its own. The folder is `InstallLocation`, or else the folder of
/// `DisplayIcon` (a path, maybe followed by `,0`).
pub fn from_uninstall(e: &UninstallEntry) -> Option<Installed> {
    let name = e.display_name.trim();
    if name.is_empty() || e.system_component || e.has_parent {
        return None;
    }
    let loc = e.install_location.trim().trim_matches('"').trim_end_matches(['\\', '/']);
    let location = if !loc.is_empty() {
        PathBuf::from(loc)
    } else {
        let icon = e.display_icon.trim().trim_matches('"');
        let icon = icon.rsplit_once(',').filter(|(_, n)| n.trim().parse::<i32>().is_ok()).map_or(icon, |(p, _)| p);
        let icon = icon.trim().trim_matches('"');
        if !icon.to_lowercase().ends_with(".exe") {
            return None;
        }
        Path::new(icon).parent()?.to_path_buf()
    };
    if !location.is_absolute() && !location.to_string_lossy().contains(":\\") || too_general(&location) {
        return None;
    }
    let un = e.uninstall_string.trim();
    Some(Installed {
        name: name.to_string(),
        publisher: e.publisher.trim().to_string(),
        location,
        uninstall: (!un.is_empty()).then(|| un.to_string()),
        game: false,
        source: "Windows",
    })
}

/// Reads the quoted tokens of a Valve KeyValues (`.vdf` / `.acf`) file as (key, value) pairs,
/// ignoring nesting. `\\` and `\"` are unescaped.
pub fn vdf_pairs(text: &str) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(o) => s.push(o),
                            None => break,
                        },
                        '"' => break,
                        o => s.push(o),
                    }
                }
                tokens.push(Some(s));
            }
            '{' | '}' => tokens.push(None),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < tokens.len() {
        if let (Some(k), Some(v)) = (&tokens[i], &tokens[i + 1]) {
            out.push((k.clone(), v.clone()));
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

/// Library folders listed in Steam's `libraryfolders.vdf`.
pub fn steam_libraries(text: &str) -> Vec<PathBuf> {
    vdf_pairs(text).into_iter().filter(|(k, _)| k.eq_ignore_ascii_case("path")).map(|(_, v)| PathBuf::from(v)).collect()
}

/// (app id, name, install folder name) from one `appmanifest_<id>.acf`.
pub fn steam_manifest(text: &str) -> Option<(String, String, String)> {
    let pairs = vdf_pairs(text);
    let get = |key: &str| pairs.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone());
    Some((
        get("appid")?,
        get("name")?,
        get("installdir").filter(|d| !d.is_empty() && d != "." && d != ".." && !d.contains(['\\', '/']))?,
    ))
}

/// One string field of a flat JSON object, unescaped. Enough for Epic's `.item` manifests.
pub fn json_string(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut offset = 0;
    let rest = loop {
        let rel = text[offset..].find(&pat)?;
        let start = offset + rel;
        let before = text[..start].trim_end();
        let after_key = &text[start + pat.len()..];
        let is_key_pos = before.is_empty() || before.ends_with(['{', ',']);
        if is_key_pos
            && let Some(val) = after_key.trim_start().strip_prefix(':').and_then(|s| s.trim_start().strip_prefix('"'))
        {
            break val;
        }
        offset = start + pat.len();
    };
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        if chars.next() != Some('\\') || chars.next() != Some('u') {
                            return None;
                        }
                        let low_hex: String = chars.by_ref().take(4).collect();
                        let low = u32::from_str_radix(&low_hex, 16).ok()?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return None;
                        }
                        let cp = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                        out.push(char::from_u32(cp)?);
                    } else {
                        out.push(char::from_u32(code)?);
                    }
                }
                o => out.push(o),
            },
            o => out.push(o),
        }
    }
    None
}

/// A game from one Epic Games manifest.
pub fn epic_manifest(text: &str) -> Option<Installed> {
    let name = json_string(text, "DisplayName")?;
    let loc = json_string(text, "InstallLocation")?;
    let location = PathBuf::from(loc.trim_end_matches(['\\', '/']));
    if name.trim().is_empty() || too_general(&location) {
        return None;
    }
    Some(Installed { name, publisher: String::new(), location, uninstall: None, game: true, source: "Epic Games" })
}

/// The games of the Steam install at `steam` (the folder holding `steam.exe`).
pub fn steam_games(steam: &Path, read: &dyn Fn(&Path) -> Option<String>, list: &dyn Fn(&Path) -> Vec<String>) -> Vec<Installed> {
    let mut libs = vec![steam.to_path_buf()];
    if let Some(text) = read(&steam.join("steamapps").join("libraryfolders.vdf")) {
        for l in steam_libraries(&text) {
            if !libs.iter().any(|x| x.to_string_lossy().eq_ignore_ascii_case(&l.to_string_lossy())) {
                libs.push(l);
            }
        }
    }
    let mut out = Vec::new();
    for lib in libs {
        let apps = lib.join("steamapps");
        for f in list(&apps) {
            let lower = f.to_lowercase();
            if !(lower.starts_with("appmanifest_") && lower.ends_with(".acf")) {
                continue;
            }
            let Some((id, name, dir)) = read(&apps.join(&f)).as_deref().and_then(steam_manifest) else { continue };
            out.push(Installed {
                name,
                publisher: String::new(),
                location: apps.join("common").join(dir),
                uninstall: Some(format!("steam://uninstall/{id}")),
                game: true,
                source: "Steam",
            });
        }
    }
    out
}

/// Everything installed on this PC: Windows' list first, then the launchers' games (a game
/// listed by both keeps the launcher's entry, which knows it is a game).
pub fn read_installed() -> Vec<Installed> {
    let read = |p: &Path| -> Option<String> {
        let m = std::fs::metadata(p).ok()?;
        if m.len() > 4 << 20 {
            return None;
        }
        std::fs::read_to_string(p).ok()
    };
    let list = |p: &Path| -> Vec<String> {
        std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    };
    let mut games = Vec::new();
    if let Some(steam) = sys::steam_path() {
        games.extend(steam_games(&steam, &read, &list));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        let dir = PathBuf::from(pd).join("Epic").join("EpicGamesLauncher").join("Data").join("Manifests");
        for f in list(&dir) {
            if f.to_lowercase().ends_with(".item")
                && let Some(g) = read(&dir.join(&f)).as_deref().and_then(epic_manifest)
            {
                games.push(g);
            }
        }
    }
    let same = |a: &Path, b: &Path| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy());
    let mut out: Vec<Installed> =
        sys::uninstall_entries().iter().filter_map(from_uninstall).filter(|p| !games.iter().any(|g| same(&g.location, &p.location))).collect();
    out.extend(games);
    out
}

/// When the lists [`read_installed`] reads last changed (newest registry key write or launcher
/// file), so saved labels can tell they are out of date. 0 when unknown.
pub fn installed_stamp() -> u64 {
    let mut stamp = sys::uninstall_stamp();
    let mut file = |p: PathBuf| {
        if let Ok(t) = std::fs::metadata(&p).and_then(|m| m.modified())
            && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
        {
            stamp = stamp.max(d.as_secs());
        }
    };
    if let Some(steam) = sys::steam_path() {
        let apps = steam.join("steamapps");
        let vdf = apps.join("libraryfolders.vdf");
        file(apps);
        if std::fs::metadata(&vdf).is_ok_and(|m| m.len() <= 4 << 20)
            && let Ok(text) = std::fs::read_to_string(&vdf)
        {
            for lib in steam_libraries(&text) {
                file(lib.join("steamapps"));
            }
        }
        file(vdf);
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        file(PathBuf::from(pd).join("Epic").join("EpicGamesLauncher").join("Data").join("Manifests"));
    }
    stamp
}

/// Steam's own folder (from `HKCU\Software\Valve\Steam`), if Steam is installed.
pub fn steam_dir() -> Option<PathBuf> {
    sys::steam_path()
}

/// Folders Windows has Python registered at (`Software\Python\PythonCore\*\InstallPath`).
pub fn registered_python() -> Vec<PathBuf> {
    sys::registered_python()
}

#[cfg(windows)]
mod sys {
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FILETIME};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW,
    };

    use super::UninstallEntry;

    const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegOpenKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open(root: HKEY, path: &str, flags: u32) -> Option<Key> {
        let mut h: HKEY = std::ptr::null_mut();
        let p = wide(path);
        // SAFETY: valid NUL-terminated path and out pointer.
        (unsafe { RegOpenKeyExW(root, p.as_ptr(), 0, KEY_READ | flags, &mut h) } == ERROR_SUCCESS).then_some(Key(h))
    }

    fn subkeys(k: &Key) -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = [0u16; 512];
        for i in 0.. {
            let mut len = buf.len() as u32;
            // SAFETY: buffer and its length are valid; other out pointers may be null.
            let r = unsafe {
                RegEnumKeyExW(k.0, i, buf.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
            };
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        out
    }

    fn string(k: &Key, name: &str) -> String {
        let n = wide(name);
        let mut ty = 0u32;
        let mut len = 0u32;
        // SAFETY: first call asks only for the size.
        if unsafe { RegQueryValueExW(k.0, n.as_ptr(), std::ptr::null(), &mut ty, std::ptr::null_mut(), &mut len) } != ERROR_SUCCESS
            || !(ty == REG_SZ || ty == REG_EXPAND_SZ)
            || len == 0
            || len > 64 * 1024
        {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        // SAFETY: the buffer holds `len` bytes.
        if unsafe { RegQueryValueExW(k.0, n.as_ptr(), std::ptr::null(), &mut ty, buf.as_mut_ptr().cast(), &mut len) } != ERROR_SUCCESS {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        if ty == REG_EXPAND_SZ { expand(&s) } else { s }
    }

    fn dword(k: &Key, name: &str) -> Option<u32> {
        let n = wide(name);
        let (mut ty, mut v, mut len) = (0u32, 0u32, 4u32);
        // SAFETY: a 4-byte buffer for a DWORD.
        let r = unsafe { RegQueryValueExW(k.0, n.as_ptr(), std::ptr::null(), &mut ty, (&mut v as *mut u32).cast(), &mut len) };
        (r == ERROR_SUCCESS && ty == REG_DWORD).then_some(v)
    }

    fn expand(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(a) = rest.find('%') {
            out.push_str(&rest[..a]);
            let after = &rest[a + 1..];
            match after.find('%') {
                Some(b) => {
                    let var = &after[..b];
                    match std::env::var(var) {
                        Ok(v) => out.push_str(&v),
                        Err(_) => {
                            out.push('%');
                            out.push_str(var);
                            out.push('%');
                        }
                    }
                    rest = &after[b + 1..];
                }
                None => {
                    out.push('%');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }

    fn views() -> [(HKEY, u32); 3] {
        [(HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY), (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY), (HKEY_CURRENT_USER, 0)]
    }

    pub fn uninstall_entries() -> Vec<UninstallEntry> {
        let mut out = Vec::new();
        for (root, flags) in views() {
            let Some(k) = open(root, UNINSTALL, flags) else { continue };
            for sub in subkeys(&k) {
                let Some(s) = open(k.0, &sub, flags) else { continue };
                out.push(UninstallEntry {
                    display_name: string(&s, "DisplayName"),
                    publisher: string(&s, "Publisher"),
                    install_location: string(&s, "InstallLocation"),
                    display_icon: string(&s, "DisplayIcon"),
                    uninstall_string: string(&s, "UninstallString"),
                    system_component: dword(&s, "SystemComponent") == Some(1),
                    has_parent: !string(&s, "ParentKeyName").is_empty(),
                });
            }
        }
        out
    }

    pub fn uninstall_stamp() -> u64 {
        let mut best = 0u64;
        for (root, flags) in views() {
            let Some(k) = open(root, UNINSTALL, flags) else { continue };
            let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            // SAFETY: only the last-write time is asked for.
            let r = unsafe {
                RegQueryInfoKeyW(
                    k.0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut ft,
                )
            };
            if r == ERROR_SUCCESS {
                let t = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
                best = best.max((t / 10_000_000).saturating_sub(11_644_473_600));
            }
        }
        best
    }

    pub fn steam_path() -> Option<PathBuf> {
        let k = open(HKEY_CURRENT_USER, r"Software\Valve\Steam", 0)?;
        let p = string(&k, "SteamPath");
        (!p.is_empty()).then(|| PathBuf::from(p.replace('/', "\\")))
    }

    pub fn registered_python() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for (root, flags) in views() {
            let Some(core) = open(root, r"Software\Python\PythonCore", flags) else { continue };
            for v in subkeys(&core) {
                if let Some(ip) = open(core.0, &format!(r"{v}\InstallPath"), flags) {
                    let p = string(&ip, "");
                    if !p.is_empty() {
                        out.push(PathBuf::from(p.trim_end_matches('\\')));
                    }
                }
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod sys {
    use std::path::PathBuf;

    pub fn uninstall_entries() -> Vec<super::UninstallEntry> {
        Vec::new()
    }
    pub fn uninstall_stamp() -> u64 {
        0
    }
    pub fn steam_path() -> Option<PathBuf> {
        None
    }
    pub fn registered_python() -> Vec<PathBuf> {
        Vec::new()
    }
}
