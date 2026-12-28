//! The Recycle Bin of this user on every drive: how much is in it, and emptying it for good.
//! Windows is asked for both, so the numbers are the ones Explorer shows.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bin {
    pub bytes: u64,
    pub items: u64,
}

/// What is in it now; `None` when Windows does not say. Reads the disk: not for the UI thread.
pub fn measure() -> Option<Bin> {
    match pretend::get() {
        Some(bin) => Some(bin),
        None => real::measure(),
    }
}

/// Deletes everything in it for good and returns what is still there.
pub fn empty() -> Result<Bin, String> {
    if pretend::get().is_some() {
        pretend::set(Bin::default());
        return Ok(Bin::default());
    }
    real::empty()?;
    measure().ok_or_else(|| "Windows does not say what is left in it".into())
}

/// The bin's folder on every drive, for the lists of a scan that has them.
pub fn folders() -> Vec<PathBuf> {
    if pretend::get().is_some() {
        return Vec::new();
    }
    (b'A'..=b'Z')
        .map(|d| PathBuf::from(format!("{}:\\$Recycle.Bin", d as char)))
        .filter(|p| p.is_dir())
        .collect()
}

/// A bin that is only a number, for a test program started with `LOSTBYTE_PRETEND_BIN=<bytes>`.
#[cfg(not(test))]
mod pretend {
    use super::Bin;
    use std::sync::{LazyLock, Mutex, PoisonError};

    static BIN: LazyLock<Mutex<Option<Bin>>> = LazyLock::new(|| {
        let bytes = std::env::var("LOSTBYTE_PRETEND_BIN").ok().and_then(|v| v.parse().ok());
        Mutex::new(bytes.map(|bytes| Bin { bytes, items: u64::from(bytes > 0) }))
    });

    pub fn get() -> Option<Bin> {
        *BIN.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(bin: Bin) {
        *BIN.lock().unwrap_or_else(PoisonError::into_inner) = Some(bin);
    }
}

/// Tests always get a pretend bin, one for each thread: no test can empty the real one.
#[cfg(test)]
pub mod pretend {
    use super::Bin;
    use std::cell::Cell;

    thread_local! {
        static BIN: Cell<Bin> = const { Cell::new(Bin { bytes: 0, items: 0 }) };
    }

    pub fn get() -> Option<Bin> {
        Some(BIN.get())
    }

    pub fn set(bin: Bin) {
        BIN.set(bin);
    }
}

#[cfg(windows)]
mod real {
    use super::Bin;
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::Shell::{
        SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW, SHQUERYRBINFO, SHQueryRecycleBinW,
    };

    /// The shell wants COM on the thread that asks.
    fn with_com<R>(f: impl FnOnce() -> R) -> R {
        // SAFETY: undone below on the same thread, only when it succeeded.
        let started = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) } >= 0;
        let r = f();
        if started {
            // SAFETY: matches the successful call above.
            unsafe { CoUninitialize() };
        }
        r
    }

    pub fn measure() -> Option<Bin> {
        with_com(|| {
            let mut info = SHQUERYRBINFO { cbSize: size_of::<SHQUERYRBINFO>() as u32, i64Size: 0, i64NumItems: 0 };
            // SAFETY: a null path asks for every drive; `info` is valid for the call.
            let ok = unsafe { SHQueryRecycleBinW(std::ptr::null(), &mut info) } >= 0;
            ok.then(|| Bin { bytes: info.i64Size.max(0) as u64, items: info.i64NumItems.max(0) as u64 })
        })
    }

    pub fn empty() -> Result<(), String> {
        // Windows reports an error for a bin that is empty already.
        if measure().is_some_and(|b| b.items == 0) {
            return Ok(());
        }
        with_com(|| {
            let quiet = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
            // SAFETY: no window, and a null path means every drive.
            let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), quiet) };
            if hr >= 0 { Ok(()) } else { Err(std::io::Error::from_raw_os_error(hr).to_string()) }
        })
    }
}

#[cfg(not(windows))]
mod real {
    use super::Bin;

    pub fn measure() -> Option<Bin> {
        None
    }

    pub fn empty() -> Result<(), String> {
        Err("LostByte can empty the Recycle Bin only on Windows".into())
    }
}
