//! Time parsing and formatting helpers.

use chrono::{DateTime, Local, TimeZone, Utc};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn system_time_to_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn ms_to_local(ms: i64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
}

pub fn format_local(ms: i64) -> String {
    ms_to_local(ms).format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn format_local_short(ms: i64) -> String {
    ms_to_local(ms).format("%H:%M:%S").to_string()
}

pub fn format_relative(ms: i64) -> String {
    let delta = (now_ms() - ms).max(0) / 1000;
    match delta {
        0..=4 => "just now".into(),
        5..=59 => format!("{delta}s ago"),
        60..=3599 => format!("{}m ago", delta / 60),
        3600..=86399 => format!("{}h ago", delta / 3600),
        _ => format!("{}d ago", delta / 86400),
    }
}

/// Format a duration in milliseconds as UPnP `H:MM:SS.mmm`.
pub fn format_upnp_duration(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{h}:{m:02}:{s:02}.{milli:03}")
}

/// Parse UPnP `H:MM:SS[.fff]` or `H:MM:SS` into milliseconds.
pub fn parse_upnp_duration(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value == "NOT_IMPLEMENTED" {
        return None;
    }
    let mut parts = value.split(':');
    let h: u64 = parts.next()?.trim().parse().ok()?;
    let m: u64 = parts.next()?.trim().parse().ok()?;
    let sec_part = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    let (s, frac) = match sec_part.split_once('.') {
        Some((s, f)) => (s, f),
        None => (sec_part, "0"),
    };
    let s: u64 = s.parse().ok()?;
    let millis = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(3).collect();
        let padded = format!("{digits:0<3}");
        padded.parse::<u64>().ok()?
    };
    Some(h * 3_600_000 + m * 60_000 + s * 1000 + millis)
}

/// Format seconds as `H:MM:SS` for AVTransport Seek.
pub fn format_seek_time(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub fn utc_now_rfc1123() -> String {
    httpdate::fmt_http_date(SystemTime::now())
}

pub fn datetime_to_rfc1123(dt: DateTime<Utc>) -> String {
    httpdate::fmt_http_date(SystemTime::from(dt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upnp_duration_round_trip() {
        assert_eq!(format_upnp_duration(65_500), "0:01:05.500");
        assert_eq!(parse_upnp_duration("0:01:05.500"), Some(65_500));
        assert_eq!(parse_upnp_duration("1:02:03"), Some(3_723_000));
        assert_eq!(parse_upnp_duration("NOT_IMPLEMENTED"), None);
    }

    #[test]
    fn seek_time() {
        assert_eq!(format_seek_time(3723.4), "01:02:03");
    }
}
