//! Finding and running the FFmpeg sidecar: locating ffmpeg/ffprobe, spawning them quietly at
//! low priority, parsing `-progress pipe:1`, cancelling, and detecting encoders (hardware H.264
//! and AV1, and which ones a build offers).

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use std::sync::Mutex;

use super::presets::{HwAv1, HwH264, HwHevc};

/// Paths of the two FFmpeg programs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

const EXE_SUFFIX: &str = std::env::consts::EXE_SUFFIX;

fn exe(name: &str) -> String {
    format!("{name}{EXE_SUFFIX}")
}

impl FfmpegTools {
    /// Both programs in `dir`, if they exist.
    pub fn in_dir(dir: &Path) -> Option<Self> {
        let t = FfmpegTools { ffmpeg: dir.join(exe("ffmpeg")), ffprobe: dir.join(exe("ffprobe")) };
        (t.ffmpeg.is_file() && t.ffprobe.is_file()).then_some(t)
    }

    /// Looks for ffmpeg + ffprobe: next to the running exe (also in an `ffmpeg` subfolder),
    /// then in `configured` (a folder, or the path of ffmpeg itself), then on PATH.
    pub fn locate(configured: Option<&Path>) -> Option<Self> {
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf))
            && let Some(t) = Self::in_dir(&dir).or_else(|| Self::in_dir(&dir.join("ffmpeg")))
        {
            return Some(t);
        }
        if let Some(c) = configured {
            let dir = if c.is_dir() { Some(c) } else { c.parent() };
            if let Some(t) = dir.and_then(Self::in_dir) {
                return Some(t);
            }
        }
        crate::absolute_search_dirs(std::env::var_os("PATH")).iter().find_map(|d| Self::in_dir(d))
    }
}

