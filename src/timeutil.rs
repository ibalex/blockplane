//! Small date helpers, to avoid a date-time dependency for the little bp needs.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse a ctime-style date as printed by zpool (`Sun Dec  8 05:36:45 2026`) into
/// unix seconds. The time zone is ignored (local time read as UTC), which is fine
/// for "how many days ago".
pub fn parse_ctime(s: &str) -> Option<i64> {
    let f: Vec<&str> = s.split_whitespace().collect();
    // optional weekday first
    let f = if f.len() == 5 { &f[1..] } else { &f[..] };
    if f.len() != 4 {
        return None;
    }
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m = months.iter().position(|x| *x == f[0])? as u32 + 1;
    let d: u32 = f[1].parse().ok()?;
    let mut hms = f[2].split(':').map(|x| x.parse::<i64>().ok());
    let (h, mi, sec) = (hms.next()??, hms.next()??, hms.next()??);
    let y: i64 = f[3].parse().ok()?;
    Some(days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + sec)
}

/// `3 days ago`, `5 hours ago`, `just now`.
pub fn ago(secs: i64) -> String {
    let (n, unit) = if secs < 60 {
        return "just now".into();
    } else if secs < 3600 {
        (secs / 60, "minute")
    } else if secs < 86400 {
        (secs / 3600, "hour")
    } else {
        (secs / 86400, "day")
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// `3 days`, `5 hours`, `under a minute`: a length of time, for "in ..." and "... ago".
pub fn span(secs: i64) -> String {
    let secs = secs.max(0);
    let (n, unit) = if secs < 60 {
        return "under a minute".into();
    } else if secs < 3600 {
        (secs / 60, "minute")
    } else if secs < 86400 {
        (secs / 3600, "hour")
    } else {
        (secs / 86400, "day")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Civil date and time of unix seconds, UTC: (year, month, day, hour, minute, second).
pub fn civil(t: i64) -> (i64, u32, u32, i64, i64, i64) {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m as u32,
        d as u32,
        secs / 3600,
        secs % 3600 / 60,
        secs % 60,
    )
}

/// RFC 3339 UTC timestamp for logs.
pub fn rfc3339(t: i64) -> String {
    let (y, m, d, h, mi, s) = civil(t);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Compact UTC stamp for names: `20261215T030000Z`.
pub fn stamp(t: i64) -> String {
    let (y, m, d, h, mi, s) = civil(t);
    format!("{y:04}{m:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Parse a `stamp` back to unix seconds.
pub fn parse_stamp(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(4, 6)? as u32, n(6, 8)? as u32);
    let (h, mi, sec) = (n(9, 11)?, n(11, 13)?, n(13, 15)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        let t = parse_ctime("Sun Dec  8 05:36:45 2026").unwrap();
        assert_eq!(rfc3339(t), "2026-12-08T05:36:45Z");
        assert_eq!(parse_ctime("nonsense"), None);
        assert_eq!(ago(3 * 86400 + 5), "3 days ago");
        assert_eq!(ago(3600), "1 hour ago");
        assert_eq!(stamp(t), "20261208T053645Z");
        assert_eq!(parse_stamp("20261208T053645Z"), Some(t));
        assert_eq!(parse_stamp("2026120xT053645Z"), None);
    }
}
