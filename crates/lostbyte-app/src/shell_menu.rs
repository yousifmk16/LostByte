//! The "Shrink with LostByte" entry in Explorer's right-click menu, for files, folders and a
//! folder's background. Per user (HKCU\Software\Classes), so no administrator rights are needed.
//! On Windows 11 it shows under "Show more options".

pub const CLASSES: &str = r"Software\Classes";
const VERB: &str = "LostByteShrink";
pub const LABEL: &str = "Shrink with LostByte";

/// The `shell` keys the entry goes under, and the placeholder Explorer fills in for each.
const TARGETS: [(&str, &str); 3] = [(r"*\shell", "%1"), (r"Directory\shell", "%1"), (r"Directory\Background\shell", "%V")];

/// (key under `base`, command line) for every place the entry is registered.
pub fn entries(base: &str, exe: &str) -> Vec<(String, String)> {
    TARGETS
        .iter()
        .map(|(shell, arg)| (format!(r"{base}\{shell}\{VERB}"), format!("\"{exe}\" --shrink \"{arg}\"")))
        .collect()
}

/// The path to act on when started as `lostbyte --shrink <path>`.
/// Explorer substitutes `%V` as `D:\` for a drive root, which inside `"%V"` escapes the
/// closing quote and arrives as `D:"`; normalising bare `D:` back to `D:\` fixes it.
pub fn shrink_arg(args: &[String]) -> Option<String> {
    let i = args.iter().position(|a| a == "--shrink")?;
    args.get(i + 1).map(|p| place(p)).filter(|p| !p.is_empty())
}

/// The place to scan when started as `lostbyte <place>`: a folder, or words the picker knows.
pub fn place_arg(args: &[String]) -> Option<String> {
    args.get(1).filter(|a| !a.starts_with("--")).map(|a| place(a)).filter(|p| !p.is_empty())
}

/// A folder from the command line, in full: `..\Photos` means something else after a restart.
fn place(arg: &str) -> String {
    let clean = arg.trim().trim_matches('"');
    let b = clean.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return format!("{clean}\\");
    }
    match std::path::absolute(clean) {
        // Not words like "All drives", nor several places in one.
        Ok(full) if std::path::Path::new(clean).exists() => full.display().to_string(),
        _ => clean.to_string(),
    }
}

#[cfg(windows)]
mod reg {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn err(code: u32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code as i32)
    }

    pub fn set(key: &str, name: Option<&str>, value: &str) -> std::io::Result<()> {
        let mut h: HKEY = std::ptr::null_mut();
        let k = wide(key);
        // SAFETY: pointers are valid NUL-terminated buffers; the handle is closed below.
        unsafe {
            let r = RegCreateKeyExW(HKEY_CURRENT_USER, k.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, std::ptr::null(), &mut h, std::ptr::null_mut());
            if r != ERROR_SUCCESS {
                return Err(err(r));
            }
            let v = wide(value);
            let n = name.map(wide);
            let r = RegSetValueExW(h, n.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32);
            RegCloseKey(h);
            if r != ERROR_SUCCESS {
                return Err(err(r));
            }
        }
        Ok(())
    }

    pub fn exists(key: &str) -> bool {
        let mut h: HKEY = std::ptr::null_mut();
        let k = wide(key);
        // SAFETY: as above.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, k.as_ptr(), 0, KEY_READ, &mut h) == ERROR_SUCCESS {
                RegCloseKey(h);
                return true;
            }
        }
        false
    }

    pub fn delete_tree(key: &str) -> std::io::Result<()> {
        let k = wide(key);
        // SAFETY: as above.
        let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
        if r == ERROR_SUCCESS || r == 2 {
            Ok(())
        } else {
            Err(err(r))
        }
    }
}

