//! Windows side of the CPU limit: a Job Object with a hard CPU rate cap (changed live with
//! `SetInformationJobObject`), and suspending a process's threads for 0%.

use std::os::windows::io::AsRawHandle;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation, JobObjectCpuRateControlInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessAffinityMask, OpenThread, ResumeThread, SetProcessAffinityMask, SuspendThread, THREAD_SUSPEND_RESUME,
};

/// An unnamed Job Object holding the limited child processes.
pub struct Job(HANDLE);

// SAFETY: a job handle can be used from any thread.
unsafe impl Send for Job {}

impl Job {
    pub fn new(percent: u8) -> Option<Job> {
        // SAFETY: no security attributes, no name.
        let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if h.is_null() {
            return None;
        }
        let job = Job(h);
        let mut ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `ext` is a live, correctly sized struct for this information class.
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const ext).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
        }
        job.set_rate(percent);
        Some(job)
    }

    /// Hard cap at `percent` of the whole PC. The rate is in 1/100 percent and may not be 0,
    /// so 0% (paused, the threads are suspended too) is held at the minimum, 0.01%.
    pub fn set_rate(&self, percent: u8) {
        let mut info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            ..Default::default()
        };
        info.Anonymous.CpuRate = cpu_rate(percent);
        // SAFETY: `info` is a live, correctly sized struct for this information class.
        unsafe {
            SetInformationJobObject(
                self.0,
                JobObjectCpuRateControlInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            );
        }
    }

    /// CPU time (user + kernel) every process in the job has used, ended ones included.
    pub fn cpu_time(&self) -> std::time::Duration {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` is a live, correctly sized struct for this information class.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return std::time::Duration::ZERO;
        }
        // 100 ns units.
        let ticks = (info.TotalUserTime.max(0) + info.TotalKernelTime.max(0)) as u64;
        std::time::Duration::from_nanos(ticks.saturating_mul(100))
    }

    pub fn assign(&self, child: &Child) {

        // SAFETY: both handles are valid; the child's handle has full access.
        unsafe {
            AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE);
        }
    }

    #[cfg(test)]
    pub fn raw_handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: we own the handle; JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE terminates any
        // remaining child processes in the job when this last handle closes.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// `JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::CpuRate` for `percent`: cycles per 10,000, 1..=10,000.
pub fn cpu_rate(percent: u8) -> u32 {
    (u32::from(percent.min(100)) * 100).max(1)
}

/// A process whose threads can be suspended and resumed as a whole.
/// Keeps a duplicated process handle so Windows will not reuse `pid` while tracked.
pub struct Process {
    pid: u32,
    handle: HANDLE,
    /// Threads this process suspended, with their ids.
    suspended: Vec<(u32, HANDLE)>,
}

// SAFETY: process and thread handles can be used from any thread.
unsafe impl Send for Process {}

impl Process {
    pub fn new(child: &Child) -> Process {
        let mut dup: HANDLE = std::ptr::null_mut();
        // SAFETY: duplicating the live child handle into our own process pins its PID until Drop.
        let ok = unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, child.as_raw_handle() as HANDLE, me, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS)
        };
        let handle = if ok != 0 { dup } else { std::ptr::null_mut() };
        Process { pid: child.id(), handle, suspended: Vec::new() }
    }

    /// Holds the process to `processors` logical processors (0 = as many as we may use).
    /// Works on a running process, both down and up. Best effort.
    pub fn pin(&self, processors: usize) {
        if self.handle.is_null() {
            return;
        }
        let (mut ours, mut system) = (0usize, 0usize);
        // SAFETY: the pseudo-handle and our duplicated handle are valid; the out pointers are
        // to live locals.
        unsafe {
            if GetProcessAffinityMask(GetCurrentProcess(), &mut ours, &mut system) != 0 && ours != 0 {
                SetProcessAffinityMask(self.handle, crate::video::encode::affinity_mask(ours, processors));
            }
        }
    }

    /// Suspends every thread of the process. Two passes, so a thread started while the
    /// first pass ran is caught too.
    pub fn suspend(&mut self) {
        if self.handle.is_null() {
            return;
        }
        for _ in 0..2 {
            for tid in thread_ids(self.pid) {
                if self.suspended.iter().any(|&(t, _)| t == tid) {
                    continue;
                }
                // SAFETY: plain call; a null handle means the thread is gone or not ours.
                let h = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, tid) };
                if h.is_null() {
                    continue;
                }
                // SAFETY: `h` is a valid thread handle with suspend rights.
                if unsafe { SuspendThread(h) } == u32::MAX {
                    unsafe { CloseHandle(h) };
                    continue;
                }
                self.suspended.push((tid, h));
            }
        }
    }

    pub fn resume(&mut self) {
        for (_, h) in self.suspended.drain(..) {
            // SAFETY: `h` was opened with suspend rights and suspended once by us.
            unsafe {
                ResumeThread(h);
                CloseHandle(h);
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.resume();
        if !self.handle.is_null() {
            // SAFETY: `handle` was duplicated in `Process::new` and is owned by `self`.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Ids of the threads of process `pid` right now.
fn thread_ids(pid: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    // SAFETY: snapshot of all threads; closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return ids;
    }
    let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
    // SAFETY: `entry` is a live, correctly sized struct; `snap` is valid until closed.
    unsafe {
        let mut ok = Thread32First(snap, &mut entry);
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                ids.push(entry.th32ThreadID);
            }
            ok = Thread32Next(snap, &mut entry);
        }
        CloseHandle(snap);
    }
    ids
}

/// Prevents Windows from entering idle system sleep while held on a worker thread.
/// Explicitly `!Send` so `Drop` always clears the state on the same thread that set it.
pub struct KeepAwake(std::marker::PhantomData<*const ()>);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

const ES_CONTINUOUS: u32 = 0x8000_0000;
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

impl KeepAwake {
    pub fn new() -> Self {
        // SAFETY: plain Win32 call with documented execution-state flags; no pointers.
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        Self(std::marker::PhantomData)
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: clears ES_SYSTEM_REQUIRED on the same thread that set it.
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}
