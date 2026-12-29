//! Non-disruptive in-app updater.
//!
//! Checks GitHub Releases via Windows' built-in `curl.exe`, downloads and verifies the
//! matching release asset against `SHA256SUMS.txt` in `%LOCALAPPDATA%\LostByte\pending-update\`,
//! and never interrupts an active shrink run unless the user clicks "Stop, update & resume now".
//! When applying, a detached PowerShell helper waits for this process to exit (releasing
//! `run.lock`), swaps the binary/folder cleanly, and relaunches with `--auto-resume` when needed.

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Timer, TimerMode, Weak};

use crate::{AppWindow, UpdateState};

const RELEASES_API_URL: &str = "https://api.github.com/repos/yousifmk16/LostByte/releases/latest";
const UPDATE_URL_ENV: &str = "LOSTBYTE_UPDATE_URL";
const NO_UPDATE_CHECK_ENV: &str = "LOSTBYTE_NO_UPDATE_CHECK";
const PENDING_DIR: &str = "pending-update";
const READY_MANIFEST: &str = "ready.json";
const ASSET_PORTABLE: &str = "LostByte.zip";
const ASSET_STANDALONE: &str = "lostbyte-standalone.exe";
const ASSET_SUMS: &str = "SHA256SUMS.txt";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    PortableDir { dir: PathBuf, exe: PathBuf },
    Standalone { exe: PathBuf },
}

impl InstallKind {
    pub fn asset_name(&self) -> &'static str {
        match self {
            InstallKind::PortableDir { .. } => ASSET_PORTABLE,
            InstallKind::Standalone { .. } => ASSET_STANDALONE,
        }
    }
}

/// Detects whether LostByte is running from an extracted portable folder (with `ffmpeg\ffmpeg.exe`)
/// or as the standalone executable. The ZIP brings a `lostbyte.exe`, so under any other name only
/// the program itself can be updated, also with an `ffmpeg` folder beside it.
pub fn detect_install_kind(exe: &Path) -> InstallKind {
    if let Some(dir) = exe.parent()
        && exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case("lostbyte.exe"))
        && dir.join("ffmpeg").join("ffmpeg.exe").is_file()
    {
        return InstallKind::PortableDir {
            dir: dir.to_path_buf(),
            exe: exe.to_path_buf(),
        };
    }
    InstallKind::Standalone { exe: exe.to_path_buf() }
}

