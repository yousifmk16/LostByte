use std::time::Duration;

use super::*;

#[test]
fn slots_and_rest_follow_the_percent() {
    let l = CpuLimit::with_cores(50, 8);
    assert_eq!(l.slots(), 4);
    assert_eq!(l.rest_after(Duration::from_secs(1)), Some(Duration::ZERO));
    l.set(5); // 0.4 of a processor: one worker, busy 40% of the time
    assert_eq!(l.slots(), 1);
    let rest = l.rest_after(Duration::from_secs(2)).unwrap();
    assert!((rest.as_secs_f64() - 3.0).abs() < 1e-6, "{rest:?}");
    l.set(30); // 2.4 processors: three workers, each 80%
    assert_eq!(l.slots(), 3);
    let rest = l.rest_after(Duration::from_secs(4)).unwrap();
    assert!((rest.as_secs_f64() - 1.0).abs() < 1e-6, "{rest:?}");
    l.set(0);
    assert!(l.is_paused());
    assert_eq!(l.slots(), 0);
    assert_eq!(l.rest_after(Duration::from_secs(1)), None);
    l.set(250);
    assert_eq!(l.percent(), 100);
    assert_eq!(l.slots(), 8);
}

/// A proof by trying everything: each limit that can be asked for, on every PC up to the 2,048
/// processors that Windows supports.
#[test]
fn every_limit_on_every_pc_stays_within_its_share() {
    let worked = Duration::from_secs(1);
    for cores in 1..=2048usize {
        let l = CpuLimit::with_cores(100, cores);
        for asked in 0..=u8::MAX {
            l.set(asked);
            let percent = l.percent();
            assert_eq!(percent, asked.min(100));
            assert_eq!(CpuLimit::with_cores(asked, 1).percent(), percent);
            // The cap of ffmpeg and qpdf: hundredths of a percent, and never 0, which Windows refuses.
            #[cfg(windows)]
            assert_eq!(windows::cpu_rate(asked), (u32::from(percent) * 100).max(1));
            let (allowed, slots) = (l.processors(), l.slots());
            assert!((0.0..=cores as f64).contains(&allowed));
            assert!((1..=20).contains(&l.slowdown()));
            assert!(l.child_threads() <= cores);
            let Some(rest) = l.rest_after(worked) else {
                assert_eq!((percent, slots), (0, 0), "only a pause has no rest");
                continue;
            };
            assert!((1..=cores).contains(&slots));
            // All workers together: the share of the time each one works, times how many there are.
            let used = slots as f64 * worked.as_secs_f64() / (worked + rest).as_secs_f64();
            assert!((used - allowed).abs() < 1e-6 * cores as f64, "{used} of {allowed} at {percent}% of {cores}");
        }
    }
}

#[test]
fn slowdown_stretches_stall_timeouts() {
    assert_eq!(CpuLimit::new(100).slowdown(), 1);
    assert_eq!(CpuLimit::new(80).slowdown(), 2);
    assert_eq!(CpuLimit::new(60).slowdown(), 2);
    assert_eq!(CpuLimit::new(50).slowdown(), 2);
    assert_eq!(CpuLimit::new(1).slowdown(), 20);
    assert_eq!(CpuLimit::new(0).slowdown(), 20);
}

#[test]
fn keep_awake_guard_constructs_and_drops() {
    let guard = KeepAwake::new();
    drop(guard);
}

#[test]
fn clones_share_one_limit_and_scoped_sets_the_thread_limit() {
    let a = CpuLimit::new(40);
    let b = a.clone();
    b.set(70);
    assert_eq!(a.percent(), 70);
    assert!(current().is_none());
    let inner = scoped(&a, || {
        let nested = scoped(&CpuLimit::new(10), || current().map(|l| l.percent()));
        (nested, current().map(|l| l.percent()))
    });
    assert_eq!(inner, (Some(10), Some(70)));
    assert!(current().is_none());
}

#[test]
fn release_for_shutdown_unpauses_zero_percent() {
    let l = CpuLimit::with_cores(0, 4);
    assert!(l.is_paused());
    l.release_for_shutdown();
    assert!(!l.is_paused());
    assert_eq!(l.percent(), 0);
    l.set(0);
    assert!(!l.is_paused());
}

#[cfg(windows)]
#[test]
fn job_sets_kill_on_close() {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, QueryInformationJobObject,
    };
    let job = windows::Job::new(100).expect("create job");
    let mut ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: `ext` is a live struct matching JobObjectExtendedLimitInformation.
    let ok = unsafe {
        QueryInformationJobObject(
            job.raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw mut ext).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0);
    assert_ne!(ext.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
}

