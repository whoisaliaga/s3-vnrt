//! Integrity headers a client sends with an upload.
//!
//! - `Content-MD5` (RFC 1864) is the base64 of the 16 raw MD5 bytes of the body.
//! - `x-amz-checksum-crc32c` is the base64 of the 4 big-endian CRC32C bytes.
//!
//! Values are parsed here, at the boundary, before a single body byte is read: a
//! malformed value is `400 InvalidDigest`. Comparing them with the digests the
//! blob store computed while streaming is the job of the HTTP handler; this
//! module provides the conversions that comparison and its error message need.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::S3Error;

/// Name of the `Content-MD5` header, in the lowercase form `http` stores.
pub const CONTENT_MD5: &str = "content-md5";

/// Name of the CRC32C checksum header.
pub const CHECKSUM_CRC32C: &str = "x-amz-checksum-crc32c";

/// Parses a `Content-MD5` value into the 16 raw MD5 bytes.
pub fn parse_content_md5(value: &str) -> Result<[u8; 16], S3Error> {
    decode_exact(value).ok_or_else(|| {
        S3Error::invalid_digest(format!(
            "The Content-MD5 you specified is not valid: expected the base64 of 16 bytes, got {value:?}."
        ))
    })
}

/// Parses an `x-amz-checksum-crc32c` value into the CRC32C it encodes.
pub fn parse_checksum_crc32c(value: &str) -> Result<u32, S3Error> {
    decode_exact(value).map(u32::from_be_bytes).ok_or_else(|| {
        S3Error::invalid_digest(format!(
            "The x-amz-checksum-crc32c you specified is not valid: expected the base64 of 4 bytes, got {value:?}."
        ))
    })
}

/// Renders raw MD5 bytes as a `Content-MD5` value.
pub fn encode_md5(md5: &[u8; 16]) -> String {
    STANDARD.encode(md5)
}

/// Renders a CRC32C as an `x-amz-checksum-crc32c` value.
pub fn encode_crc32c(crc32c: u32) -> String {
    STANDARD.encode(crc32c.to_be_bytes())
}

/// Decodes canonical, padded base64 into exactly `N` bytes.
fn decode_exact<const N: usize>(value: &str) -> Option<[u8; N]> {
    STANDARD.decode(value.trim()).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MD5 of `hello world`.
    const HELLO_MD5: [u8; 16] = [
        0x5e, 0xb6, 0x3b, 0xbb, 0xe0, 0x1e, 0xee, 0xd0, 0x93, 0xcb, 0x22, 0xbb, 0x8f, 0x5a, 0xcd,
        0xc3,
    ];

    #[test]
    fn content_md5_round_trips() {
        assert_eq!(encode_md5(&HELLO_MD5), "XrY7u+Ae7tCTyyK7j1rNww==");
        assert_eq!(
            parse_content_md5("XrY7u+Ae7tCTyyK7j1rNww==").unwrap(),
            HELLO_MD5
        );
    }

    #[test]
    fn crc32c_round_trips_big_endian() {
        assert_eq!(encode_crc32c(0xc994_65aa), "yZRlqg==");
        assert_eq!(parse_checksum_crc32c("yZRlqg==").unwrap(), 0xc994_65aa);
    }

    #[test]
    fn malformed_values_are_invalid_digest() {
        for value in ["", "not base64!", "AAAA", "XrY7u+Ae7tCTyyK7j1rNww"] {
            let error = parse_content_md5(value).unwrap_err();
            assert_eq!(
                (error.status(), error.code()),
                (400, "InvalidDigest"),
                "{value:?}"
            );
        }
        for value in ["", "%%%", "AAAAAAAA", "XrY7u+Ae7tCTyyK7j1rNww=="] {
            let error = parse_checksum_crc32c(value).unwrap_err();
            assert_eq!(
                (error.status(), error.code()),
                (400, "InvalidDigest"),
                "{value:?}"
            );
        }
    }
}
