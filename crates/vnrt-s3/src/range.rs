//! Parsing of the `Range` request header.
//!
//! Only a single byte range is supported, as in S3. A header that does not parse
//! is ignored (the whole object is returned), following RFC 9110 §14.2; a header
//! that parses but does not fit the object is a `416 InvalidRange`.

use vnrt_core::{ByteRange, Error};

/// A parsed single byte range, before the object size is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSpec {
    /// `bytes=start-end`, both inclusive.
    FromTo {
        /// First byte.
        start: u64,
        /// Last byte, inclusive.
        end: u64,
    },
    /// `bytes=start-`: from `start` to the end.
    From {
        /// First byte.
        start: u64,
    },
    /// `bytes=-len`: the last `len` bytes.
    Suffix {
        /// Number of trailing bytes.
        len: u64,
    },
}

impl RangeSpec {
    /// Converts the range into a domain [`ByteRange`] for a payload of `size`
    /// bytes.
    ///
    /// Fails with [`Error::InvalidRange`] when a suffix range cannot select any
    /// byte (a zero suffix or an empty payload). Other bounds are checked by
    /// [`ByteRange::resolve`].
    pub fn to_byte_range(&self, size: u64) -> Result<ByteRange, Error> {
        match *self {
            Self::FromTo { start, end } => Ok(ByteRange {
                start,
                end: Some(end),
            }),
            Self::From { start } => Ok(ByteRange { start, end: None }),
            Self::Suffix { len } => {
                if len == 0 || size == 0 {
                    return Err(Error::InvalidRange);
                }
                Ok(ByteRange {
                    start: size.saturating_sub(len),
                    end: None,
                })
            }
        }
    }

    /// Resolves the range to inclusive `(start, end)` bounds within `size` bytes.
    pub fn resolve(&self, size: u64) -> Result<(u64, u64), Error> {
        self.to_byte_range(size)?.resolve(size)
    }
}

/// Parses a `Range` header value.
///
/// Returns `None` for anything that is not a single, syntactically valid byte
/// range, including multiple ranges; callers then serve the whole object.
pub fn parse_range(header: &str) -> Option<RangeSpec> {
    let spec = header.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }

    let (first, last) = spec.split_once('-')?;
    let (first, last) = (first.trim(), last.trim());

    match (first.is_empty(), last.is_empty()) {
        (true, true) => None,
        (true, false) => Some(RangeSpec::Suffix {
            len: parse_number(last)?,
        }),
        (false, true) => Some(RangeSpec::From {
            start: parse_number(first)?,
        }),
        (false, false) => {
            let start = parse_number(first)?;
            let end = parse_number(last)?;
            // An end before the start makes the header invalid, not unsatisfiable.
            (end >= start).then_some(RangeSpec::FromTo { start, end })
        }
    }
}

/// Parses a decimal number made only of ASCII digits (no sign, no spaces).
fn parse_number(input: &str) -> Option<u64> {
    if input.is_empty() || !input.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    input.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_three_forms() {
        assert_eq!(
            parse_range("bytes=0-99"),
            Some(RangeSpec::FromTo { start: 0, end: 99 })
        );
        assert_eq!(
            parse_range("bytes=100-"),
            Some(RangeSpec::From { start: 100 })
        );
        assert_eq!(
            parse_range("bytes=-10"),
            Some(RangeSpec::Suffix { len: 10 })
        );
    }

    #[test]
    fn ignores_malformed_headers() {
        for header in [
            "",
            "bytes=",
            "bytes=-",
            "items=0-1",
            "bytes=a-b",
            "bytes=+1-2",
            "bytes=5-2",
            "bytes=0-1,4-5",
            "bytes=99999999999999999999-",
        ] {
            assert_eq!(parse_range(header), None, "{header:?} should be ignored");
        }
    }

    #[test]
    fn resolves_against_the_payload_size() {
        let size = 100;

        assert_eq!(
            parse_range("bytes=0-9").unwrap().resolve(size).unwrap(),
            (0, 9)
        );
        assert_eq!(
            parse_range("bytes=90-").unwrap().resolve(size).unwrap(),
            (90, 99)
        );
        assert_eq!(
            parse_range("bytes=-10").unwrap().resolve(size).unwrap(),
            (90, 99)
        );
        // Oversized bounds are clamped, as S3 does.
        assert_eq!(
            parse_range("bytes=-500").unwrap().resolve(size).unwrap(),
            (0, 99)
        );
        assert_eq!(
            parse_range("bytes=50-500").unwrap().resolve(size).unwrap(),
            (50, 99)
        );
    }

    #[test]
    fn converts_to_domain_ranges() {
        assert_eq!(
            RangeSpec::Suffix { len: 10 }.to_byte_range(100).unwrap(),
            ByteRange {
                start: 90,
                end: None
            }
        );
        assert_eq!(
            RangeSpec::FromTo { start: 1, end: 2 }
                .to_byte_range(100)
                .unwrap(),
            ByteRange {
                start: 1,
                end: Some(2)
            }
        );
    }

    #[test]
    fn rejects_unsatisfiable_ranges() {
        assert!(matches!(
            parse_range("bytes=100-").unwrap().resolve(100),
            Err(Error::InvalidRange)
        ));
        assert!(matches!(
            parse_range("bytes=-0").unwrap().resolve(100),
            Err(Error::InvalidRange)
        ));
        assert!(matches!(
            parse_range("bytes=-5").unwrap().resolve(0),
            Err(Error::InvalidRange)
        ));
    }
}