/// Parses a semantic version like `"v0.1.1"` or `"0.1.2-beta"` into `(major, minor, patch)`.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Returns `true` when `remote` is strictly newer than `current`.
pub fn is_newer(remote: &str, current: &str) -> bool {
    match (parse_version(remote), parse_version(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

/// Parses the lowercase SHA-256 hex digest for `filename` from a `SHA256SUMS.txt` file.
pub fn parse_sha256sums(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut iter = line.split_whitespace();
        let hash = iter.next()?;
        let name = iter.next()?.trim_start_matches('*');
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && name.eq_ignore_ascii_case(filename) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Streaming FIPS 180-4 SHA-256 digest of a file, formatted as 64 lowercase hex characters.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub html_url: String,
    pub asset_name: String,
    pub asset_url: String,
    pub sums_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdate {
    pub version: String,
    pub asset_name: String,
    pub payload_path: PathBuf,
    pub sha256: String,
}

pub fn staging_dir() -> PathBuf {
    let journal = crate::shrink_view::journal_path();
    journal.parent().map_or_else(|| PathBuf::from(PENDING_DIR), |d| d.join(PENDING_DIR))
}

/// Loads a previously staged update from `dir`, removing stale updates (`version <= current_version`).
pub fn load_staged_update_in(dir: &Path, current_version: &str) -> Option<StagedUpdate> {
    let manifest_path = dir.join(READY_MANIFEST);
    let data = fs::read(&manifest_path).ok()?;
    let staged: StagedUpdate = serde_json::from_slice(&data).ok()?;
    if !is_newer(&staged.version, current_version) {
        let _ = fs::remove_dir_all(dir);
        return None;
    }
    if !staged.payload_path.is_file() {
        let _ = fs::remove_file(&manifest_path);
        return None;
    }
    Some(staged)
}

pub fn load_staged_update(current_version: &str) -> Option<StagedUpdate> {
    let asset = std::env::current_exe().ok().map(|p| detect_install_kind(&p).asset_name());
    // The ZIP and the standalone exe share this folder, and neither can use the other's download.
    load_staged_update_in(&staging_dir(), current_version).filter(|s| asset == Some(s.asset_name.as_str()))
}

/// Where the update script says what went wrong when the new version is not in place.
fn failure_note() -> PathBuf {
    staging_dir().with_file_name("update-failed.txt")
}

/// The reason of [`failure_note`], once.
fn take_failure(note: &Path) -> Option<String> {
    let text = fs::read_to_string(note).ok()?;
    let _ = fs::remove_file(note);
    Some(text.trim_start_matches('\u{FEFF}').trim().to_string())
}

fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn api_url() -> String {
    std::env::var(UPDATE_URL_ENV).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| RELEASES_API_URL.to_string())
}

fn curl_cmd() -> Command {
    let mut cmd = Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn fetch_latest_release(asset_name: &str) -> Result<Option<ReleaseInfo>, String> {
    let url = api_url();
    let ua = format!("LostByte/{}", current_version());
    let out = curl_cmd()
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "25",
            "-H",
            &format!("User-Agent: {ua}"),
            "-H",
            "Accept: application/vnd.github+json",
            &url,
        ])
        .output()
        .map_err(|e| format!("Could not run curl.exe: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { format!("Update check failed ({})", out.status) } else { err });
    }
    let val: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("Invalid update response: {e}"))?;
    let tag = val.get("tag_name").and_then(serde_json::Value::as_str).unwrap_or("");
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if !is_newer(&version, current_version()) {
        return Ok(None);
    }
    let html_url = val.get("html_url").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    let assets = val.get("assets").and_then(serde_json::Value::as_array).ok_or("Release has no assets")?;
    let find_asset = |name: &str| {
        assets.iter().find_map(|a| {
            let n = a.get("name").and_then(serde_json::Value::as_str)?;
            if n.eq_ignore_ascii_case(name) {
                a.get("browser_download_url").and_then(serde_json::Value::as_str).map(str::to_string)
            } else {
                None
            }
        })
    };
    let asset_url = find_asset(asset_name).ok_or_else(|| format!("Release v{version} is missing {asset_name}"))?;
    let sums_url = find_asset(ASSET_SUMS).ok_or_else(|| format!("Release v{version} is missing {ASSET_SUMS}"))?;
    Ok(Some(ReleaseInfo {
        version,
        html_url,
        asset_name: asset_name.to_string(),
        asset_url,
        sums_url,
    }))
}

fn download_and_stage(release: &ReleaseInfo) -> Result<StagedUpdate, String> {
    let dir = staging_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create update folder: {e}"))?;

    let sums_out = curl_cmd()
        .args(["-fsSL", "--connect-timeout", "10", "--max-time", "30", &release.sums_url])
        .output()
        .map_err(|e| format!("Could not download {ASSET_SUMS}: {e}"))?;
    if !sums_out.status.success() {
        return Err(format!("Could not download {ASSET_SUMS}"));
    }
    let sums_text = String::from_utf8_lossy(&sums_out.stdout);
    let expected = parse_sha256sums(&sums_text, &release.asset_name)
        .ok_or_else(|| format!("{ASSET_SUMS} does not list {}", release.asset_name))?;

    let final_path = dir.join(&release.asset_name);
    let part_path = dir.join(format!("{}.part", release.asset_name));
    let _ = fs::remove_file(&part_path);

    let dl = curl_cmd()
        .args([
            "-fsSL",
            "--connect-timeout",
            "15",
            // The ZIP is large: as long as it takes, unless almost nothing arrives for a minute.
            "--speed-limit",
            "1000",
            "--speed-time",
            "60",
            "-o",
            &part_path.to_string_lossy(),
            &release.asset_url,
        ])
        .output()
        .map_err(|e| format!("Could not download {}: {e}", release.asset_name))?;
    if !dl.status.success() {
        let _ = fs::remove_file(&part_path);
        let err = String::from_utf8_lossy(&dl.stderr).trim().to_string();
        return Err(if err.is_empty() { "Download failed".into() } else { err });
    }

    let actual = sha256_file(&part_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("Could not verify downloaded file: {e}")
    })?;
    if actual != expected {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded update failed SHA-256 verification and was discarded.".into());
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("Could not save staged update: {e}")
    })?;

    let staged = StagedUpdate {
        version: release.version.clone(),
        asset_name: release.asset_name.clone(),
        payload_path: final_path,
        sha256: actual,
    };
    let json = serde_json::to_vec_pretty(&staged).map_err(|e| e.to_string())?;
    fs::write(dir.join(READY_MANIFEST), json).map_err(|e| format!("Could not write update manifest: {e}"))?;
    Ok(staged)
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Saves a script for Windows PowerShell 5.1, which reads a file without a byte order mark in
/// the system's legacy code page and so breaks every path with non-English letters.
fn write_script(path: &Path, script: &str) -> std::io::Result<()> {
    fs::write(path, format!("\u{FEFF}{script}"))
}

/// Swaps the files in `$swaps` (from, to) and puts all of them back if one can't be swapped, so
/// that there is never a mix of two versions. If the PC goes off in the middle, the old program
/// still starts, because it is the last to go, and offers the same download again. Plain .NET calls take every path as it is, also
/// with `[` in it.
const SWAP: &str = r#"
    foreach ($s in $swaps) {
        $null = [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($s.to))
        # A try that was cut off can have left the file under its other name only.
        if (-not [IO.File]::Exists($s.to)) {
            $left = @(Get-Left $s '.lostbyte-old-*')
            if ($left) { [IO.File]::Move($left[0], $s.to) }
        }
        [IO.File]::Copy($s.from, $s.to + $new, $true)
    }
    # All new files are there: what an earlier try left can go, and from here on only names change.
    foreach ($s in $swaps) {
        foreach ($f in @(Get-Left $s '.lostbyte-???-*')) { if (-not $f.EndsWith($new)) { try { [IO.File]::Delete($f) } catch {} } }
    }
    $why = $null
    for ($i = 0; $i -lt $tries -and -not $mixed; $i++) {
        $done = @()
        try {
            foreach ($s in $swaps) {
                $done = @($s) + $done
                if ([IO.File]::Exists($s.to)) { [IO.File]::Move($s.to, $s.to + $old) }
                [IO.File]::Move($s.to + $new, $s.to)
            }
            $why = $null
            break
        } catch {
            $why = $_.Exception.GetBaseException().Message
            # Each file goes back on its own. One that is held, by a virus scanner say, is tried again.
            for ($k = 0; $k -lt $tries -and $done; $k++) {
                if ($k) { Start-Sleep -Milliseconds 500 }
                $done = @(foreach ($s in $done) {
                    try {
                        if ([IO.File]::Exists($s.to) -and -not [IO.File]::Exists($s.to + $new)) { [IO.File]::Move($s.to, $s.to + $new) }
                        if ([IO.File]::Exists($s.to + $old)) { [IO.File]::Move($s.to + $old, $s.to) }
                    } catch { $s }
                })
            }
            $mixed = $done.Count -gt 0
            Start-Sleep -Milliseconds 500
        }
    }
    if ($why) { throw $why }
"#;

/// The script that puts `staged` in place of `kind` once process `pid` is gone, and then runs
/// `relaunch`. What went wrong is written to `note`.
fn swap_script(kind: &InstallKind, staged: &StagedUpdate, dir: &Path, note: &Path, pid: u32, tries: u32, relaunch: &str) -> String {
    let q = |p: &Path| ps_quote(&p.to_string_lossy());
    let list = match kind {
        InstallKind::Standalone { exe } => format!("$swaps = @(@{{ from = $payload; to = {} }})", q(exe)),
        InstallKind::PortableDir { dir: install, .. } => format!(
            r#"$src = {extract}
    if ([IO.Directory]::Exists($src)) {{ [IO.Directory]::Delete($src, $true) }}
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory($payload, $src)
    $entries = @(Get-ChildItem -LiteralPath $src -Force)
    if ($entries.Count -eq 1 -and $entries[0].PSIsContainer) {{ $src = $entries[0].FullName }}
    if (-not [IO.File]::Exists("$src\lostbyte.exe")) {{ throw 'The download holds no lostbyte.exe.' }}
    $swaps = @(Get-ChildItem -LiteralPath $src -Recurse -Force -File | Sort-Object {{ $_.FullName -eq "$src\lostbyte.exe" }}, {{ $_.FullName }} | ForEach-Object {{
        @{{ from = $_.FullName; to = {install} + $_.FullName.Substring($src.Length) }}
    }})"#,
            extract = q(&dir.join("extract")),
            install = q(install),
        ),
    };
    format!(
        r#"$ErrorActionPreference = 'Stop'
$payload = {payload}
$new = '.lostbyte-new-{pid}'
$old = '.lostbyte-old-{pid}'
$tries = {tries}
$swaps = @()
$mixed = $false
function Get-Left($s, $end) {{ [IO.Directory]::GetFiles([IO.Path]::GetDirectoryName($s.to), [IO.Path]::GetFileName($s.to) + $end) }}
try {{ Wait-Process -Id {pid} -Timeout 30 -ErrorAction SilentlyContinue }} catch {{}}
Start-Sleep -Milliseconds 250
try {{
    # The download can have waited here for days.
    # Not with Get-FileHash: it is missing when LostByte was started from PowerShell 7.
    $file = [IO.File]::OpenRead($payload)
    try {{ $sum = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($file)).Replace('-', '') }} finally {{ $file.Dispose() }}
    if ($sum -ne '{sha}') {{ throw 'The download changed after it was checked.' }}
    {list}
{SWAP}
    foreach ($s in $swaps) {{ try {{ [IO.File]::Delete($s.to + $old) }} catch {{}} }}
}} catch {{
    $why = $_.Exception.GetBaseException().Message
    if ($mixed) {{
        $said = 'The update was not finished, and some files are from another version. Install it again, or download LostByte by hand.'
        # Whatever happens, there is a program to start.
        foreach ($end in $old, $new) {{
            if (-not [IO.File]::Exists({exe})) {{ try {{ [IO.File]::Copy({exe} + $end, {exe}) }} catch {{}} }}
        }}
    }} else {{
        $said = 'The new version could not be put in place, so the old one was kept.'
    }}
    foreach ($s in $swaps) {{ try {{ [IO.File]::Delete($s.to + $new) }} catch {{}} }}
    [IO.File]::WriteAllText({note}, "$said $why")
}} finally {{
    # After an unfinished one the download stays, so that the next start can offer it again.
    $gone = if ($mixed) {{ {extract} }} else {{ {stage} }}
    Remove-Item -LiteralPath $gone -Recurse -Force -ErrorAction SilentlyContinue
    {relaunch}
}}
"#,
        payload = q(&staged.payload_path),
        sha = staged.sha256,
        note = q(note),
        stage = q(dir),
        extract = q(&dir.join("extract")),
        exe = q(match kind {
            InstallKind::Standalone { exe } | InstallKind::PortableDir { exe, .. } => exe,
        }),
    )
}

