//! Sound: ffmpeg decodes to plain samples on a pipe, and they go to the default Windows sound
//! output a few blocks ahead. Used for audio files and for the sound of videos.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use lostbyte_shrink::video::FfmpegTools;

const RATE: u32 = 48_000;
/// Two channels of 16 bits.
const FRAME_BYTES: usize = 4;

/// Holds the picture and the sound of a video until both are ready, so they start together.
pub struct Gate {
    missing: Mutex<u32>,
    changed: Condvar,
}

impl Gate {
    /// One side that never gets ready holds the other up no longer than this.
    const PATIENCE: Duration = Duration::from_millis(1500);

    pub fn new(sides: u32) -> Self {
        Gate { missing: Mutex::new(sides), changed: Condvar::new() }
    }

    /// This side is ready: waits for the others.
    pub fn wait(&self) {
        let mut missing = self.missing.lock().unwrap_or_else(PoisonError::into_inner);
        *missing = missing.saturating_sub(1);
        self.changed.notify_all();
        drop(self.changed.wait_timeout_while(missing, Self::PATIENCE, |m| *m > 0));
    }

    /// One side ended: nobody has to wait any more.
    pub fn open(&self) {
        *self.missing.lock().unwrap_or_else(PoisonError::into_inner) = 0;
        self.changed.notify_all();
    }
}

/// The ffmpeg command line: the first sound track from `start` seconds as raw samples on stdout.
fn args(path: &Path, start: f64) -> Vec<std::ffi::OsString> {
    let mut a = super::video::input_args(path, start);
    for s in ["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "2", "-ar"] {
        a.push(s.into());
    }
    a.push(RATE.to_string().into());
    for s in ["-f", "s16le", "pipe:1"] {
        a.push(s.into());
    }
    a
}

/// Seconds that `bytes` of samples last.
fn seconds(bytes: u64) -> f64 {
    bytes as f64 / FRAME_BYTES as f64 / f64::from(RATE)
}

/// Fills `buf` as far as the pipe has data; less only at the end.
#[cfg(any(windows, test))]
fn fill(from: &mut impl std::io::Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match from.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(more) => n += more,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n - n % FRAME_BYTES
}

/// Plays `path` from `start` seconds until it ends or `stop` is set, and tells `on_time` about
/// ten times a second which second is heard.
#[cfg(windows)]
pub fn play(
    tools: &FfmpegTools,
    path: &Path,
    start: f64,
    stop: &AtomicBool,
    gate: Option<&Gate>,
    mut on_time: impl FnMut(f64),
) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    let mut decoder = super::video::Decoder::start(tools, &args(path, start))?;
    let mut out = output::Output::open()?;
    let mut buf = vec![0u8; output::BLOCK_BYTES];
    let stopped = || stop.load(Ordering::Relaxed);
    let (mut told, mut any, mut more) = (0u32, false, true);
    while !stopped() {
        if more && let Some(block) = out.free_block() {
            let n = fill(&mut decoder.out, &mut buf);
            if n > 0 {
                if !any && let Some(g) = gate {
                    g.wait();
                    if stopped() {
                        break;
                    }
                }
                any = true;
                out.write(block, &buf[..n])?;
            }
            more = n == buf.len();
            continue;
        }
        if !more && out.all_done() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        told += 1;
        if told.is_multiple_of(10) {
            on_time(start + seconds(out.played_bytes()));
        }
    }
    if any || stopped() { Ok(()) } else { Err("no sound could be decoded".into()) }
}

#[cfg(not(windows))]
pub fn play(
    _tools: &FfmpegTools,
    path: &Path,
    start: f64,
    _stop: &AtomicBool,
    _gate: Option<&Gate>,
    _on_time: impl FnMut(f64),
) -> Result<(), String> {
    let _ = (args(path, start), seconds(0));
    Err("sound plays on Windows only".into())
}

#[cfg(windows)]
mod output {
    use windows_sys::Win32::Media::Audio::{
        CALLBACK_NULL, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, waveOutClose, waveOutGetPosition, waveOutOpen,
        waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
    };
    use windows_sys::Win32::Media::{MMTIME, TIME_BYTES};

    use super::{FRAME_BYTES, RATE};

    /// A twentieth of a second.
    pub const BLOCK_BYTES: usize = RATE as usize / 20 * FRAME_BYTES;
    const BLOCKS: usize = 6;
    const HEADER: u32 = size_of::<WAVEHDR>() as u32;
    /// `dwFlags` of a block Windows is done with.
    const DONE: u32 = 1;

    struct Block {
        // Boxed: Windows keeps the address while the block plays.
        head: Box<WAVEHDR>,
        _data: Vec<u8>,
    }