/// Builds a Command that never shows a console window and runs below normal priority.
pub fn quiet_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    // SVT-AV1 prints its banner straight to stderr unless told otherwise; 1 = errors only.
    cmd.env("SVT_LOG", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

/// The processors a child limited to `threads` may run on: the highest `threads` of the ones
/// in `allowed` (the low ones are where Windows and the UI usually run). `threads` 0, or not
/// fewer than `allowed` has, keeps `allowed`.
pub fn affinity_mask(allowed: usize, threads: usize) -> usize {
    if threads == 0 || threads >= allowed.count_ones() as usize {
        return allowed;
    }
    let mut mask = 0usize;
    let mut left = threads;
    for bit in (0..usize::BITS).rev() {
        if left == 0 {
            break;
        }
        if allowed & (1 << bit) != 0 {
            mask |= 1 << bit;
            left -= 1;
        }
    }
    mask
}

/// Pins a spawned encoder to `threads` logical processors (Windows; elsewhere the
/// `-threads` arguments are the only cap). Best effort: a failure leaves it unpinned.
fn limit_cpus(child: &std::process::Child, threads: usize) {
    #[cfg(windows)]
    if threads > 0 {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask, SetProcessAffinityMask};
        let mut process = 0usize;
        let mut system = 0usize;
        // SAFETY: the pseudo-handle and the child's handle are valid; the out pointers are
        // to live locals.
        unsafe {
            if GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) != 0 && process != 0 {
                let mask = affinity_mask(process, threads);
                if mask != process {
                    SetProcessAffinityMask(child.as_raw_handle(), mask);
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (child, threads);
}

/// Output of a short-lived ffmpeg/ffprobe run.
#[derive(Debug, Clone)]
pub struct Captured {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `program args` to completion, capturing both outputs.
pub fn run_capture(program: &Path, args: &[OsString]) -> Result<Captured, String> {
    let out = crate::cpu::output(quiet_command(program).args(args))
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    Ok(Captured {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Like [`run_capture`], killing the child if `cancel` is set.
pub fn run_capture_cancel(program: &Path, args: &[OsString], cancel: &AtomicBool) -> Result<Captured, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let (mut child, adopted) = crate::cpu::spawn(
        quiet_command(program).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()),
    )
    .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            drop(adopted);
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err("cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(adopted);
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("waiting for {}: {e}", program.display()));
            }
        }
    };
    drop(adopted);
    Ok(Captured {
        success: status.success(),
        stdout: out_reader.join().unwrap_or_default(),
        stderr: err_reader.join().unwrap_or_default(),
    })
}

// ---- progress ---------------------------------------------------------------------------

/// One progress report from a running encode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// 0.0 ..= 1.0 (clamped); 0 while the position is unknown.
    pub fraction: f64,
    /// Position reached in the output, in seconds.
    pub out_time: f64,
    /// Encoding speed relative to real time (2.0 = twice as fast as playback), if reported.
    pub speed: Option<f64>,
    /// ffmpeg printed `progress=end`.
    pub done: bool,
}

/// Accumulates `key=value` lines of `-progress` output into [`Progress`] reports.
#[derive(Debug, Clone, Default)]
pub struct ProgressParser {
    duration: f64,
    out_time: f64,
    speed: Option<f64>,
}

impl ProgressParser {
    /// `duration` is the input duration in seconds (0 if unknown).
    pub fn new(duration: f64) -> Self {
        ProgressParser { duration, ..Default::default() }
    }

    /// Feeds one line; returns a report when a block ends (`progress=continue|end`).
    pub fn feed(&mut self, line: &str) -> Option<Progress> {
        let (key, value) = line.trim().split_once('=')?;
        let value = value.trim();
        match key.trim() {
            // out_time_ms is microseconds too (an old ffmpeg naming bug).
            "out_time_us" | "out_time_ms" => {
                if let Ok(us) = value.parse::<i64>() {
                    self.out_time = us.max(0) as f64 / 1e6;
                }
            }
            "out_time" => {
                if let Some(t) = parse_hms(value) {
                    self.out_time = t;
                }
            }
            "speed" => {
                self.speed = value
                    .trim_end_matches('x')
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0);
            }
            "progress" => {
                let done = value == "end";
                let fraction = if done {
                    1.0
                } else if self.duration > 0.0 {
                    (self.out_time / self.duration).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                return Some(Progress { fraction, out_time: self.out_time, speed: self.speed, done });
            }
            _ => {}
        }
        None
    }
}

/// "01:02:03.500000" → 3723.5; negative timestamps clamp to 0.
fn parse_hms(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.starts_with('-') {
        return Some(0.0);
    }
    let mut parts = s.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    let t = h * 3600.0 + m * 60.0 + sec;
    t.is_finite().then_some(t.max(0.0))
}

// ---- running an encode ------------------------------------------------------------------

/// Why an encode did not finish.
#[derive(Debug, Clone, PartialEq)]
pub enum EncodeError {
    Cancelled,
    /// No progress output for the stall timeout (ffmpeg can hang after some muxer errors).
    Stalled(Duration),
    Failed(String),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncodeError::Cancelled => write!(f, "cancelled"),
            EncodeError::Stalled(d) => write!(f, "ffmpeg stopped responding for {} s", d.as_secs()),
            EncodeError::Failed(s) => write!(f, "{s}"),
        }
    }
}

/// Total CPU time (kernel + user) used by `child` in 100 ns ticks, for stall detection.
fn child_cpu_ticks(child: &std::process::Child) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetProcessTimes;
        let ft = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `child` holds a valid process handle and all out pointers reference live locals.
        let ok = unsafe {
            GetProcessTimes(child.as_raw_handle(), &mut create, &mut exit, &mut kernel, &mut user)
        };
        (ok != 0).then(|| ft(kernel).saturating_add(ft(user)))
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        None
    }
}

/// If a 100 ms poll loop tick jumps by at least this much, assume the PC slept/hibernated.
const SLEEP_JUMP: Duration = Duration::from_secs(15);

/// Activity-aware, sleep-safe stall detector for a running `ffmpeg` child process.
struct StallWatch {
    last_activity: Instant,
    last_progress_or_io: Instant,
    last_tick: Instant,
    last_cpu_ticks: Option<u64>,
    last_out_bytes: Option<u64>,
}

impl StallWatch {
    fn new(now: Instant) -> Self {
        StallWatch {
            last_activity: now,
            last_progress_or_io: now,
            last_tick: now,
            last_cpu_ticks: None,
            last_out_bytes: None,
        }
    }

    fn note_progress(&mut self, now: Instant) {
        self.last_activity = now;
        self.last_progress_or_io = now;
        self.last_tick = now;
    }