fn spawn_apply_and_exit(staged: &StagedUpdate, auto_resume: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Could not locate current executable: {e}"))?;
    let kind = detect_install_kind(&exe);
    let dir = staging_dir();
    let script_path = dir.join("apply-update.ps1");
    let exe_q = ps_quote(&exe.to_string_lossy());
    let relaunch = if auto_resume {
        format!("Start-Process -FilePath {exe_q} -ArgumentList '--auto-resume'")
    } else {
        format!("Start-Process -FilePath {exe_q}")
    };
    let script = swap_script(&kind, staged, &dir, &failure_note(), std::process::id(), 40, &relaunch);

    fs::create_dir_all(&dir).map_err(|e| format!("Could not prepare updater folder: {e}"))?;
    write_script(&script_path, &script).map_err(|e| format!("Could not write updater script: {e}"))?;

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-WindowStyle",
        "Hidden",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        &script_path.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| format!("Could not start updater helper: {e}"))?;
    let _ = slint::quit_event_loop();
    Ok(())
}

// ---------------------------------------------------------------------------------------
// UI Controller

#[derive(Debug, Clone)]
enum Phase {
    Idle,
    Checking,
    UpToDate,
    Available(ReleaseInfo),
    Downloading(String),
    Ready(StagedUpdate),
    StoppingToApply(StagedUpdate),
    Error(String),
}

