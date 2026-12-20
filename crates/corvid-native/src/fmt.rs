//! Time, size and name formatting the way Discord shows them.
// SPDX-License-Identifier: MIT

use chrono::{DateTime, Datelike, Local, TimeZone};

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn local(ms: i64) -> DateTime<Local> {
    Local.timestamp_millis_opt(ms).single().unwrap_or_else(Local::now)
}

pub fn parse_iso(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis())
}

fn hm(d: &DateTime<Local>, h24: bool) -> String {
    if h24 { d.format("%H:%M").to_string() } else { d.format("%-I:%M %p").to_string() }
}

fn hms(d: &DateTime<Local>, h24: bool) -> String {
    if h24 { d.format("%H:%M:%S").to_string() } else { d.format("%-I:%M:%S %p").to_string() }
}

/// "Today at 14:05", "Yesterday at 2:05 PM", "12/17/2026 2:05 PM".
pub fn message_time(ms: i64, h24: bool) -> String {
    let d = local(ms);
    let today = Local::now().date_naive();
    let day = d.date_naive();
    if day == today {
        format!("Today at {}", hm(&d, h24))
    } else if today.pred_opt() == Some(day) {
        format!("Yesterday at {}", hm(&d, h24))
    } else {
        format!("{} {}", d.format("%m/%d/%Y"), hm(&d, h24))
    }
}

/// "14:05" (continuation rows on hover).
pub fn short_time(ms: i64, h24: bool) -> String {
    hm(&local(ms), h24)
}

/// "Friday, December 18, 2026 at 2:05 PM" (tooltips).
pub fn full_time(ms: i64, h24: bool) -> String {
    let d = local(ms);
    format!("{} at {}", d.format("%A, %B %-d, %Y"), hm(&d, h24))
}

/// Day separator: "December 18, 2026".
pub fn day_label(ms: i64) -> String {
    local(ms).format("%B %-d, %Y").to_string()
}

pub fn same_day(a: i64, b: i64) -> bool {
    let (a, b) = (local(a), local(b));
    a.year() == b.year() && a.ordinal() == b.ordinal()
}

/// `<t:unix:style>` rendering.
pub fn timestamp_style(unix: i64, style: char, h24: bool) -> String {
    let ms = unix.saturating_mul(1000);
    let d = local(ms);
    match style {
        't' => hm(&d, h24),
        'T' => hms(&d, h24),
        'd' => d.format("%m/%d/%Y").to_string(),
        'D' => d.format("%B %-d, %Y").to_string(),
        'F' => format!("{} {}", d.format("%A, %B %-d, %Y"), hm(&d, h24)),
        'R' => relative(ms, now_ms()),
        _ => format!("{} {}", d.format("%B %-d, %Y"), hm(&d, h24)),
    }
}

/// "in 3 hours", "2 days ago", "a few seconds ago".
pub fn relative(ms: i64, now: i64) -> String {
    let diff = (ms - now) / 1000;
    let future = diff > 0;
    let s = diff.unsigned_abs();
    let (n, unit) = match s {
        0..=44 => return if future { "in a few seconds".into() } else { "a few seconds ago".into() },
        45..=89 => (1, "minute"),
        90..=2699 => (s.div_ceil(60).max(2), "minutes"),
        2700..=5399 => (1, "hour"),
        5400..=79199 => ((s + 1800) / 3600, "hours"),
        79200..=129599 => (1, "day"),
        129600..=2246399 => ((s + 43200) / 86400, "days"),
        2246400..=3887999 => (1, "month"),
        3888000..=27647999 => ((s + 1_296_000) / 2_592_000, "months"),
        27648000..=47335679 => (1, "year"),
        _ => ((s + 15_768_000) / 31_536_000, "years"),
    };
    let what = if n == 1 {
        format!("{} {}", if unit == "hour" { "an" } else { "a" }, unit)
    } else {
        format!("{n} {unit}")
    };
    if future { format!("in {what}") } else { format!("{what} ago") }
}

pub fn human_size(bytes: u64) -> String {
    const U: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024. && i < U.len() - 1 {
        v /= 1024.;
        i += 1;
    }
    if i == 0 { format!("{bytes} bytes") } else { format!("{v:.2} {}", U[i]) }
}

pub fn duration(secs: f64) -> String {
    let s = secs.max(0.).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Case-insensitive subsequence fuzzy score (higher is better), None = no match.
pub fn fuzzy(query: &str, text: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.chars().flat_map(|c| c.to_lowercase()).collect();
    let q: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    let mut score = 0i32;
    let mut ti = 0usize;
    let mut last: Option<usize> = None;
    for qc in q {
        let found = (ti..t.len()).find(|&i| t[i] == qc)?;
        score += 10;
        if found == 0 || !t[found - 1].is_alphanumeric() {
            score += 8; // word start
        }
        if let Some(l) = last {
            if found == l + 1 {
                score += 6; // consecutive
            } else {
                score -= (found - l) as i32 / 2;
            }
        } else {
            score -= found as i32; // later first match = worse
        }
        last = Some(found);
        ti = found + 1;
    }
    if t.len() == query.chars().count() {
        score += 20;
    }
    Some(score - t.len() as i32 / 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_times() {
        let now = 1_800_000_000_000;
        assert_eq!(relative(now - 10_000, now), "a few seconds ago");
        assert_eq!(relative(now + 3 * 3600_000, now), "in 3 hours");
        assert_eq!(relative(now - 3600_000, now), "an hour ago");
        assert_eq!(relative(now - 2 * 86_400_000, now), "2 days ago");
        assert_eq!(relative(now - 5 * 60_000, now), "5 minutes ago");
    }
    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(1536), "1.50 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.00 MB");
    }
    #[test]
    fn fuzzy_ranks() {
        let a = fuzzy("gen", "general").unwrap();
        let b = fuzzy("gen", "big-engine").unwrap();
        assert!(a > b);
        assert!(fuzzy("xyz", "general").is_none());
        assert!(fuzzy("ct", "corvid-testing").is_some());
    }
    #[test]
    fn iso() {
        assert_eq!(parse_iso("2026-12-18T12:00:00.000000+00:00"), Some(1_797_595_200_000));
    }
}

/// A call timer: "0:42", "12:05", "1:02:09".
pub fn call_duration(ms: i64) -> String {
    let s = (ms.max(0) / 1000) as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod call_duration_tests {
    #[test]
    fn formats() {
        assert_eq!(super::call_duration(42_000), "0:42");
        assert_eq!(super::call_duration(725_999), "12:05");
        assert_eq!(super::call_duration(3_729_000), "1:02:09");
        assert_eq!(super::call_duration(-5), "0:00");
    }
}
