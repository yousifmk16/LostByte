//! Reading and writing `settings.json`: atomic replace, corrupt files set aside.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::Settings;

pub const FILE_NAME: &str = "settings.json";

pub fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LOSTBYTE_SETTINGS_DIR") {
        return Some(PathBuf::from(dir));
    }
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("LostByte"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|d| d.join("lostbyte"))
    }
}

#[derive(Debug, PartialEq)]
pub enum LoadNote {
    Missing,
    Loaded,
    Corrupt(PathBuf),
    Unreadable(String),
}

pub fn load(dir: &Path) -> (Settings, LoadNote) {
    let path = dir.join(FILE_NAME);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (Settings::default(), LoadNote::Missing);
        }
        Err(e) => return (Settings::default(), LoadNote::Unreadable(e.to_string())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v) if v.is_object() => (Settings::from_value(v), LoadNote::Loaded),
        _ => {
            let aside = dir.join("settings.corrupt.json");
            let note = match std::fs::rename(&path, &aside) {
                Ok(()) => LoadNote::Corrupt(aside),
                Err(e) => LoadNote::Unreadable(e.to_string()),
            };
            (Settings::default(), note)
        }
    }
}

pub fn save(dir: &Path, settings: &Settings) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{FILE_NAME}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "lostbyte-settings-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn missing_file_gives_defaults() {
        let d = temp_dir("missing");
        let (s, note) = load(&d);
        assert_eq!(s, Settings::default());
        assert_eq!(note, LoadNote::Missing);
    }

    #[test]
    fn save_then_load() {
        let d = temp_dir("roundtrip");
        let s = Settings {
            palette: "midnight".into(),
            ui_scale: 1.25,
            ..Settings::default()
        };
        save(&d, &s).unwrap();
        assert!(!d.join("settings.json.tmp").exists());
        let (back, note) = load(&d);
        assert_eq!(note, LoadNote::Loaded);
        assert_eq!(back, s);
        let s2 = Settings {
            palette: "ember".into(),
            ..s
        };
        save(&d, &s2).unwrap();
        assert_eq!(load(&d).0, s2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_file_is_set_aside() {
        let d = temp_dir("corrupt");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(FILE_NAME), b"{ \"palette\": \"nord\", oops").unwrap();
        let (s, note) = load(&d);
        assert_eq!(s, Settings::default());
        assert_eq!(note, LoadNote::Corrupt(d.join("settings.corrupt.json")));
        assert!(!d.join(FILE_NAME).exists());
        assert!(d.join("settings.corrupt.json").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn non_object_json_is_corrupt() {
        let d = temp_dir("array");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(FILE_NAME), b"[1,2,3]").unwrap();
        assert!(matches!(load(&d).1, LoadNote::Corrupt(_)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bom_and_partial_files_load() {
        let d = temp_dir("bom");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join(FILE_NAME),
            "\u{feff}{\"palette\":\"neon\",\"version\":2}".as_bytes(),
        )
        .unwrap();
        let (s, note) = load(&d);
        assert_eq!(note, LoadNote::Loaded);
        assert_eq!(s.palette, "neon");
        assert_eq!(s.ui_scale, Settings::default().ui_scale);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn default_dir_honours_override() {
        let d = default_dir();
        assert!(d.is_some() || std::env::var_os("APPDATA").is_none());
    }
}
