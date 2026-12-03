//! Human-friendly time arguments for `--since` / `--until`.
//!
//! Accepted forms (all resolve to Unix seconds):
//! - Unix seconds: `1790000000`
//! - Relative offsets back from now: `90s`, `90m`, `12h`, `30d`, `2w`
//! - Keywords: `now`, `today`, `yesterday`
//! - Local dates and date-times: `2026-12-01`, `2026-12-01T08:00`, `2026-12-01 08:00:30`
//! - RFC 3339 with an explicit offset: `2026-12-01T08:00:00+08:00`
//!
//! A bare date (or `today` / `yesterday`) covers the whole day: as a lower bound it
//! means 00:00:00, as an upper bound it means 23:59:59, both in the local time zone.

use chrono::{DateTime, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone};

/// Which end of a time range an argument describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeBound {
    Since,
    Until,
}

const DATETIME_FORMATS: [&str; 4] = [
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M",
];

/// clap value parser for `--since`.
pub fn parse_since_arg(input: &str) -> Result<i64, String> {
    parse_time_spec(input, TimeBound::Since, &Local::now())
}

/// clap value parser for `--until`.
pub fn parse_until_arg(input: &str) -> Result<i64, String> {
    parse_time_spec(input, TimeBound::Until, &Local::now())
}

/// Parse a time argument into Unix seconds, relative to `now` in `now`'s time zone.
pub fn parse_time_spec<Tz: TimeZone>(
    input: &str,
    bound: TimeBound,
    now: &DateTime<Tz>,
) -> Result<i64, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err(invalid(input));
    }

    // Unix seconds (the original and still-supported form).
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return text.parse::<i64>().map_err(|_| invalid(input));
    }

    let lower = text.to_ascii_lowercase();
    match lower.as_str() {
        "now" => return Ok(now.timestamp()),
        "today" => return day_bound(now.date_naive(), bound, now, input),
        "yesterday" => {
            let day = now.date_naive().pred_opt().ok_or_else(|| invalid(input))?;
            return day_bound(day, bound, now, input);
        }
        _ => {}
    }

    if let Some(seconds) = parse_relative_seconds(&lower) {
        return now
            .timestamp()
            .checked_sub(seconds?)
            .ok_or_else(|| invalid(input));
    }

    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return day_bound(date, bound, now, input);
    }

    for format in DATETIME_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return local_timestamp(naive, bound, now, input);
        }
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.timestamp());
    }

    Err(invalid(input))
}

/// `Some(Ok(seconds))` for `<digits><unit>`, `Some(Err)` on overflow, `None` if not relative.
fn parse_relative_seconds(text: &str) -> Option<Result<i64, String>> {
    let digits_end = text.find(|c: char| !c.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let (digits, unit) = text.split_at(digits_end);
    let unit_seconds: i64 = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3_600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return None,
    };
    Some(
        digits
            .parse::<i64>()
            .ok()
            .and_then(|n| n.checked_mul(unit_seconds))
            .ok_or_else(|| format!("invalid time \"{text}\": relative offset is too large")),
    )
}

fn day_bound<Tz: TimeZone>(
    date: NaiveDate,
    bound: TimeBound,
    now: &DateTime<Tz>,
    input: &str,
) -> Result<i64, String> {
    let start = date.and_hms_opt(0, 0, 0).ok_or_else(|| invalid(input))?;
    match bound {
        TimeBound::Since => local_timestamp(start, bound, now, input),
        // End of day = one second before the next local midnight.
        TimeBound::Until => local_timestamp(start + Duration::days(1), bound, now, input)
            .map(|next_midnight| next_midnight - 1),
    }
}

fn local_timestamp<Tz: TimeZone>(
    naive: NaiveDateTime,
    bound: TimeBound,
    now: &DateTime<Tz>,
    input: &str,
) -> Result<i64, String> {
    match now.timezone().from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt.timestamp()),
        // DST fold: pick the widest range for the requested bound.
        LocalResult::Ambiguous(earliest, latest) => Ok(match bound {
            TimeBound::Since => earliest.timestamp(),
            TimeBound::Until => latest.timestamp(),
        }),
        LocalResult::None => Err(format!(
            "invalid time \"{input}\": this local time does not exist (daylight-saving gap)"
        )),
    }
}

fn invalid(input: &str) -> String {
    format!(
        "invalid time \"{input}\": expected Unix seconds (1790000000), a relative offset \
         (30d, 12h, 90m), or a local date (2026-12-01, 2026-12-01T08:00)"
    )
}