    fn poll(
        &mut self,
        now: Instant,
        paused: bool,
        cpu_ticks: Option<u64>,
        out_bytes: Option<u64>,
        idle_limit: Duration,
        spin_limit: Duration,
    ) -> Option<Duration> {
        if paused || now.saturating_duration_since(self.last_tick) >= SLEEP_JUMP {
            self.last_activity = now;
            self.last_progress_or_io = now;
        }
        self.last_tick = now;
        if let Some(cur) = out_bytes {
            if self.last_out_bytes.is_some_and(|prev| cur > prev) {
                self.last_activity = now;
                self.last_progress_or_io = now;
            }
            self.last_out_bytes = Some(cur);
        }
        if let Some(cur) = cpu_ticks {
            if self.last_cpu_ticks.is_some_and(|prev| cur > prev) {
                self.last_activity = now;
            }
            self.last_cpu_ticks = Some(cur);
        }
        if now.saturating_duration_since(self.last_activity) >= idle_limit {
            return Some(idle_limit);
        }
        if now.saturating_duration_since(self.last_progress_or_io) >= spin_limit {
            return Some(spin_limit);
        }
        None
    }
}

/// Runs `ffmpeg args` (which must include `-progress pipe:1`), reporting progress and
/// killing the child when `cancel` is set or ffmpeg stalls for `stall_timeout`.
pub fn run_ffmpeg(
    ffmpeg: &Path,
    args: &[OsString],
    duration: f64,
    on_progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    stall_timeout: Duration,
    threads: usize,
) -> Result<(), EncodeError> {
    // Under the live CPU limit when the queue runs this (`cpu::scoped`).
    let (mut child, adopted) =
        crate::cpu::spawn(quiet_command(ffmpeg).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()))
            .map_err(|e| EncodeError::Failed(format!("cannot run {}: {e}", ffmpeg.display())))?;
    limit_cpus(&child, threads);
    let limit = adopted.as_ref().and(crate::cpu::current());

    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::channel::<Progress>();
    let reader = std::thread::spawn(move || {
        let mut parser = ProgressParser::new(duration);
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(p) = parser.feed(&line)
                && tx.send(p).is_err()
            {
                break;
            }
        }
    });
    // Drain stderr on its own thread so a chatty ffmpeg can never block on a full pipe.
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let out_path = args.last().map(Path::new);
    let mut watch = StallWatch::new(Instant::now());
    let mut last_probe = Instant::now();
    let outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            break Err(EncodeError::Cancelled);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(p) => {
                watch.note_progress(Instant::now());
                on_progress(p);
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // stdout closed: ffmpeg is exiting. Wait for it (still honouring cancel).
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err(EncodeError::Failed(format!("ffmpeg exited with {status}")))
                };
            }
            Ok(None) => {
                // Paused (0%) is not a stall, and a process held to a sliver of the CPU
                // reports progress less often.
                let (paused, slowdown) = limit.as_ref().map_or((false, 1), |l| (l.is_paused(), l.slowdown()));
                let now = Instant::now();
                let (cpu_ticks, out_bytes) = if !paused && now.saturating_duration_since(last_probe) >= Duration::from_secs(1) {
                    last_probe = now;
                    (
                        child_cpu_ticks(&child),
                        out_path.and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()),
                    )
                } else {
                    (None, None)
                };
                let idle_limit = stall_timeout.saturating_mul(slowdown);
                let spin_limit = stall_timeout
                    .saturating_mul(6)
                    .saturating_mul(slowdown)
                    .max(Duration::from_secs(1800));
                if let Some(d) = watch.poll(now, paused, cpu_ticks, out_bytes, idle_limit, spin_limit) {
                    let _ = child.kill();
                    break Err(EncodeError::Stalled(d));
                }
                if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Err(e) => {
                let _ = child.kill();
                break Err(EncodeError::Failed(format!("waiting for ffmpeg: {e}")));
            }
        }
    };
    let _ = child.wait();
    drop(adopted);
    let _ = reader.join();
    let stderr_text = err_reader.join().unwrap_or_default();
    match outcome {
        Err(EncodeError::Failed(msg)) => {
            let tail = last_lines(&stderr_text, 6);
            Err(EncodeError::Failed(if tail.is_empty() { msg } else { format!("{msg}: {tail}") }))
        }
        other => other,
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

// ---- hardware H.264 detection -----------------------------------------------------------

/// Encoder names listed by `ffmpeg -encoders`.
pub fn parse_encoder_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let flags = it.next()?;
            let name = it.next()?;
            // Real rows start with a 6-char capability field like "V....D" or "A..X.D".
            (flags.len() == 6 && flags.starts_with(['V', 'A', 'S']) && name != "=")
                .then(|| name.to_string())
        })
        .collect()
}

