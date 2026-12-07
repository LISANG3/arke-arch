//! Local time formatting and timezone offset on Linux via `libc::localtime_r`.

use std::mem::MaybeUninit;
use std::time::{SystemTime, UNIX_EPOCH};

/// Decomposed local date/time parts.
#[derive(Clone, Copy, Debug)]
pub struct LocalParts {
    /// Four-digit year.
    pub year: i32,
    /// Month `1..=12`.
    pub month: u32,
    /// Day of month `1..=31`.
    pub day: u32,
    /// Hour `0..=23`.
    pub hour: u32,
    /// Minute `0..=59`.
    pub minute: u32,
    /// Second `0..=59`.
    pub second: u32,
    /// Seconds east of UTC (`tm_gmtoff`).
    pub utc_offset: i64,
}

/// Converts a Unix timestamp in seconds to local date/time components.
#[must_use]
pub fn local_from_unix(secs: i64) -> Option<LocalParts> {
    let t: libc::time_t = libc::time_t::try_from(secs).ok()?;
    let mut tm = MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `t` and `tm` are valid stack locals; `localtime_r` is thread-safe.
    let res = unsafe { libc::localtime_r(&raw const t, tm.as_mut_ptr()) };
    if res.is_null() {
        return None;
    }
    // SAFETY: `localtime_r` returned non-null, so `tm` is initialized.
    let tm = unsafe { tm.assume_init() };
    Some(LocalParts {
        year: tm.tm_year + 1900,
        month: u32::try_from(tm.tm_mon + 1).ok()?,
        day: u32::try_from(tm.tm_mday).ok()?,
        hour: u32::try_from(tm.tm_hour).ok()?,
        minute: u32::try_from(tm.tm_min).ok()?,
        second: u32::try_from(tm.tm_sec.clamp(0, 59)).ok()?,
        utc_offset: i64::from(tm.tm_gmtoff),
    })
}

/// Converts `time` to local date/time components.
#[must_use]
pub fn local_of(time: SystemTime) -> Option<LocalParts> {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok()?,
        Err(e) => -i64::try_from(e.duration().as_secs()).ok()?,
    };
    local_from_unix(secs)
}

/// Local `(year, month, day, hour, minute, second)` for archive timestamps.
#[must_use]
pub fn local_parts(time: SystemTime) -> Option<[u16; 6]> {
    let p = local_of(time)?;
    Some([
        u16::try_from(p.year).ok()?,
        u16::try_from(p.month).ok()?,
        u16::try_from(p.day).ok()?,
        u16::try_from(p.hour).ok()?,
        u16::try_from(p.minute).ok()?,
        u16::try_from(p.second).ok()?,
    ])
}

/// Formats `time` as `YYYY-MM-DD HH:MM` in the local time zone.
#[must_use]
pub fn format_time(time: SystemTime) -> String {
    let Some(p) = local_of(time) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        p.year, p.month, p.day, p.hour, p.minute
    )
}

/// Short time for list columns: `HH:MM` for today, `MM-DD HH:MM` this year, `YYYY-MM-DD` otherwise.
#[must_use]
pub fn format_time_short(time: SystemTime, today_label: &str, yesterday_label: &str) -> String {
    let Some(p) = local_of(time) else {
        return String::new();
    };
    let Some(now) = local_of(SystemTime::now()) else {
        return format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            p.year, p.month, p.day, p.hour, p.minute
        );
    };
    let p_days = days_from_civil(p.year, p.month, p.day);
    let now_days = days_from_civil(now.year, now.month, now.day);
    if p_days == now_days {
        if today_label.is_empty() {
            format!("{:02}:{:02}", p.hour, p.minute)
        } else {
            format!("{today_label} {:02}:{:02}", p.hour, p.minute)
        }
    } else if p_days + 1 == now_days && !yesterday_label.is_empty() {
        format!("{yesterday_label} {:02}:{:02}", p.hour, p.minute)
    } else if p.year == now.year {
        format!("{:02}-{:02} {:02}:{:02}", p.month, p.day, p.hour, p.minute)
    } else {
        format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)
    }
}

/// Current time and UTC offset for global search date filters.
#[must_use]
pub fn clock() -> arke_core::index_query::Clock {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let utc_offset = local_from_unix(now).map_or(0, |p| p.utc_offset);
    arke_core::index_query::Clock { now, utc_offset }
}

/// Formats `time` as ISO-8601 local timestamp (`YYYY-MM-DDTHH:MM:SS`) for FreeDesktop Trash.
#[must_use]
pub fn format_trash_date(time: SystemTime) -> String {
    let Some(p) = local_of(time) else {
        return "1970-01-01T00:00:00".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        p.year, p.month, p.day, p.hour, p.minute, p.second
    )
}

/// Parses a FreeDesktop Trash `DeletionDate` (`YYYY-MM-DDTHH:MM:SS`) in local time.
#[must_use]
pub fn parse_trash_date(text: &str) -> Option<SystemTime> {
    let (date, time) = text.trim().split_once('T')?;
    let mut dp = date.split('-');
    let year: i32 = dp.next()?.parse().ok()?;
    let month: i32 = dp.next()?.parse().ok()?;
    let day: i32 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hour: i32 = tp.next()?.parse().ok()?;
    let minute: i32 = tp.next()?.parse().ok()?;
    let sec_str = tp.next()?.split(['.', 'Z', '+', '-']).next()?;
    let second: i32 = sec_str.parse().ok()?;
    let mut tm: libc::tm = {
        // SAFETY: `libc::tm` is a plain C struct; zero-initialization is valid.
        unsafe { std::mem::zeroed() }
    };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_sec = second;
    tm.tm_isdst = -1;
    // SAFETY: `tm` is a valid initialized `libc::tm` passed to `mktime`.
    let secs = unsafe { libc::mktime(&raw mut tm) };
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