struct Ctl {
    ui: Option<Weak<AppWindow>>,
    phase: Phase,
    apply_after_run: bool,
    dismissed: bool,
    /// Why the last update is not in place, when its download is offered again.
    unfinished: Option<String>,
    boot_timer: Timer,
}

impl Default for Ctl {
    fn default() -> Self {
        Ctl {
            ui: None,
            phase: Phase::Idle,
            apply_after_run: false,
            dismissed: false,
            unfinished: None,
            boot_timer: Timer::default(),
        }
    }
}

thread_local! {
    static CTL: RefCell<Ctl> = RefCell::new(Ctl::default());
}

fn with_ctl<R>(f: impl FnOnce(&mut Ctl) -> R) -> R {
    CTL.with(|c| f(&mut c.borrow_mut()))
}

fn with_ui(f: impl FnOnce(AppWindow)) {
    if let Some(ui) = with_ctl(|c| c.ui.clone()).and_then(|w| w.upgrade()) {
        f(ui);
    }
}

pub fn connect(ui: &AppWindow) {
    let staged = load_staged_update(current_version());
    let failed = take_failure(&failure_note());
    with_ctl(|c| {
        c.ui = Some(ui.as_weak());
        if let Some(why) = failed {
            c.phase = Phase::Error(why.clone());
            c.unfinished = Some(why);
        }
        if let Some(s) = staged {
            c.phase = Phase::Ready(s);
            c.dismissed = false;
        }
    });

    let u = ui.global::<UpdateState>();
    u.on_primary_action(on_primary_action);
    u.on_stop_and_update(on_stop_and_update);
    u.on_dismiss(|| {
        with_ctl(|c| c.dismissed = true);
        with_ui(|ui| render(&ui));
    });
    render(ui);

    // Automatic background check once shortly after startup unless disabled for tests/demos.
    let disabled = std::env::var_os(NO_UPDATE_CHECK_ENV).is_some_and(|v| !v.is_empty())
        || std::env::var_os("LOSTBYTE_JOURNAL").is_some_and(|v| !v.is_empty());
    let has_news = with_ctl(|c| matches!(c.phase, Phase::Ready(_) | Phase::Error(_)));
    if !disabled && !has_news {
        with_ctl(|c| {
            c.boot_timer.start(TimerMode::SingleShot, Duration::from_secs(6), || start_check(false));
        });
    }
}

fn start_check(manual: bool) {
    let busy = with_ctl(|c| matches!(c.phase, Phase::Checking | Phase::Downloading(_) | Phase::StoppingToApply(_)));
    if busy {
        return;
    }
    let asset = std::env::current_exe()
        .map(|p| detect_install_kind(&p).asset_name())
        .unwrap_or(ASSET_STANDALONE);
    with_ctl(|c| c.phase = Phase::Checking);
    with_ui(|ui| render(&ui));

    let _ = std::thread::Builder::new().name("lostbyte-update-check".into()).spawn(move || {
        let res = fetch_latest_release(asset);
        let _ = slint::invoke_from_event_loop(move || {
            with_ctl(|c| match res {
                Ok(Some(info)) => {
                    c.phase = Phase::Available(info);
                    c.dismissed = false;
                }
                Ok(None) => {
                    c.phase = if manual { Phase::UpToDate } else { Phase::Idle };
                }
                Err(err) => {
                    c.phase = if manual { Phase::Error(err) } else { Phase::Idle };
                }
            });
            with_ui(|ui| render(&ui));
        });
    });
}

