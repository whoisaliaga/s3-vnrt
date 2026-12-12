//! Percent-decoding of request path segments.

use percent_encoding::percent_decode_str;

use crate::error::S3Error;

/// Percent-decodes one path segment (the bucket or the key).
///
/// `+` is kept literally: in a path it is not a space. Escapes that decode to
/// invalid UTF-8 are rejected with a `400 InvalidURI`, because keys are UTF-8.
pub fn decode_path_segment(input: &str) -> Result<String, S3Error> {
    percent_decode_str(input)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| S3Error::invalid_uri("The path is not valid UTF-8 after percent-decoding."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes() {
        assert_eq!(decode_path_segment("a%20b%2Fc").unwrap(), "a b/c");
        assert_eq!(decode_path_segment("caf%C3%A9").unwrap(), "café");
    }

    #[test]
    fn keeps_plain_text_and_plus() {
        assert_eq!(
            decode_path_segment("dir/file+1.txt").unwrap(),
            "dir/file+1.txt"
        );
    }

    #[test]
    fn rejects_invalid_utf8() {
        let error = decode_path_segment("bad%FF").unwrap_err();

        assert_eq!(error.status(), 400);
        assert_eq!(error.code(), "InvalidURI");
    }
}
