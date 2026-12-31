//! How counts and times are worded.

use chrono::{DateTime, Utc};
use ownplayer_desktop_client::catalog::clock;

/// `1 episode`, `0 episodes`, `12 episodes`.
pub fn plural(count: i64, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// The month of that number, from 1: `December`. Nothing for a number that
/// is no month.
pub fn month_name(month: u32) -> &'static str {
    const NAMES: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    month
        .checked_sub(1)
        .and_then(|index| NAMES.get(index as usize))
        .copied()
        .unwrap_or_default()
}

/// Milliseconds as a clock: `1:02:03`, `0:05`.
pub fn format_ms(ms: i64) -> String {
    clock(ms.max(0) as f64 / 1000.0)
}

/// How long ago a timestamp of the server's was; nothing when it is not one.
pub fn relative_time(timestamp: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(when) = timestamp.and_then(|text| DateTime::parse_from_rfc3339(text).ok()) else {
        return String::new();
    };
    let ago = now.signed_duration_since(when);
    if ago.num_minutes() < 1 {
        "just now".to_owned()
    } else if ago.num_hours() < 1 {
        format!("{} ago", plural(ago.num_minutes(), "minute"))
    } else if ago.num_days() < 1 {
        format!("{} ago", plural(ago.num_hours(), "hour"))
    } else if ago.num_days() < 30 {
        format!("{} ago", plural(ago.num_days(), "day"))
    } else if ago.num_days() < 365 {
        format!("{} ago", plural(ago.num_days() / 30, "month"))
    } else {
        format!("{} ago", plural(ago.num_days() / 365, "year"))
    }
}

/// `Completed`, with how long ago when that is known.
pub fn completed_text(last_played_at: Option<&str>, now: DateTime<Utc>) -> String {
    let ago = relative_time(last_played_at, now);
    if ago.is_empty() {
        "Completed".to_owned()
    } else {
        format!("Completed · {ago}")
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn months_are_named() {
        assert_eq!(month_name(1), "January");
        assert_eq!(month_name(12), "December");
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }

    #[test]
    fn counts_are_worded_with_their_noun() {
        assert_eq!(plural(1, "episode"), "1 episode");
        assert_eq!(plural(0, "episode"), "0 episodes");
        assert_eq!(plural(12, "chapter"), "12 chapters");
    }

    #[test]
    fn a_timestamp_is_worded_by_its_largest_unit() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let ago = |text| relative_time(Some(text), now);

        assert_eq!(ago("2026-06-15T11:59:30Z"), "just now");
        assert_eq!(ago("2026-06-15T13:00:00Z"), "just now");
        assert_eq!(ago("2026-06-15T11:59:00+00:00"), "1 minute ago");
        assert_eq!(ago("2026-06-15T09:30:00Z"), "2 hours ago");
        assert_eq!(ago("2026-06-12T12:00:00Z"), "3 days ago");
        assert_eq!(ago("2026-04-01T12:00:00Z"), "2 months ago");
        assert_eq!(ago("2024-06-01T12:00:00Z"), "2 years ago");
        assert_eq!(ago("yesterday"), "");
        assert_eq!(relative_time(None, now), "");
        assert_eq!(completed_text(None, now), "Completed");
        assert_eq!(
            completed_text(Some("2026-06-12T12:00:00Z"), now),
            "Completed · 3 days ago"
        );
    }

    #[test]
    fn milliseconds_read_as_a_clock() {
        assert_eq!(format_ms(5_000), "0:05");
        assert_eq!(format_ms(3_723_000), "1:02:03");
        assert_eq!(format_ms(-1), "0:00");
    }
}