fn on_primary_action() {
    let action = with_ctl(|c| match &c.phase {
        Phase::Available(info) => Some(Ok(info.clone())),
        Phase::Ready(staged) => Some(Err(staged.clone())),
        Phase::Idle | Phase::UpToDate | Phase::Error(_) => None,
        Phase::Checking | Phase::Downloading(_) | Phase::StoppingToApply(_) => None,
    });
    match action {
        Some(Ok(info)) => start_download(info),
        Some(Err(staged)) => {
            if crate::shrink_view::is_running() {
                with_ctl(|c| c.apply_after_run = true);
                with_ui(|ui| render(&ui));
            } else if let Err(e) = spawn_apply_and_exit(&staged, false) {
                with_ctl(|c| {
                    c.phase = Phase::Error(e);
                    c.dismissed = false;
                });
                with_ui(|ui| render(&ui));
            }
        }
        None => start_check(true),
    }
}

fn start_download(info: ReleaseInfo) {
    let version = info.version.clone();
    with_ctl(|c| {
        c.phase = Phase::Downloading(version);
        c.dismissed = false;
    });
    with_ui(|ui| render(&ui));

    let _ = std::thread::Builder::new().name("lostbyte-update-dl".into()).spawn(move || {
        let res = download_and_stage(&info);
        let _ = slint::invoke_from_event_loop(move || {
            let apply_now = match res {
                Ok(staged) => {
                    let running = crate::shrink_view::is_running();
                    with_ctl(|c| {
                        c.phase = Phase::Ready(staged);
                        c.dismissed = false;
                        if running {
                            c.apply_after_run = true;
                        }
                    });
                    !running
                }
                Err(err) => {
                    with_ctl(|c| {
                        c.phase = Phase::Error(err);
                        c.dismissed = false;
                    });
                    false
                }
            };
            let _ = apply_now;
            with_ui(|ui| render(&ui));
        });
    });
}

fn on_stop_and_update() {
    let staged = with_ctl(|c| match &c.phase {
        Phase::Ready(s) => Some(s.clone()),
        _ => None,
    });
    let Some(staged) = staged else { return };
    if crate::shrink_view::stop_for_update() {
        with_ctl(|c| {
            c.phase = Phase::StoppingToApply(staged);
            c.apply_after_run = true;
            c.dismissed = false;
        });
        with_ui(|ui| render(&ui));
    } else if let Err(e) = spawn_apply_and_exit(&staged, false) {
        with_ctl(|c| c.phase = Phase::Error(e));
        with_ui(|ui| render(&ui));
    }
}

/// Called by `shrink_view` when the active shrink queue finishes (normally or after stop).
pub fn on_shrink_run_finished(ui: &AppWindow, more_waits: bool) -> bool {
    let to_apply = with_ctl(|c| match &c.phase {
        Phase::StoppingToApply(s) => Some((s.clone(), true)),
        Phase::Ready(s) if c.apply_after_run => Some((s.clone(), more_waits)),
        _ => None,
    });
    let mut leaving = to_apply.is_some();
    if let Some((staged, auto_resume)) = to_apply
        && let Err(e) = spawn_apply_and_exit(&staged, auto_resume)
    {
        leaving = false;
        with_ctl(|c| {
            c.phase = Phase::Error(e);
            c.dismissed = false;
        });
    }
    render(ui);
    leaving
}

