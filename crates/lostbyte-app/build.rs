fn main() {
    // Fluent is Slint's Windows 11 style.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI failed to compile");

    println!("cargo:rerun-if-changed=assets/lostbyte.ico");
    println!("cargo:rerun-if-changed=assets/lostbyte.rc");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let release = std::env::var("PROFILE").as_deref() == Ok("release");

    if target_os == "windows" {
        embed_windows_icon(&target_env);
        if release && target_env == "msvc" {
            println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:WINDOWS");
            println!("cargo:rustc-link-arg-bins=/ENTRY:mainCRTStartup");
            // Release builds always run as administrator: Windows asks once at start, so scans read
            // the volume directly (fast) and protected folders can be cleaned. Debug builds and tests
            // stay unelevated so they run from any shell.
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'");
        } else if release && target_env == "gnu" {
            println!("cargo:rustc-link-arg-bins=-mwindows");
        }
    }
}

fn embed_windows_icon(target_env: &str) {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let rc = Path::new("assets/lostbyte.rc");
    if !rc.is_file() {
        return;
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    if target_env == "msvc" {
        let Some(rc_exe) = find_rc_exe() else {
            println!("cargo:warning=rc.exe not found; Windows exe icon was not embedded");
            return;
        };
        let res = out_dir.join("lostbyte.res");
        let ok = Command::new(rc_exe)
            .args(["/nologo", "/fo"])
            .arg(&res)
            .arg(rc)
            .status()
            .is_ok_and(|s| s.success());
        if ok && res.is_file() {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        } else {
            println!("cargo:warning=failed to compile assets/lostbyte.rc; Windows exe icon was not embedded");
        }
    } else if target_env == "gnu" {
        let obj = out_dir.join("lostbyte_icon.o");
        let ok = Command::new("windres")
            .arg(rc)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj)
            .status()
            .is_ok_and(|s| s.success());
        if ok && obj.is_file() {
            println!("cargo:rustc-link-arg-bins={}", obj.display());
        } else {
            println!("cargo:warning=failed to compile assets/lostbyte.rc with windres; Windows exe icon was not embedded");
        }
    }
}

fn find_rc_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if std::process::Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(kits)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for dir in versions.into_iter().rev() {
        let cand = dir.join("x64").join("rc.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}