#[cfg(windows)]
pub fn install_at(base: &str, exe: &str) -> std::io::Result<()> {
    for (key, command) in entries(base, exe) {
        reg::set(&key, None, LABEL)?;
        reg::set(&key, Some("Icon"), &format!("\"{exe}\",0"))?;
        reg::set(&format!(r"{key}\command"), None, &command)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn uninstall_at(base: &str) -> std::io::Result<()> {
    for (key, _) in entries(base, "") {
        reg::delete_tree(&key)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn installed_at(base: &str) -> bool {
    entries(base, "").iter().all(|(k, _)| reg::exists(&format!(r"{k}\command")))
}

#[cfg(not(windows))]
pub fn install_at(_base: &str, _exe: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("the Explorer menu exists on Windows only"))
}

#[cfg(not(windows))]
pub fn uninstall_at(_base: &str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn installed_at(_base: &str) -> bool {
    false
}

/// Adds or removes the menu entry for this exe.
pub fn set_enabled(on: bool) -> std::io::Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        install_at(CLASSES, &exe.display().to_string())
    } else {
        uninstall_at(CLASSES)
    }
}

pub fn is_enabled() -> bool {
    installed_at(CLASSES)
}

pub fn connect(ui: &crate::AppWindow) {
    use slint::ComponentHandle;
    let prefs = ui.global::<crate::Prefs>();
    prefs.set_explorer_menu(is_enabled());
    let w = ui.as_weak();
    prefs.on_explorer_menu_toggled(move |on| {
        let Some(ui) = w.upgrade() else { return };
        let p = ui.global::<crate::Prefs>();
        let note = match set_enabled(on) {
            Ok(()) => String::new(),
            Err(e) => format!("Could not change the Explorer menu: {e}"),
        };
        p.set_explorer_menu(is_enabled());
        p.set_explorer_menu_note(note.into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_quote_the_exe_and_the_target() {
        let e = entries(r"Software\Classes", r"C:\Apps\LostByte\lostbyte.exe");
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].0, r"Software\Classes\*\shell\LostByteShrink");
        assert_eq!(e[0].1, r#""C:\Apps\LostByte\lostbyte.exe" --shrink "%1""#);
        assert!(e[2].0.contains(r"Directory\Background\shell") && e[2].1.ends_with(r#""%V""#));
    }

    #[test]
    fn reads_the_shrink_argument() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(shrink_arg(&a(&["lostbyte", "--shrink", r"D:\Videos\a.mp4"])).as_deref(), Some(r"D:\Videos\a.mp4"));
        assert_eq!(shrink_arg(&a(&["lostbyte", "--shrink", "D:\""])).as_deref(), Some(r"D:\"));
        assert_eq!(shrink_arg(&a(&["lostbyte", "--shrink", "C:"])).as_deref(), Some(r"C:\"));
        assert_eq!(shrink_arg(&a(&["lostbyte", "--shrink"])), None);
        assert_eq!(shrink_arg(&a(&["lostbyte", r"C:\"])), None);
    }

    #[test]
    fn reads_the_place_to_start_with() {
        let place = |v: &str| place_arg(&["lostbyte".to_string(), v.to_string()]);
        // `lostbyte "Q:\"` arrives like this.
        assert_eq!(place("Q:\"").as_deref(), Some(r"Q:\"));
        assert_eq!(place("D:\\Videos\"").as_deref(), Some(r"D:\Videos"));
        assert_eq!(place("All drives").as_deref(), Some("All drives"));
        assert_eq!(place("C:\\; D:\\").as_deref(), Some("C:\\; D:\\"));
        assert_eq!((place("--auto-resume"), place(""), place("\"")), (None, None, None));
        // Tests start in this crate's folder.
        let here = std::env::current_dir().unwrap();
        assert_eq!(place("src").map(std::path::PathBuf::from), Some(here.join("src")));
        assert_eq!(place("..").map(std::path::PathBuf::from), here.parent().map(Into::into));
    }

    #[cfg(windows)]
    #[test]
    fn installs_and_removes_under_a_test_key() {
        let base = format!(r"Software\LostByteTest{}\Classes", std::process::id());
        install_at(&base, r"C:\x\lostbyte.exe").unwrap();
        assert!(installed_at(&base));
        uninstall_at(&base).unwrap();
        assert!(!installed_at(&base));
        reg::delete_tree(base.trim_end_matches(r"\Classes")).unwrap();
    }
}