    /// The default sound output. Closing it silences what is still queued.
    pub struct Output {
        device: HWAVEOUT,
        blocks: [Option<Block>; BLOCKS],
        next: usize,
    }

    fn check(code: u32) -> Result<(), String> {
        if code == 0 { Ok(()) } else { Err(format!("Windows could not play sound (code {code})")) }
    }

    impl Output {
        pub fn open() -> Result<Self, String> {
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * FRAME_BYTES as u32,
                nBlockAlign: FRAME_BYTES as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut device: HWAVEOUT = std::ptr::null_mut();
            // SAFETY: both pointers are valid for the call; no callback is used.
            check(unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL) })?;
            Ok(Output { device, blocks: Default::default(), next: 0 })
        }

        fn done(block: &Block) -> bool {
            // SAFETY: a valid header; Windows changes the flags from its own thread.
            unsafe { std::ptr::read_volatile(&raw const block.head.dwFlags) & DONE != 0 }
        }

        /// The next block to fill, once Windows has played what was in it.
        pub fn free_block(&self) -> Option<usize> {
            self.blocks[self.next].as_ref().is_none_or(Self::done).then_some(self.next)
        }

        pub fn all_done(&self) -> bool {
            self.blocks.iter().flatten().all(Self::done)
        }

        pub fn write(&mut self, at: usize, samples: &[u8]) -> Result<(), String> {
            self.release(at);
            let mut data = samples.to_vec();
            // SAFETY: all-zero is a valid header.
            let mut head: Box<WAVEHDR> = Box::new(unsafe { std::mem::zeroed() });
            head.lpData = data.as_mut_ptr().cast();
            head.dwBufferLength = data.len() as u32;
            // SAFETY: the header and its samples stay in `blocks` until `release`, which only
            // runs once Windows is done with them.
            unsafe {
                check(waveOutPrepareHeader(self.device, &mut *head, HEADER))?;
                if let Err(e) = check(waveOutWrite(self.device, &mut *head, HEADER)) {
                    waveOutUnprepareHeader(self.device, &mut *head, HEADER);
                    return Err(e);
                }
            }
            self.blocks[at] = Some(Block { head, _data: data });
            self.next = (at + 1) % BLOCKS;
            Ok(())
        }

        fn release(&mut self, at: usize) {
            if let Some(mut b) = self.blocks[at].take() {
                // SAFETY: Windows is done with this block.
                unsafe { waveOutUnprepareHeader(self.device, &mut *b.head, HEADER) };
            }
        }

        /// How much was heard so far.
        pub fn played_bytes(&self) -> u64 {
            // SAFETY: all-zero is a valid MMTIME, and it is valid for the call.
            unsafe {
                let mut t: MMTIME = std::mem::zeroed();
                t.wType = TIME_BYTES;
                let ok = waveOutGetPosition(self.device, &mut t, size_of::<MMTIME>() as u32) == 0;
                if ok && t.wType == TIME_BYTES { u64::from(t.u.cb) } else { 0 }
            }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            // SAFETY: resetting hands every block back before it is released.
            unsafe { waveOutReset(self.device) };
            for at in 0..BLOCKS {
                self.release(at);
            }
            // SAFETY: the device is open and used by nothing else.
            unsafe { waveOutClose(self.device) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_asks_for_samples_only() {
        let a: Vec<String> = args(Path::new("song.mp3"), 3.0).into_iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert!(at("-ss") < at("-i"));
        assert_eq!(a[at("-map") + 1], "0:a:0");
        assert_eq!(a[at("-ar") + 1], "48000");
        assert!(a.contains(&"-vn".to_string()) && a.ends_with(&["pipe:1".to_string()]));
    }

    #[test]
    fn samples_come_in_whole_frames() {
        let data = [7u8; 10];
        let mut buf = [0u8; 8];
        let mut from = &data[..];
        assert_eq!(fill(&mut from, &mut buf), 8);
        assert_eq!(fill(&mut from, &mut buf), 0, "half a frame at the end is dropped");
        assert_eq!(seconds(u64::from(RATE) * 4), 1.0);
    }

    #[test]
    fn a_gate_opens_when_all_are_ready_or_one_gave_up() {
        let took = |f: &dyn Fn(&Gate)| {
            let g = Gate::new(2);
            let began = std::time::Instant::now();
            std::thread::scope(|s| {
                s.spawn(|| g.wait());
                f(&g);
            });
            began.elapsed()
        };
        assert!(took(&|g| g.wait()) < Gate::PATIENCE / 2);
        assert!(took(&|g| g.open()) < Gate::PATIENCE / 2);
    }
}