fn render(ui: &AppWindow) {
    let running = crate::shrink_view::is_running();
    let u = ui.global::<UpdateState>();
    with_ctl(|c| {
        match &c.phase {
            Phase::Idle => {
                u.set_banner_visible(false);
                u.set_busy(false);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text("Looks for new versions on GitHub.".into());
                u.set_action_label("Check for updates".into());
            }
            Phase::Checking => {
                u.set_banner_visible(false);
                u.set_busy(true);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text("Checking GitHub Releases…".into());
                u.set_action_label("Checking…".into());
            }
            Phase::UpToDate => {
                u.set_banner_visible(false);
                u.set_busy(false);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text(format!("You are up to date (v{}).", current_version()).into());
                u.set_action_label("Check again".into());
            }
            Phase::Available(info) => {
                u.set_banner_visible(!c.dismissed);
                u.set_banner_text(format!("LostByte v{} is available", info.version).into());
                u.set_banner_detail(
                    if running {
                        "Downloads in the background without stopping your current shrink run."
                    } else {
                        "Verified with SHA-256 before installing."
                    }
                    .into(),
                );
                u.set_busy(false);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text(format!("Update available: v{} (current v{}).", info.version, current_version()).into());
                u.set_action_label("Download update".into());
            }
            Phase::Downloading(ver) => {
                u.set_banner_visible(!c.dismissed);
                u.set_banner_text(format!("Downloading LostByte v{ver}…").into());
                u.set_banner_detail("Your current shrink run keeps going undisturbed.".into());
                u.set_busy(true);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text(format!("Downloading and verifying v{ver}…").into());
                u.set_action_label("Downloading…".into());
            }
            Phase::Ready(staged) => {
                u.set_banner_visible(!c.dismissed);
                u.set_banner_text(format!("LostByte v{} is ready to install", staged.version).into());
                u.set_banner_detail(
                    if running {
                        if c.apply_after_run {
                            "Will install automatically when this shrink run finishes."
                        } else {
                            "Verified on disk. Your shrink run will not be interrupted."
                        }
                    } else {
                        c.unfinished.as_deref().unwrap_or("Verified with SHA-256. Restarting takes a few seconds.")
                    }
                    .into(),
                );
                u.set_busy(false);
                u.set_staged(true);
                u.set_can_stop_resume(running);
                u.set_status_text(format!("Update v{} downloaded and verified.", staged.version).into());
                u.set_action_label(if running { "Install after run" } else { "Restart to install" }.into());
            }
            Phase::StoppingToApply(staged) => {
                u.set_banner_visible(true);
                u.set_banner_text(format!("Saving progress to install v{}…", staged.version).into());
                u.set_banner_detail("Waiting for the current file/segment to stop safely, then resuming automatically.".into());
                u.set_busy(true);
                u.set_staged(true);
                u.set_can_stop_resume(false);
                u.set_status_text(format!("Stopping safely to apply v{}…", staged.version).into());
                u.set_action_label("Stopping…".into());
            }
            Phase::Error(err) => {
                u.set_banner_visible(!c.dismissed);
                u.set_banner_text("Update could not complete".into());
                u.set_banner_detail(err.clone().into());
                u.set_busy(false);
                u.set_staged(false);
                u.set_can_stop_resume(false);
                u.set_status_text(err.clone().into());
                u.set_action_label("Retry".into());
            }
        }
    });
}

// ---------------------------------------------------------------------------------------
// Minimal FIPS 180-4 SHA-256 (avoids adding an external crate for checksum verification).

