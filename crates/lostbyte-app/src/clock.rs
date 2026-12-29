//! Local wall-clock time: "stop at 23:00" on the Schedule page and the times of run sessions on
//! History. Windows gives the offset (with daylight saving) for any moment; elsewhere UTC.

/// A moment broken down in local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// 0 = Monday.
    pub weekday: u32,
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// (year, month, day) of a day count since 1970 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds local time is ahead of UTC at `unix`.
#[cfg(windows)]
pub fn offset(unix: u64) -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    let t = unix as i64;
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    let utc = SYSTEMTIME {
        wYear: y as u16,
        wMonth: m as u16,
        wDayOfWeek: 0,
        wDay: d as u16,
        wHour: (s / 3600) as u16,
        wMinute: (s % 3600 / 60) as u16,
        wSecond: (s % 60) as u16,
        wMilliseconds: 0,
    };
    let mut local = utc;
    // SAFETY: both pointers are to live SYSTEMTIMEs; a null zone means the current one.
    if unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0 {
        return 0;
    }
    let local_secs = days_from_civil(i64::from(local.wYear), u32::from(local.wMonth), u32::from(local.wDay)) * 86_400
        + i64::from(local.wHour) * 3600
        + i64::from(local.wMinute) * 60
        + i64::from(local.wSecond);
    local_secs - t
}

#[cfg(not(windows))]
pub fn offset(_unix: u64) -> i64 {
    0
}

/// `unix` in local time.
pub fn local(unix: u64) -> Civil {
    civil(unix as i64 + offset(unix))
}

fn civil(t: i64) -> Civil {
    let days = t.div_euclid(86_400);
    let s = t.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Civil { year, month, day, hour: (s / 3600) as u32, minute: (s % 3600 / 60) as u32, weekday: (days + 3).rem_euclid(7) as u32 }
}

/// Midnights between two moments, for clocks `zone` seconds ahead of UTC at each: 0 on the same
/// day, 1 when `unix` was yesterday, less than 0 when it is still to come.
pub fn days_ago(unix: i64, now: i64, zone: impl Fn(i64) -> i64) -> i64 {
    let day = |t: i64| (t + zone(t)).div_euclid(86_400);
    day(now) - day(unix)
}

/// [`offset`] for file times, which can lie before 1970.
pub fn zone(unix: i64) -> i64 {
    offset(unix.max(0) as u64)
}

/// "Nov 2026"
pub fn month_text(unix: i64, zone: impl Fn(i64) -> i64) -> String {
    let c = civil(unix + zone(unix));
    format!("{} {}", MONTHS[c.month as usize - 1], c.year)
}

/// "18 Dec 2026"
pub fn date_text(unix: i64, zone: impl Fn(i64) -> i64) -> String {
    let c = civil(unix + zone(unix));
    format!("{} {}", c.day, month_text(unix, zone))
}

/// "23:05"
pub fn time_text(unix: u64) -> String {
    let c = local(unix);
    format!("{:02}:{:02}", c.hour, c.minute)
}

/// "today 22:10", "yesterday 22:10", "Sat 19 Dec 22:10" (this year), "19 Dec 2025 22:10".
pub fn when_text(unix: u64, now: u64) -> String {
    let (c, n) = (local(unix), local(now));
    let day = |c: &Civil| days_from_civil(c.year, c.month, c.day);
    let time = format!("{:02}:{:02}", c.hour, c.minute);
    match day(&n) - day(&c) {
        0 => format!("today {time}"),
        1 => format!("yesterday {time}"),
        _ if c.year == n.year => format!("{} {} {} {time}", DAYS[c.weekday as usize], c.day, MONTHS[c.month as usize - 1]),
        _ => format!("{} {} {} {time}", c.day, MONTHS[c.month as usize - 1], c.year),
    }
}

/// A time of day typed by hand: "23:00", "23", "11 pm", "11:30PM", "7am", "07.15".
pub fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let t = text.trim().to_ascii_lowercase().replace(' ', "");
    let (t, pm) = if let Some(x) = t.strip_suffix("pm") {
        (x.to_string(), Some(true))
    } else if let Some(x) = t.strip_suffix("am") {
        (x.to_string(), Some(false))
    } else {
        (t, None)
    };
    let (h, m) = match t.split_once([':', '.']) {
        Some((h, m)) if m.len() == 2 => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        Some(_) => return None,
        None => (t.parse::<u32>().ok()?, 0),
    };
    if m > 59 {
        return None;
    }
    let h = match pm {
        Some(pm) if (1..=12).contains(&h) => h % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None if h <= 23 => h,
        None => return None,
    };
    Some((h, m))
}

/// The next moment after `now` when the local clock shows `hour:minute`.
pub fn next_at(now: u64, hour: u32, minute: u32) -> u64 {
    let off = offset(now);
    let local_now = now as i64 + off;
    let mut target = local_now.div_euclid(86_400) * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60;
    if target <= local_now {
        target += 86_400;
    }
    // A daylight-saving change in between shifts the offset; use the one at the target.
    let guess = (target - off).max(0) as u64;
    (target - offset(guess)).max(now as i64 + 1) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [-1, 0, 19_000, 20_442, 30_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        let c = civil(1_766_188_800); // 2025-12-20 00:00 UTC, a Saturday
        assert_eq!((c.year, c.month, c.day, c.weekday), (2025, 12, 20, 5));
    }

    #[test]
    fn clock_times_parse() {
        assert_eq!(parse_clock("23:00"), Some((23, 0)));
        assert_eq!(parse_clock(" 11 PM "), Some((23, 0)));
        assert_eq!(parse_clock("11:30pm"), Some((23, 30)));
        assert_eq!(parse_clock("12am"), Some((0, 0)));
        assert_eq!(parse_clock("12pm"), Some((12, 0)));
        assert_eq!(parse_clock("7am"), Some((7, 0)));
        assert_eq!(parse_clock("07.15"), Some((7, 15)));
        assert_eq!(parse_clock("6"), Some((6, 0)));
        for bad in ["", "24:00", "13pm", "0am", "9:7", "9:60", "soon"] {
            assert_eq!(parse_clock(bad), None, "{bad}");
        }
    }

    #[test]
    fn next_at_is_ahead_and_within_a_day() {
        let now = 1_766_200_000;
        for (h, m) in [(0, 0), (12, 30), (23, 59)] {
            let t = next_at(now, h, m);
            assert!(t > now && t <= now + 86_400 + 3600, "{h}:{m}");
            let c = local(t);
            assert_eq!((c.hour, c.minute), (h, m));
        }
    }

    #[test]
    fn when_texts() {
        let now = 1_766_200_000;
        assert!(when_text(now, now).starts_with("today "));
        assert!(when_text(now - 86_400, now).starts_with("yesterday "));
        let old = when_text(now - 400 * 86_400, now);
        assert!(old.contains("2024"), "{old}");
    }
}
