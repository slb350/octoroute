//! Strict UTC RFC 3339 timestamps and rate-limit reset parsing without external date crates.

use axum::http::HeaderMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current UTC Unix timestamp in seconds.
pub(crate) fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Format a UTC Unix epoch timestamp as strict RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Parse a strict RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`) into UTC Unix seconds.
pub(crate) fn parse_rfc3339_utc(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = parse_digits(&bytes[0..4])?;
    let month: u32 = u32::try_from(parse_digits(&bytes[5..7])?).ok()?;
    let day: u32 = u32::try_from(parse_digits(&bytes[8..10])?).ok()?;
    let hour: i64 = parse_digits(&bytes[11..13])?;
    let minute: i64 = parse_digits(&bytes[14..16])?;
    let second: i64 = parse_digits(&bytes[17..19])?;

    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }

    let mut index = 19;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let frac_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == frac_start {
            return None;
        }
    }

    let tz = &bytes[index..];
    let offset_secs: i64 = match tz {
        [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let tz_h = parse_digits(&[*h1, *h2])?;
            let tz_m = parse_digits(&[*m1, *m2])?;
            if tz_h > 23 || tz_m > 59 {
                return None;
            }
            let total = tz_h * 3_600 + tz_m * 60;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    Some(secs)
}

/// Extract a bounded cooldown duration in seconds from upstream rate-limit headers.
///
/// Inspects `retry-after`, `x-ratelimit-reset`, `x-ratelimit-reset-requests`, and
/// `x-ratelimit-reset-tokens`. Clamps parsed delays to `1..=max_secs`.
pub(crate) fn parse_rate_limit_cooldown_secs(
    headers: &HeaderMap,
    now_secs: i64,
    max_secs: u64,
) -> Option<u64> {
    if let Some(secs) = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after_value(value, now_secs))
    {
        return Some(secs.clamp(1, max_secs));
    }

    for header in [
        "x-ratelimit-reset",
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset-tokens",
    ] {
        if let Some(secs) = headers
            .get(header)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_reset_value(value, now_secs))
        {
            return Some(secs.clamp(1, max_secs));
        }
    }
    None
}

fn parse_retry_after_value(raw: &str, now_secs: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds.max(1));
    }
    if let Some(target) = parse_rfc3339_utc(trimmed) {
        return Some(u64::try_from((target - now_secs).max(1)).unwrap_or(1));
    }
    None
}

fn parse_reset_value(raw: &str, now_secs: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(target) = parse_rfc3339_utc(trimmed) {
        return Some(u64::try_from((target - now_secs).max(1)).unwrap_or(1));
    }
    if let Ok(number) = trimmed.parse::<i64>() {
        // Distinguish absolute Unix epoch seconds (> 1_000_000_000) from relative seconds.
        if number > 1_000_000_000 {
            return Some(u64::try_from((number - now_secs).max(1)).unwrap_or(1));
        }
        if number >= 0 {
            return Some(u64::try_from(number.max(1)).unwrap_or(1));
        }
        return None;
    }
    parse_human_duration_secs(trimmed)
}

/// Parse Go-style OpenAI reset durations such as `"6m0s"`, `"12s"`, `"500ms"`, `"1h2m3s"`.
fn parse_human_duration_secs(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    let mut index = 0;
    let mut total_ms: u128 = 0;
    let mut saw_part = false;
    while index < bytes.len() {
        let num_start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        if index == num_start {
            return None;
        }
        let amount: f64 = raw[num_start..index].parse().ok()?;
        if !amount.is_finite() {
            return None;
        }
        let unit_start = index;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let multiplier_ms = match &raw[unit_start..index] {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        let part_ms = (amount * multiplier_ms).ceil();
        if !part_ms.is_finite() || part_ms > (u64::MAX as f64) {
            return None;
        }
        total_ms = total_ms.saturating_add(part_ms as u128);
        saw_part = true;
    }
    if !saw_part {
        return None;
    }
    let secs = total_ms.div_ceil(1_000).max(1);
    Some(u64::try_from(secs).unwrap_or(u64::MAX))
}

fn parse_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0i64;
    for byte in bytes {
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(value)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let month = i64::from(month);
    let day = i64::from(day);
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let yoe = adjusted_year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn rfc3339_round_trips_known_dates_and_offsets() {
        assert!(now_epoch_secs() > 1_700_000_000);
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");

        let ts = parse_rfc3339_utc("2026-11-29T17:30:45Z").expect("valid timestamp");
        assert_eq!(format_rfc3339_utc(ts), "2026-11-29T17:30:45Z");

        // Offset -08:00 and non-zero minute offset +05:30 plus max valid +23:59.
        assert_eq!(parse_rfc3339_utc("2026-11-29T09:30:45.123-08:00"), Some(ts));
        assert_eq!(parse_rfc3339_utc("2026-11-29T23:00:45+05:30"), Some(ts));
        assert!(parse_rfc3339_utc("2026-11-29T12:00:00+23:59").is_some());

        // Leap years (4 / 100 / 400 rules), February dates, and 400-year era boundaries.
        for date in [
            "2000-02-29T00:00:00Z",
            "2000-03-01T00:00:00Z",
            "2024-02-29T12:00:00Z",
            "2026-02-15T00:00:00Z",
            "2026-02-28T23:59:59Z",
            "2099-12-31T00:00:00Z",
            "2100-03-01T00:00:00Z",
            "2399-12-31T00:00:00Z",
            "2400-02-29T00:00:00Z",
        ] {
            let parsed = parse_rfc3339_utc(date).unwrap_or_else(|| panic!("valid {date}"));
            assert_eq!(format_rfc3339_utc(parsed), date);
        }

        for invalid in [
            "2026/11-29T00:00:00Z",
            "2026-11/29T00:00:00Z",
            "2026-11-29 00:00:00Z",
            "2026-11-29T00-00:00Z",
            "2026-11-29T00:00-00Z",
            "2026-11-00T00:00:00Z",
            "2026-11-29T00:00:60Z",
            "2026-11-29T12:00:00+24:00",
            "2026-11-29T12:00:00+00:60",
            "1900-02-29T12:00:00Z",
            "2026-02-29T12:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-11-29T25:00:00Z",
            "2026-11-29T12:00:00.Z",
        ] {
            assert_eq!(parse_rfc3339_utc(invalid), None, "must reject {invalid}");
        }
        assert_eq!(parse_digits(b""), None);
        assert_eq!(parse_digits(b"1a"), None);
    }

    #[test]
    fn parses_retry_after_and_ratelimit_reset_headers() {
        let now = 1_800_000_000;
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("45"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(45)
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            HeaderValue::from_str(&format_rfc3339_utc(now + 75)).expect("header"),
        );
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(75)
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&format_rfc3339_utc(now + 42)).expect("header"),
        );
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(42)
        );

        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("30"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(30)
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1000000000"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 1_000_000_000),
            Some(1_000_000_000)
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("-5"));
        assert_eq!(parse_rate_limit_cooldown_secs(&headers, now, 3600), None);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("2m15s"),
        );
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(135)
        );

        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1h"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 7200),
            Some(3600)
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1d"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 100_000),
            Some(86_400)
        );

        assert_eq!(parse_human_duration_secs("12"), None);
        assert_eq!(
            parse_human_duration_secs(&format!("{}s", "9".repeat(310))),
            None
        );
        assert_eq!(
            parse_human_duration_secs(&format!("{}d", "9".repeat(305))),
            None
        );
        assert_eq!(parse_human_duration_secs("99999999999999999999ms"), None);
        assert!(parse_human_duration_secs("18446744073709551616ms").is_some());

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-reset-tokens",
            HeaderValue::from_static("500ms"),
        );
        assert_eq!(parse_rate_limit_cooldown_secs(&headers, now, 3600), Some(1));

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&(now + 90).to_string()).expect("header"),
        );
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 3600),
            Some(90)
        );

        // Clamps above max_secs.
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("99999"));
        assert_eq!(
            parse_rate_limit_cooldown_secs(&headers, now, 600),
            Some(600)
        );
    }
}