const K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            h: [
                0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
                0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        while !data.is_empty() {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = String::with_capacity(64);
        for word in self.h {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real update script on `kind` and gives the note it left, if any.
    #[cfg(windows)]
    fn run_swap(kind: &InstallKind, asset: &str, payload: &Path, sha256: String, tries: u32) -> Option<String> {
        let note = run_swap_with(kind, asset, payload, sha256, tries, &[]);
        assert!(!payload.parent().unwrap().exists(), "the download is gone");
        note
    }

    /// The same with lines put behind others in the script, to make things go wrong in the middle.
    #[cfg(windows)]
    fn run_swap_with(kind: &InstallKind, asset: &str, payload: &Path, sha256: String, tries: u32, add: &[(&str, &str)]) -> Option<String> {
        let stage = payload.parent().unwrap();
        let note = stage.with_file_name("update-failed.txt");
        let staged = StagedUpdate { version: "9.0.0".into(), asset_name: asset.into(), payload_path: payload.into(), sha256 };
        let script = stage.join("s.ps1");
        // No process has the id 1.
        let mut text = swap_script(kind, &staged, stage, &note, 1, tries, "'started'");
        for (line, more) in add {
            assert_eq!(text.matches(line).count(), 1, "{line}");
            text = text.replace(line, &format!("{line}; {more}"));
        }
        write_script(&script, &text).unwrap();
        // As when LostByte was started from PowerShell 7: its modules come first, and Windows
        // PowerShell can't load them.
        let modules = tempfile::tempdir().unwrap();
        let utility = modules.path().join("Microsoft.PowerShell.Utility");
        fs::create_dir(&utility).unwrap();
        let manifest = "@{ModuleVersion='7.0.0.0'; CompatiblePSEditions=@('Core'); NestedModules='Microsoft.PowerShell.Commands.Utility.dll'; \
                        CmdletsToExport=@('Get-FileHash', 'Add-Type', 'Sort-Object', 'Start-Sleep')}";
        fs::write(utility.join("Microsoft.PowerShell.Utility.psd1"), manifest).unwrap();
        let out = Command::new("powershell.exe")
            .env("PSModulePath", modules.path())
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.trim(), "started", "{}", String::from_utf8_lossy(&out.stderr));
        take_failure(&note)
    }

    /// Every file below `dir` with its text.
    #[cfg(windows)]
    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    todo.push(p);
                } else {
                    let name = p.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/");
                    out.push((name, String::from_utf8_lossy(&fs::read(&p).unwrap()).into_owned()));
                }
            }
        }
        out.sort();
        out
    }

    #[cfg(windows)]
    #[test]
    fn update_swaps_all_files_or_none() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("مجلد [é] 'x' & $y");
        let install = home.join("app");
        let old = [("ffmpeg/ffmpeg.exe", "old"), ("lostbyte.exe", "old"), ("mine.txt", "mine"), ("qpdf/qpdf.exe", "old")];
        let new = [("ffmpeg/ffmpeg.exe", "new"), ("licenses/a.txt", "new"), ("lostbyte.exe", "new"), ("qpdf/qpdf.exe", "new")];
        let write = |dir: &Path, all: &[(&str, &str)]| {
            for (name, text) in all {
                let p = dir.join(name);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, text).unwrap();
            }
        };
        let is = |all: &[(&str, &str)]| {
            let all: Vec<_> = all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
            assert_eq!(files(&install), all);
        };
        write(&install, &old);
        write(&home.join("zip/LostByte"), &new);
        let zip = home.join("LostByte.zip");
        let made = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command"])
            .arg(format!(
                "Add-Type -AssemblyName System.IO.Compression.FileSystem; [IO.Compression.ZipFile]::CreateFromDirectory({}, {})",
                ps_quote(&home.join("zip").to_string_lossy()),
                ps_quote(&zip.to_string_lossy())
            ))
            .status()
            .unwrap();
        assert!(made.success());
        let kind = InstallKind::PortableDir { dir: install.clone(), exe: install.join("lostbyte.exe") };
        let update = |sha: Option<String>, tries| {
            let stage = home.join("pending-update");
            fs::create_dir_all(&stage).unwrap();
            let payload = stage.join(ASSET_PORTABLE);
            fs::copy(&zip, &payload).unwrap();
            let sha = sha.unwrap_or_else(|| sha256_file(&payload).unwrap());
            run_swap(&kind, ASSET_PORTABLE, &payload, sha, tries)
        };

        let staged = StagedUpdate {
            version: "9.0.0".into(),
            asset_name: ASSET_PORTABLE.into(),
            payload_path: zip.clone(),
            sha256: String::new(),
        };
        let script = swap_script(&kind, &staged, &home, &home, 1, 1, "");
        assert!(script.contains(r#"Sort-Object { $_.FullName -eq "$src\lostbyte.exe" }, { $_.FullName }"#), "the program goes last");

        // Changed on the disk after the check.
        assert!(update(Some("0".repeat(64)), 1).unwrap().contains("changed after it was checked"));
        is(&old);
        // The last file stays in use: the others are put back.
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(install.join("qpdf/qpdf.exe")).unwrap();
        assert!(update(None, 2).is_some());
        is(&old);

        // The same, and a virus scanner holds a file that is already new when it has to go back.
        let stage = home.join("pending-update");
        let payload = stage.join(ASSET_PORTABLE);
        let scanned = |tries, free: &str| {
            fs::create_dir_all(&stage).unwrap();
            fs::copy(&zip, &payload).unwrap();
            let hold = "if ($s.to -like '*ffmpeg.exe' -and -not $held) { $held = [IO.File]::Open($s.to, 'Open', 'Read', 'Read') }";
            let add = [("[IO.File]::Move($s.to + $new, $s.to)", hold), ("if ($k) { Start-Sleep -Milliseconds 500 }", free)];
            run_swap_with(&kind, ASSET_PORTABLE, &payload, sha256_file(&zip).unwrap(), tries, &add).unwrap()
        };
        // It lets go after a while: everything is as before.
        assert!(scanned(4, "if ($k -eq 2) { $held.Close() }").contains("the old one was kept"));
        is(&old);
        assert!(!stage.exists());
        // It does not: the others go back, and what is needed for another try stays.
        let said = scanned(2, "");
        assert!(said.contains("was not finished"), "{said}");
        let mixed = [("ffmpeg/ffmpeg.exe", "new"), ("ffmpeg/ffmpeg.exe.lostbyte-old-1", "old"), old[1], old[2], old[3]];
        is(&mixed);
        assert_eq!(sha256_file(&payload).unwrap(), sha256_file(&zip).unwrap());
        assert!(!stage.join("extract").exists());
        // The next try fails too, but this time everything can go back to what was there.
        assert!(update(None, 2).unwrap().contains("the old one was kept"));
        drop(held);
        assert_eq!(update(None, 2), None);
        let all: Vec<_> = [&new[..3], &old[2..3], &new[3..]].concat();
        is(&all);

        // Cut off while a file had only its other name, and then the copying fails.
        write(&install, &old);
        fs::remove_dir_all(install.join("licenses")).unwrap();
        fs::rename(install.join("qpdf/qpdf.exe"), install.join("qpdf/qpdf.exe.lostbyte-old-7")).unwrap();
        fs::create_dir(install.join("qpdf/qpdf.exe.lostbyte-new-1")).unwrap();
        assert!(update(None, 1).is_some());
        fs::remove_dir(install.join("qpdf/qpdf.exe.lostbyte-new-1")).unwrap();
        fs::remove_dir(install.join("licenses")).unwrap();
        is(&old);

        // The PC went off in the middle of an update: some files are new, one has no name.
        fs::write(install.join("ffmpeg/ffmpeg.exe"), "new").unwrap();
        fs::write(install.join("ffmpeg/ffmpeg.exe.lostbyte-old-7"), "old").unwrap();
        fs::rename(install.join("qpdf/qpdf.exe"), install.join("qpdf/qpdf.exe.lostbyte-old-7")).unwrap();
        fs::write(install.join("qpdf/qpdf.exe.lostbyte-new-7"), "new").unwrap();
        assert_eq!(update(None, 2), None);
        is(&all);
    }

    #[cfg(windows)]
    #[test]
    fn update_swaps_the_standalone_exe() {
        let tmp = tempfile::tempdir().unwrap();
        let (exe, stage) = (tmp.path().join("app/lostbyte-standalone.exe"), tmp.path().join("pending-update"));
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(&exe, "old").unwrap();
        let payload = stage.join(ASSET_STANDALONE);
        fs::write(&payload, "new").unwrap();
        let sha = sha256_file(&payload).unwrap();
        assert_eq!(run_swap(&InstallKind::Standalone { exe: exe.clone() }, ASSET_STANDALONE, &payload, sha, 2), None);
        assert_eq!(files(exe.parent().unwrap()), [("lostbyte-standalone.exe".to_string(), "new".to_string())]);

        // The old exe is held under its other name and can't get its own back.
        fs::write(&exe, "old").unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(&payload, "new").unwrap();
        let hold = "$held = [IO.File]::Open($s.to + $old, 'Open', 'Read', 'Read'); throw 'stop'";
        let line = "if ([IO.File]::Exists($s.to)) { [IO.File]::Move($s.to, $s.to + $old) }";
        let kind = InstallKind::Standalone { exe: exe.clone() };
        let note = run_swap_with(&kind, ASSET_STANDALONE, &payload, sha256_file(&payload).unwrap(), 2, &[(line, hold)]);
        assert!(note.unwrap().contains("was not finished"));
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old", "there is a program to start");
        assert_eq!(fs::read_to_string(&payload).unwrap(), "new", "the download stays");
    }

    #[cfg(windows)]
    #[test]
    fn update_script_works_from_a_non_english_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("مجلد é");
        fs::create_dir(&folder).unwrap();
        let (script, from, to) = (folder.join("s.ps1"), folder.join("new.exe"), folder.join("app.exe"));
        fs::write(&from, b"new").unwrap();
        let body = format!(
            "Copy-Item -LiteralPath {} -Destination {}",
            ps_quote(&from.to_string_lossy()),
            ps_quote(&to.to_string_lossy())
        );
        write_script(&script, &body).unwrap();
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .output()
            .unwrap();
        assert_eq!(fs::read(&to).ok().as_deref(), Some(&b"new"[..]), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn versions_compare_as_semver() {
        assert_eq!(parse_version("v0.1.1"), Some((0, 1, 1)));
        assert_eq!(parse_version("0.2.0-rc1"), Some((0, 2, 0)));
        assert!(is_newer("v0.1.1", "0.1.0"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let abc = dir.path().join("abc");
        fs::write(&abc, b"abc").unwrap();
        assert_eq!(
            sha256_file(&abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_sha256sums_lines() {
        let text = "\
6DBBA85333C09821437490509692E027E8D3948CDF5D310F46F1493340D2D45F  LostByte.zip
2f2f4ec1f8aeea0ffa66a7aae21b8a8962e39b871b5ddeb3a44d449558cdca60 lostbyte-standalone.exe
";
        assert_eq!(
            parse_sha256sums(text, "LostByte.zip").as_deref(),
            Some("6dbba85333c09821437490509692e027e8d3948cdf5d310f46f1493340d2d45f")
        );
        assert_eq!(
            parse_sha256sums(text, "lostbyte-standalone.exe").as_deref(),
            Some("2f2f4ec1f8aeea0ffa66a7aae21b8a8962e39b871b5ddeb3a44d449558cdca60")
        );
        assert_eq!(parse_sha256sums(text, "missing.zip"), None);
    }

    #[test]
    fn detects_portable_and_standalone_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("lostbyte.exe");
        fs::write(&exe, b"").unwrap();
        assert!(matches!(detect_install_kind(&exe), InstallKind::Standalone { .. }));
        fs::create_dir_all(dir.path().join("ffmpeg")).unwrap();
        fs::write(dir.path().join("ffmpeg").join("ffmpeg.exe"), b"").unwrap();
        assert!(matches!(detect_install_kind(&exe), InstallKind::PortableDir { .. }));
        // Not from the ZIP: its lostbyte.exe would only land beside it.
        for other in ["lostbyte-standalone.exe", "LostByte 2.exe"] {
            let other = dir.path().join(other);
            assert_eq!(detect_install_kind(&other), InstallKind::Standalone { exe: other.clone() });
        }
    }

    #[test]
    fn staged_update_loads_newer_and_cleans_stale() {
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("lostbyte-standalone.exe");
        fs::write(&payload, b"bin").unwrap();
        let staged = StagedUpdate {
            version: "0.2.0".into(),
            asset_name: "lostbyte-standalone.exe".into(),
            payload_path: payload.clone(),
            sha256: "0".repeat(64),
        };
        fs::write(dir.path().join(READY_MANIFEST), serde_json::to_vec(&staged).unwrap()).unwrap();
        assert!(load_staged_update_in(dir.path(), "0.1.0").is_some());
        assert!(load_staged_update_in(dir.path(), "0.2.0").is_none());
        assert!(!dir.path().exists(), "stale staged update directory must be cleaned up");
    }
}