/// Encoder names this ffmpeg build offers.
pub fn list_encoders(ffmpeg: &Path) -> Vec<String> {
    let args: Vec<OsString> = ["-hide_banner", "-encoders"].iter().map(OsString::from).collect();
    run_capture(ffmpeg, &args).map(|c| parse_encoder_list(&c.stdout)).unwrap_or_default()
}

/// Which encoders LostByte cares about this ffmpeg build lists. "Listed" is not "works": a
/// build lists the NVENC/QSV/AMF encoders even without such a GPU; use [`detect_hw_av1`] /
/// [`detect_hw_h264`] (which test-encode) before relying on a hardware one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EncoderSupport {
    /// `libsvtav1` (Keep quality / Save more).
    pub svtav1: bool,
    /// `libopus` (audio for the AV1 presets).
    pub libopus: bool,
    /// `aac` (audio for Plays everywhere).
    pub aac: bool,
    pub av1_nvenc: bool,
    pub av1_qsv: bool,
    pub av1_amf: bool,
    pub h264_nvenc: bool,
    pub h264_qsv: bool,
    pub h264_amf: bool,
    pub hevc_nvenc: bool,
    pub hevc_qsv: bool,
    pub hevc_amf: bool,
}

impl EncoderSupport {
    /// From the names [`list_encoders`] returns.
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> EncoderSupport {
        let has = |n: &str| names.iter().any(|x| x.as_ref() == n);
        EncoderSupport {
            svtav1: has("libsvtav1"),
            libopus: has("libopus"),
            aac: has("aac"),
            av1_nvenc: has(HwAv1::Nvenc.encoder()),
            av1_qsv: has(HwAv1::Qsv.encoder()),
            av1_amf: has(HwAv1::Amf.encoder()),
            h264_nvenc: has(HwH264::Nvenc.encoder()),
            h264_qsv: has(HwH264::Qsv.encoder()),
            h264_amf: has(HwH264::Amf.encoder()),
            hevc_nvenc: has(HwHevc::Nvenc.encoder()),
            hevc_qsv: has(HwHevc::Qsv.encoder()),
            hevc_amf: has(HwHevc::Amf.encoder()),
        }
    }

    /// The software AV1 presets (Keep quality, Save more) can run.
    pub fn software_av1(&self) -> bool {
        self.svtav1 && self.libopus
    }

    /// Listed hardware AV1 encoders, in the order they are tried.
    pub fn hw_av1_listed(&self) -> Vec<HwAv1> {
        let flags = [self.av1_nvenc, self.av1_qsv, self.av1_amf];
        HwAv1::ALL.into_iter().zip(flags).filter_map(|(h, ok)| ok.then_some(h)).collect()
    }

    /// Listed hardware H.264 encoders, in the order they are tried.
    pub fn hw_h264_listed(&self) -> Vec<HwH264> {
        let flags = [self.h264_nvenc, self.h264_qsv, self.h264_amf];
        HwH264::ALL.into_iter().zip(flags).filter_map(|(h, ok)| ok.then_some(h)).collect()
    }

    /// Listed hardware H.265 (HEVC) encoders, in the order they are tried.
    pub fn hw_hevc_listed(&self) -> Vec<HwHevc> {
        let flags = [self.hevc_nvenc, self.hevc_qsv, self.hevc_amf];
        HwHevc::ALL.into_iter().zip(flags).filter_map(|(h, ok)| ok.then_some(h)).collect()
    }
}

static ENCODER_CACHE: Mutex<Vec<(PathBuf, EncoderSupport)>> = Mutex::new(Vec::new());

/// What `tools.ffmpeg` offers, from `ffmpeg -encoders` (run once per ffmpeg path per process,
/// then cached). An ffmpeg that fails to run reports nothing (and is asked again next time).
pub fn encoders_available(tools: &FfmpegTools) -> EncoderSupport {
    if let Some((_, s)) =
        ENCODER_CACHE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(p, _)| *p == tools.ffmpeg)
    {
        return *s;
    }
    let names = list_encoders(&tools.ffmpeg);
    let support = EncoderSupport::from_names(&names);
    if !names.is_empty() {
        ENCODER_CACHE.lock().unwrap_or_else(|e| e.into_inner()).push((tools.ffmpeg.clone(), support));
    }
    support
}