#[cfg(windows)]
#[test]
fn release_for_shutdown_unblocks_suspended_child() {
    let limit = CpuLimit::new(0);
    let mut cmd = Command::new("cmd");
    cmd.args(["/C", "exit", "0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, adopted) = scoped(&limit, || spawn(&mut cmd)).expect("cmd runs");
    assert!(adopted.is_some());
    std::thread::sleep(Duration::from_millis(80));
    limit.release_for_shutdown();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "child remained suspended after release_for_shutdown");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(adopted);
}

#[cfg(windows)]
#[test]
fn job_cpu_rate_is_hundredths_of_a_percent_and_never_zero() {
    assert_eq!(windows::cpu_rate(100), 10_000);
    assert_eq!(windows::cpu_rate(5), 500);
    assert_eq!(windows::cpu_rate(0), 1);
}

/// CPU time the process has used so far.
#[cfg(windows)]
fn cpu_time(child: &std::process::Child) -> Duration {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: valid process handle, live out pointers.
    unsafe { GetProcessTimes(child.as_raw_handle(), &mut c, &mut e, &mut k, &mut u) };
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((t(k) + t(u)) * 100)
}

/// Raising the limit gives a running child more processors, not just a higher rate: a
/// child started at 5% used to stay on its first two for good.
#[cfg(windows)]
#[test]
fn live_limit_changes_the_processors_of_a_running_child() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
    let mask = |h| {
        let (mut p, mut s) = (0usize, 0usize);
        // SAFETY: valid process handle, live out pointers.
        assert_ne!(unsafe { GetProcessAffinityMask(h, &mut p, &mut s) }, 0);
        p.count_ones() as usize
    };
    // SAFETY: the pseudo-handle is always valid.
    let all = mask(unsafe { GetCurrentProcess() });
    let limit = CpuLimit::new(5);
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep 60"]).stdin(std::process::Stdio::null());
    let (mut child, adopted) = scoped(&limit, || spawn(&mut cmd)).expect("powershell runs");
    let at = |percent: u8| {
        limit.set(percent);
        mask(child.as_raw_handle())
    };
    let few = CpuLimit::new(5).slots();
    let seen = [mask(child.as_raw_handle()), at(50), at(100), at(5), at(0), at(100)];
    let _ = child.kill();
    let _ = child.wait();
    drop(adopted);
    let half = CpuLimit::new(50).slots().min(all);
    assert_eq!(seen[..4], [few, half, all, few]);
    assert_eq!(seen[5], all);
}

#[test]
fn child_threads_follow_the_limit() {
    let l = CpuLimit::with_cores(100, 24);
    assert_eq!(l.child_threads(), 0, "no limit: the encoder decides");
    l.set(5);
    assert_eq!(l.child_threads(), 6, "enough to speed up when the limit is raised");
    l.set(50);
    assert_eq!(l.child_threads(), 12);
    assert_eq!(CpuLimit::with_cores(5, 4).child_threads(), 4);
}

/// A busy child process (one thread spinning) under a live limit: the cap and the pause
/// change what it gets while it runs.
#[cfg(windows)]
#[test]
fn live_limit_changes_a_running_child() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{HIGH_PRIORITY_CLASS, SetPriorityClass};
    let limit = CpuLimit::new(100);
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", "while ($true) {}"]).stdin(std::process::Stdio::null());
    let (mut child, adopted) = scoped(&limit, || spawn(&mut cmd)).expect("powershell runs");
    assert!(adopted.is_some());
    // Other tests encode on every processor meanwhile. Ahead of them, only the limit decides
    // what the child gets.
    // SAFETY: valid process handle.
    assert_ne!(unsafe { SetPriorityClass(child.as_raw_handle(), HIGH_PRIORITY_CLASS) }, 0);
    let used_over = |child: &Child| {
        let t0 = cpu_time(child);
        std::thread::sleep(Duration::from_millis(1500));
        cpu_time(child).saturating_sub(t0)
    };
    std::thread::sleep(Duration::from_millis(1500)); // start-up
    let full = used_over(&child);
    // 1% of the PC is well under one processor on any PC with fewer than 50.
    limit.set(1);
    std::thread::sleep(Duration::from_millis(300));
    let capped = used_over(&child);
    limit.set(0);
    std::thread::sleep(Duration::from_millis(100));
    let paused = used_over(&child);
    limit.set(100);
    std::thread::sleep(Duration::from_millis(300));
    let again = used_over(&child);
    let _ = child.kill();
    let _ = child.wait();
    drop(adopted);
    eprintln!("cpu over 1.5 s: full {full:?}, 1% {capped:?}, paused {paused:?}, back to full {again:?}");
    assert!(full > Duration::from_millis(900), "{full:?}");
    // 1% of all processors for 1.5 s: 360 ms with 24 of them. Windows hands it out in uneven
    // slices, so allow twice that and a little more, but always clearly less than uncapped.
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    let allowance = Duration::from_millis(15) * cpus;
    let most = (allowance * 2 + Duration::from_millis(150)).min(full * 3 / 4);
    assert!(capped < most, "{capped:?} vs {most:?} (full {full:?})");
    assert!(paused < Duration::from_millis(50), "{paused:?}");
    assert!(again > Duration::from_millis(900), "{again:?}");
}
