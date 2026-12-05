//! Small date/time helpers (UTC). Replaces the unmaintained `chrono` crate.
use time::{
    Date, Duration, OffsetDateTime, format_description::well_known::Rfc3339,
    macros::format_description,
};

const ISO: &[time::format_description::FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]+00:00");

fn fmt(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(&ISO)
        .unwrap_or_default()
}

/// Current time as an ISO-8601 string in UTC.
pub fn now_iso() -> String {
    fmt(OffsetDateTime::now_utc())
}

/// Time `days` from now (negative = past) as an ISO-8601 string.
pub fn iso_in_days(days: i64) -> String {
    fmt(OffsetDateTime::now_utc() + Duration::days(days))
}

pub fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// Offset of the user's local time from UTC, read once from CRAWLBOARD_UTC_OFFSET_MINUTES
/// (Dubai = 240). Only used for the daily scheduler, never for stored timestamps.
static LOCAL_OFFSET: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    let minutes = std::env::var("CRAWLBOARD_UTC_OFFSET_MINUTES")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|m| (-14 * 60..=14 * 60).contains(m))
        .unwrap_or(0);
    Duration::minutes(minutes)
});

fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_utc() + *LOCAL_OFFSET
}

/// "YYYY-MM-DD" for today in the user's local time.
pub fn today() -> String {
    let d = local_now().date();
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

/// "HH:MM" now in the user's local time.
pub fn hhmm() -> String {
    let t = local_now();
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// Whole days between an RFC-3339 timestamp and now (positive = in the past).
pub fn age_days(s: &str) -> Option<i64> {
    let d = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    Some((OffsetDateTime::now_utc() - d).whole_days())
}

/// Accepts RFC-3339, "YYYY-MM-DD", or unix seconds/milliseconds; returns normalised ISO.
pub fn normalize_date(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(d) = OffsetDateTime::parse(s, &Rfc3339) {
        return Some(fmt(d));
    }
    if let Ok(d) = Date::parse(s, format_description!("[year]-[month]-[day]")) {
        return Some(fmt(d.midnight().assume_utc()));
    }
    if let Ok(n) = s.parse::<i64>() {
        let millis = if n > 10_000_000_000 {
            n
        } else {
            n.checked_mul(1000)?
        };
        let nanos = i128::from(millis).checked_mul(1_000_000)?;
        return OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .ok()
            .map(fmt);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso_shape_and_order() {
        let a = now_iso();
        assert!(a.ends_with("+00:00") && a.len() == 32, "{a}");
        assert!(iso_in_days(-30) < a && a < iso_in_days(7));
    }
    #[test]
    fn normalizes_the_three_input_shapes() {
        assert_eq!(
            normalize_date("2026-01-02").unwrap(),
            "2026-01-02T00:00:00.000000+00:00"
        );
        assert_eq!(
            normalize_date("2026-01-02T03:04:05Z").unwrap(),
            "2026-01-02T03:04:05.000000+00:00"
        );
        assert_eq!(
            normalize_date("1767323045").unwrap(),
            "2026-01-02T03:04:05.000000+00:00"
        );
        assert_eq!(
            normalize_date("1767323045000"),
            normalize_date("1767323045")
        );
        assert!(normalize_date("not a date").is_none());
        assert!(normalize_date("").is_none());
        assert!(normalize_date("99999999999999999999").is_none());
    }
    #[test]
    fn age_in_days() {
        assert_eq!(age_days(&iso_in_days(-10)), Some(10));
        assert_eq!(age_days("garbage"), None);
    }
}