/// Tries a tiny encode with `encoder` (and its real quality settings) to see the GPU takes it.
fn test_encode(ffmpeg: &Path, encoder: &str, pix_fmt: &str, extra: &[&str]) -> bool {
    let mut args: Vec<OsString> = [
        "-hide_banner", "-v", "error", "-f", "lavfi", "-i", "color=c=gray:s=256x256:r=30:d=0.2", "-c:v", encoder,
        "-pix_fmt", pix_fmt,
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.extend(extra.iter().map(OsString::from));
    args.extend(["-f", "null", "-"].iter().map(OsString::from));
    run_capture(ffmpeg, &args).is_ok_and(|c| c.success)
}

/// The first hardware AV1 encoder that is both built in and actually works on this machine
/// with the settings [`HwAv1::quality_args`] uses (each listed one is tried on a tiny clip).
pub fn detect_hw_av1(ffmpeg: &Path) -> Option<HwAv1> {
    let listed = EncoderSupport::from_names(&list_encoders(ffmpeg)).hw_av1_listed();
    listed.into_iter().find(|hw| test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(false), hw.quality_args(false)))
}

/// Whether NVENC AV1 takes `-tune uhq` here (needs a recent driver and ffmpeg).
pub fn nv_uhq_works(ffmpeg: &Path) -> bool {
    let hw = HwAv1::Nvenc;
    test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(true), hw.quality_args(true))
}

/// The first hardware H.264 encoder that is both built in and actually works on this machine
/// (a build lists h264_nvenc even without an NVIDIA GPU, so each one is tried on a tiny clip).
pub fn detect_hw_h264(ffmpeg: &Path) -> Option<HwH264> {
    let listed = EncoderSupport::from_names(&list_encoders(ffmpeg)).hw_h264_listed();
    listed.into_iter().find(|hw| test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(), hw.quality_args()))
}

/// The first hardware H.265 (HEVC) encoder that is both built in and actually works on this machine.
pub fn detect_hw_hevc(ffmpeg: &Path) -> Option<HwHevc> {
    let listed = EncoderSupport::from_names(&list_encoders(ffmpeg)).hw_hevc_listed();
    listed.into_iter().find(|hw| test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(false), hw.quality_args(false)))
}

/// Detects the first working hardware H.264, H.265 (HEVC), and AV1 encoder in one pass:
/// takes an already-fetched encoder list (avoiding duplicate `ffmpeg -encoders` calls) and
/// runs the tiny probe encodes in parallel.
pub fn detect_hw_all(ffmpeg: &Path, encoders: &[String]) -> (Option<HwH264>, Option<HwHevc>, Option<HwAv1>) {
    let support = EncoderSupport::from_names(encoders);
    let h264_list = support.hw_h264_listed();
    let hevc_list = support.hw_hevc_listed();
    let av1_list = support.hw_av1_listed();

    std::thread::scope(|s| {
        let h264_handles: Vec<_> = h264_list
            .iter()
            .copied()
            .map(|hw| s.spawn(move || test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(), hw.quality_args()).then_some(hw)))
            .collect();
        let hevc_handles: Vec<_> = hevc_list
            .iter()
            .copied()
            .map(|hw| s.spawn(move || test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(false), hw.quality_args(false)).then_some(hw)))
            .collect();
        let av1_handles: Vec<_> = av1_list
            .iter()
            .copied()
            .map(|hw| s.spawn(move || test_encode(ffmpeg, hw.encoder(), hw.pix_fmt(false), hw.quality_args(false)).then_some(hw)))
            .collect();

        let h264 = h264_handles.into_iter().find_map(|h| h.join().ok().flatten());
        let hevc = hevc_handles.into_iter().find_map(|h| h.join().ok().flatten());
        let av1 = av1_handles.into_iter().find_map(|h| h.join().ok().flatten());
        (h264, hevc, av1)
    })
}

/// `-v error -i file -f null -` full decode; Ok when ffmpeg exits cleanly with no errors.
pub fn full_decode_check(ffmpeg: &Path, file: &Path) -> Result<(), String> {
    full_decode_check_cancel(ffmpeg, file, &AtomicBool::new(false))
}

