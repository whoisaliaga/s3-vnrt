//! The SigV4 timestamp format, `YYYYMMDD'T'HHMMSS'Z'`, always in UTC.
//!
//! Converted with the days-from-civil algorithm, so no calendar crate is needed.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SECONDS_PER_DAY: u64 = 86_400;

/// Parses an `x-amz-date` / `X-Amz-Date` value such as `20130524T000000Z`.
///
/// Returns `None` for anything that is not exactly that shape, names an
/// impossible date or time, or lies before 1970.
pub fn parse_amz_date(text: &str) -> Option<SystemTime> {
    let bytes = text.as_bytes();
    if bytes.len() != 16 || bytes[8] != b'T' || bytes[15] != b'Z' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = text.get(range)?;
        part.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| part.parse().ok())?
    };

    let year = digits(0..4)?;
    let month = digits(4..6)?;
    let day = digits(6..8)?;
    let hour = digits(9..11)?;
    let minute = digits(11..13)?;
    let second = digits(13..15)?;

    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let days = u64::try_from(days_from_civil(i64::from(year), month, day)).ok()?;
    let seconds = days * SECONDS_PER_DAY + u64::from(hour * 3600) + u64::from(minute * 60 + second);
    Some(UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Formats `time` as an `x-amz-date` value, truncated to whole seconds.
///
/// Times before 1970 are clamped to the epoch.
pub fn format_amz_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (year, month, day) = civil_from_days((seconds / SECONDS_PER_DAY) as i64);
    let in_day = seconds % SECONDS_PER_DAY;
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        in_day / 3600,
        in_day % 3600 / 60,
        in_day % 60
    )
}

fn is_leap(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_known_instants() {
        // 2013-05-24T00:00:00Z, the date of the AWS S3 examples.
        let instant = UNIX_EPOCH + Duration::from_secs(1_369_353_600);
        assert_eq!(parse_amz_date("20130524T000000Z"), Some(instant));
        assert_eq!(format_amz_date(instant), "20130524T000000Z");

        // A leap day, late in the day.
        let leap = UNIX_EPOCH + Duration::from_secs(951_868_799);
        assert_eq!(format_amz_date(leap), "20000229T235959Z");
        assert_eq!(parse_amz_date("20000229T235959Z"), Some(leap));

        assert_eq!(parse_amz_date("19700101T000000Z"), Some(UNIX_EPOCH));
    }

    #[test]
    fn round_trips_every_day_of_several_years() {
        for day in 0..(366 * 4) {
            let instant = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + day * SECONDS_PER_DAY);
            assert_eq!(parse_amz_date(&format_amz_date(instant)), Some(instant));
        }
    }

    #[test]
    fn rejects_malformed_or_impossible_values() {
        for text in [
            "",
            "20130524T000000",
            "20130524 000000Z",
            "2013-05-24T00:00:00Z",
            "2013052AT000000Z",
            "20131324T000000Z",
            "20130230T000000Z",
            "19000229T000000Z",
            "20130524T240000Z",
            "20130524T006000Z",
            "20130524T000060Z",
            "+0130524T000000Z",
            "20130524T000000Z ",
        ] {
            assert_eq!(parse_amz_date(text), None, "{text:?}");
        }
    }
}