/// serde helpers so HTTP query parameters accept the same forms as the CLI.
pub mod serde_query {
    use serde::{Deserialize, Deserializer};

    use super::{parse_since_arg, parse_until_arg};

    pub fn since<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
        parse(deserializer, "since", parse_since_arg)
    }

    pub fn until<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
        parse(deserializer, "until", parse_until_arg)
    }

    fn parse<'de, D: Deserializer<'de>>(
        deserializer: D,
        name: &str,
        parser: fn(&str) -> Result<i64, String>,
    ) -> Result<Option<i64>, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(None),
            Some(raw) => parser(&raw)
                .map(Some)
                .map_err(|err| serde::de::Error::custom(format!("{name}: {err}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// 2026-12-02 15:30:00 +08:00
    fn now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 2, 15, 30, 0)
            .unwrap()
    }

    fn since(input: &str) -> Result<i64, String> {
        parse_time_spec(input, TimeBound::Since, &now())
    }

    fn until(input: &str) -> Result<i64, String> {
        parse_time_spec(input, TimeBound::Until, &now())
    }

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        now()
            .timezone()
            .with_ymd_and_hms(y, mo, d, h, mi, s)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn unix_seconds_pass_through_unchanged() {
        assert_eq!(since("1790000000"), Ok(1_790_000_000));
        assert_eq!(until("0"), Ok(0));
        assert_eq!(since(" 1790000000 "), Ok(1_790_000_000));
    }

    #[test]
    fn relative_offsets_count_back_from_now() {
        let now_ts = now().timestamp();
        assert_eq!(since("45s"), Ok(now_ts - 45));
        assert_eq!(since("90m"), Ok(now_ts - 90 * 60));
        assert_eq!(since("90min"), Ok(now_ts - 90 * 60));
        assert_eq!(since("12h"), Ok(now_ts - 12 * 3600));
        assert_eq!(since("30d"), Ok(now_ts - 30 * 86_400));
        assert_eq!(since("2w"), Ok(now_ts - 14 * 86_400));
        assert_eq!(since("12H"), Ok(now_ts - 12 * 3600));
        // The bound does not change relative offsets.
        assert_eq!(until("1d"), Ok(now_ts - 86_400));
    }

    #[test]
    fn keywords_resolve_against_now() {
        assert_eq!(until("now"), Ok(now().timestamp()));
        assert_eq!(since("today"), Ok(local(2026, 12, 2, 0, 0, 0)));
        assert_eq!(until("today"), Ok(local(2026, 12, 2, 23, 59, 59)));
        assert_eq!(since("yesterday"), Ok(local(2026, 12, 1, 0, 0, 0)));
        assert_eq!(until("yesterday"), Ok(local(2026, 12, 1, 23, 59, 59)));
    }

    #[test]
    fn bare_date_covers_the_whole_local_day() {
        assert_eq!(since("2026-12-01"), Ok(local(2026, 12, 1, 0, 0, 0)));
        assert_eq!(until("2026-12-01"), Ok(local(2026, 12, 1, 23, 59, 59)));
    }

    #[test]
    fn date_times_use_the_local_time_zone() {
        let expected = local(2026, 12, 1, 8, 0, 0);
        assert_eq!(since("2026-12-01T08:00"), Ok(expected));
        assert_eq!(until("2026-12-01T08:00"), Ok(expected));
        assert_eq!(since("2026-12-01 08:00"), Ok(expected));
        assert_eq!(since("2026-12-01T08:00:30"), Ok(expected + 30));
        assert_eq!(since("2026-12-01 08:00:30"), Ok(expected + 30));
    }

    #[test]
    fn rfc3339_keeps_its_own_offset() {
        assert_eq!(since("2026-12-01T00:00:00Z"), Ok(1_796_083_200));
        assert_eq!(
            since("2026-12-01T08:00:00+08:00"),
            Ok(local(2026, 12, 1, 8, 0, 0))
        );
    }

    #[test]
    fn invalid_values_explain_the_accepted_forms() {
        for bad in [
            "",
            "   ",
            "abc",
            "30x",
            "d",
            "-5",
            "2026-13-01",
            "2026-12-01T25:00",
            "12/01/2026",
            "1.5h",
        ] {
            let err = since(bad).expect_err(bad);
            assert!(err.contains("invalid time"), "{bad}: {err}");
            assert!(err.contains("30d"), "{bad}: {err}");
        }
        let overflow = since("99999999999999999999d").unwrap_err();
        assert!(overflow.contains("invalid time"), "{overflow}");
        let too_large = since("9999999999999999d").unwrap_err();
        assert!(too_large.contains("too large"), "{too_large}");
    }
}