/// Cancellable [`full_decode_check`].
pub fn full_decode_check_cancel(ffmpeg: &Path, file: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-v", "error", "-i"].iter().map(OsString::from).collect();
    args.push(crate::path_arg(file));
    for a in ["-map", "0:v?", "-map", "0:a?", "-f", "null", "-"] {
        args.push(OsStr::new(a).to_owned());
    }
    let out = run_capture_cancel(ffmpeg, &args, cancel)?;
    let errors = out.stderr.trim();
    if out.success && errors.is_empty() {
        Ok(())
    } else {
        Err(format!("decode check failed: {}", last_lines(errors, 4)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_keeps_the_highest_processors() {
        assert_eq!(affinity_mask(0b1111_1111, 0), 0b1111_1111);
        assert_eq!(affinity_mask(0b1111_1111, 2), 0b1100_0000);
        assert_eq!(affinity_mask(0b1111_1111, 8), 0b1111_1111);
        assert_eq!(affinity_mask(0b1111_1111, 20), 0b1111_1111);
        // Gaps in the allowed set are skipped.
        assert_eq!(affinity_mask(0b1010_1010, 3), 0b1010_1000);
        assert_eq!(affinity_mask(0b1, 1), 0b1);
    }

    #[test]
    fn progress_blocks() {
        let fixture = "frame=10\nfps=0.0\nout_time_us=2500000\nout_time_ms=2500000\nout_time=00:00:02.500000\nspeed=1.25x\nprogress=continue\nframe=20\nout_time_us=N/A\nprogress=continue\nout_time_us=10000000\nspeed=N/A\nprogress=end\n";
        let mut p = ProgressParser::new(10.0);
        let reports: Vec<Progress> = fixture.lines().filter_map(|l| p.feed(l)).collect();
        assert_eq!(reports.len(), 3);
        assert!((reports[0].fraction - 0.25).abs() < 1e-9);
        assert_eq!(reports[0].speed, Some(1.25));
        // N/A keeps the last known position.
        assert!((reports[1].out_time - 2.5).abs() < 1e-9);
        assert!(reports[2].done);
        assert_eq!(reports[2].fraction, 1.0);
        assert_eq!(reports[2].speed, None);
    }

    #[test]
    fn progress_unknown_duration_and_hms() {
        let mut p = ProgressParser::new(0.0);
        assert!(p.feed("out_time=01:02:03.500000").is_none());
        let r = p.feed("progress=continue").unwrap();
        assert_eq!(r.fraction, 0.0);
        assert!((r.out_time - 3723.5).abs() < 1e-9);
        assert!(p.feed("out_time=-00:00:02.000000").is_none());
        assert!(p.feed("speed=NaNx").is_none());
        let neg = p.feed("progress=continue").unwrap();
        assert_eq!(neg.out_time, 0.0);
        assert_eq!(neg.speed, None);
        assert!(p.feed("garbage").is_none());
    }

    #[test]
    fn encoder_list_parsing() {
        let text = "Encoders:\n V..... = Video\n A..... = Audio\n ------\n V....D libsvtav1            SVT-AV1\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n A..X.D opus                 Opus\n";
        assert_eq!(parse_encoder_list(text), vec!["libsvtav1", "h264_nvenc", "opus"]);
    }

    #[test]
    fn encoder_support_from_names() {
        let text = " V....D libsvtav1  SVT-AV1\n V....D av1_qsv  QSV AV1\n V....D av1_amf  AMD AV1\n V....D h264_nvenc  NVENC\n V....D hevc_nvenc  NVENC HEVC\n V....D hevc_qsv  QSV HEVC\n A....D aac  AAC\n A....D libopus  Opus\n";
        let s = EncoderSupport::from_names(&parse_encoder_list(text));
        assert!(s.svtav1 && s.libopus && s.aac && s.software_av1());
        assert!(!s.av1_nvenc && s.av1_qsv && s.av1_amf);
        assert!(s.h264_nvenc && !s.h264_qsv && !s.h264_amf);
        assert!(s.hevc_nvenc && s.hevc_qsv && !s.hevc_amf);
        assert_eq!(s.hw_av1_listed(), vec![HwAv1::Qsv, HwAv1::Amf]);
        assert_eq!(s.hw_h264_listed(), vec![HwH264::Nvenc]);
        assert_eq!(s.hw_hevc_listed(), vec![HwHevc::Nvenc, HwHevc::Qsv]);
        let none = EncoderSupport::from_names::<&str>(&[]);
        assert_eq!(none, EncoderSupport::default());
        assert!(!none.software_av1() && none.hw_av1_listed().is_empty() && none.hw_hevc_listed().is_empty());
    }

    #[test]
    fn encoders_available_caches_and_tolerates_missing_ffmpeg() {
        let missing = FfmpegTools { ffmpeg: "/no/such/ffmpeg".into(), ffprobe: "/no/such/ffprobe".into() };
        assert_eq!(encoders_available(&missing), EncoderSupport::default());
        assert!(detect_hw_av1(&missing.ffmpeg).is_none());
        if let Some(tools) = FfmpegTools::locate(None) {
            let a = encoders_available(&tools);
            assert_eq!(a, encoders_available(&tools));
            assert_eq!(a, EncoderSupport::from_names(&list_encoders(&tools.ffmpeg)));
        } else {
            eprintln!("skipped the real-ffmpeg part: ffmpeg not found");
        }
    }

    #[test]
    fn last_lines_tail() {
        assert_eq!(last_lines("a\n\nb\nc\n", 2), "b | c");
    }

    #[test]
    fn stall_watch_resets_on_cpu_activity_and_output_growth() {
        let t0 = Instant::now();
        let idle = Duration::from_secs(10);
        let spin = Duration::from_secs(60);
        let mut w = StallWatch::new(t0);
        assert_eq!(w.poll(t0 + Duration::from_secs(5), false, Some(100), Some(1000), idle, spin), None);
        // Active CPU ticks reset idle_limit even with no stdout or byte growth.
        assert_eq!(w.poll(t0 + Duration::from_secs(12), false, Some(200), Some(1000), idle, spin), None);
        assert_eq!(w.poll(t0 + Duration::from_secs(20), false, Some(300), Some(1000), idle, spin), None);
        // Byte growth resets both idle_limit and spin_limit.
        assert_eq!(w.poll(t0 + Duration::from_secs(28), false, Some(300), Some(2048), idle, spin), None);
        assert_eq!(w.poll(t0 + Duration::from_secs(35), false, Some(300), Some(2048), idle, spin), None);
    }

    #[test]
    fn stall_watch_ignores_sleep_jump_and_pause() {
        let t0 = Instant::now();
        let idle = Duration::from_secs(10);
        let spin = Duration::from_secs(60);
        let mut w = StallWatch::new(t0);
        // A 60s jump between ticks simulates sleep/hibernate wake -> must reset timers, not stall.
        assert_eq!(w.poll(t0 + Duration::from_secs(60), false, Some(100), Some(100), idle, spin), None);
        // Paused never stalls even across long periods with no CPU or output.
        assert_eq!(w.poll(t0 + Duration::from_secs(65), true, Some(100), Some(100), idle, spin), None);
        assert_eq!(w.poll(t0 + Duration::from_secs(74), true, Some(100), Some(100), idle, spin), None);
        assert_eq!(w.poll(t0 + Duration::from_secs(80), false, Some(100), Some(100), idle, spin), None);
    }

    #[test]
    fn stall_watch_trips_when_frozen_or_spinning_forever() {
        let t0 = Instant::now();
        let idle = Duration::from_secs(10);
        let spin = Duration::from_secs(30);
        // Frozen: zero CPU & zero output growth trips at idle_limit.
        let mut frozen = StallWatch::new(t0);
        assert_eq!(frozen.poll(t0 + Duration::from_secs(1), false, Some(50), Some(100), idle, spin), None);
        assert_eq!(frozen.poll(t0 + Duration::from_secs(6), false, Some(50), Some(100), idle, spin), None);
        assert_eq!(frozen.poll(t0 + Duration::from_secs(11), false, Some(50), Some(100), idle, spin), Some(idle));

        // Infinite spin: CPU keeps growing, but zero stdout progress & zero output bytes trips at spin_limit.
        let mut spinning = StallWatch::new(t0);
        let mut ticks = 0u64;
        let mut tripped = None;
        for s in 1..=35 {
            ticks += 100;
            if let Some(d) = spinning.poll(t0 + Duration::from_secs(s), false, Some(ticks), Some(100), idle, spin) {
                tripped = Some((s, d));
                break;
            }
        }
        assert_eq!(tripped, Some((30, spin)));
    }
}
