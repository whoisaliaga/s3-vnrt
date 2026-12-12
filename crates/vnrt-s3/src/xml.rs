//! The one place XML text is escaped and timestamps are rendered.
//!
//! Every value a client controls (keys, prefixes, delimiters, messages) reaches a
//! response document through [`escape`], so no generated document can be broken
//! by a key such as `z&<>"name.txt`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Namespace of every S3 response document.
pub const S3_NAMESPACE: &str = "http://s3.amazonaws.com/doc/2006-03-01/";

/// XML declaration that starts every document.
pub const DECLARATION: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>";

/// Escapes text for an XML element or attribute value.
///
/// The five special characters become entities. Control characters become
/// numeric references so tabs and line breaks survive parsers' whitespace
/// normalization; non-ASCII text is kept as UTF-8, which the declaration names.
pub fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            ch if ch.is_ascii_control() => out.push_str(&format!("&#x{:X};", u32::from(ch))),
            other => out.push(other),
        }
    }
    out
}

/// Renders a time as ISO 8601 in UTC with milliseconds, as S3 listings do:
/// `2026-01-31T09:05:07.042Z`. Times before the epoch render as the epoch.
pub fn iso8601(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs();
    let millis = since_epoch.subsec_millis();

    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Converts days since 1970-01-01 to a proleptic Gregorian date.
///
/// Howard Hinnant's `civil_from_days`, restricted to non-negative day counts.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn escapes_special_and_control_characters() {
        assert_eq!(
            escape("z&<>\"'name.txt"),
            "z&amp;&lt;&gt;&quot;&apos;name.txt"
        );
        assert_eq!(escape("a\tb\nc\r\u{1}"), "a&#x9;b&#xA;c&#xD;&#x1;");
        assert_eq!(escape("café/日本"), "café/日本");
    }

    #[test]
    fn renders_iso8601_utc_with_millis() {
        assert_eq!(iso8601(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2026-01-31T09:05:07.042Z
        let time = UNIX_EPOCH + Duration::from_millis(1_769_850_307_042);
        assert_eq!(iso8601(time), "2026-01-31T09:05:07.042Z");
        // A leap day.
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(iso8601(leap), "2000-02-29T00:00:00.000Z");
    }
}
